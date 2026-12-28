//! A device's connection to the coordination server.
//!
//! [`Client::spawn`] keeps one WebSocket open (reconnecting with backoff),
//! proves the device's key, resumes the stored session or reports the
//! sign-in URL, re-sends the latest presence after every reconnect, and
//! turns what the server sends into [`Event`]s. It stops for good when the
//! server refuses the device ([`Event::Denied`]) or after [`Client::stop`].

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use remotesync_net::identity::Identity;
use remotesync_net::remote::hex;
use tokio::sync::{mpsc, watch};
use tokio_websockets::{ClientBuilder, Limits, Message};

use crate::ids::parse_hex;
use crate::proto::{
    Certs, ClientMsg, HELLO_CONTEXT, MAX_FRAME, Mismatch, PROTOCOL, SERVER_PROOF_CONTEXT,
    SERVER_PROOF_LABEL, SERVER_PROOF_LEN, ServerInfo, ServerMsg, Window,
};

#[derive(Debug, Clone)]
pub struct Config {
    /// The server's base URL, e.g. `https://sync.example.org`.
    pub server: String,
    pub name: String,
    pub platform: String,
    /// A headless device (see `DeviceInfo::cli`).
    pub cli: bool,
    /// A host device (see `DeviceInfo::host`).
    pub host: bool,
    /// Asleep now (said again as it reconnects during a dark wake).
    pub asleep: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Away now (said again as it reconnects).
    pub away: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Session token from an earlier sign-in.
    pub session: Option<String>,
    /// Enrollment key to sign in with when there's no session (terminal
    /// clients). Dropped once signed in.
    pub enroll_key: Option<String>,
    /// How to sign in otherwise (a code, a GitHub token); the browser link
    /// when none. Dropped once signed in.
    pub login_with: Option<crate::proto::LoginWith>,
    /// The server's capability signing key as this device pinned it at
    /// sign-in. Over TLS, a server that can't prove it holds that key (or
    /// one the key vouched for) is refused before anything it says is
    /// believed (see [`check_server`]).
    pub server_key: Option<[u8; 32]>,
    /// TLS for the connection; the public certificate authorities when
    /// `None` (tests trust their own).
    pub tls: Option<std::sync::Arc<tokio_websockets::Connector>>,
}

/// Why a connection was refused: the server isn't the one this device
/// signed in to (see [`check_server`]).
pub const UNVERIFIED: &str = "the server could not prove it is the server this device signed in to";

/// The key this device should hold after `info`'s proof for a connection
/// that exported `exported`: `pinned`, or a key it vouched for through
/// `info`'s handovers. An error when the server doesn't hold such a key.
pub fn check_server(
    pinned: &[u8; 32],
    info: &ServerInfo,
    proof: Option<&str>,
    exported: &[u8],
) -> Result<[u8; 32]> {
    let current: [u8; 32] = info
        .caps_key
        .as_deref()
        .and_then(|h| parse_hex(h).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow!("{UNVERIFIED}: it sent no key"))?;
    let chain: Vec<crate::caps::Handover> = if info.caps_handovers.is_empty() {
        info.caps_handover.iter().cloned().collect()
    } else {
        info.caps_handovers.clone()
    };
    let key = crate::caps::follow(pinned, &current, &chain)
        .ok_or_else(|| anyhow!("{UNVERIFIED}: its key is not the one this device holds"))?;
    let sig: [u8; 64] = proof
        .and_then(|h| parse_hex(h).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow!("{UNVERIFIED}: it sent no proof"))?;
    if !remotesync_net::identity::verify(&key, &[SERVER_PROOF_CONTEXT, exported].concat(), &sig) {
        bail!("{UNVERIFIED}: its proof does not verify");
    }
    Ok(key)
}

/// The TCP connection to `url`'s host, trying each address it resolves to
/// in turn (a server with IPv6 and IPv4 addresses stays reachable from a
/// network whose IPv6 doesn't work), with TLS for `wss`.
async fn connect_stream(
    url: &str,
    tls: Option<&tokio_websockets::Connector>,
) -> Result<tokio_websockets::MaybeTlsStream<tokio::net::TcpStream>> {
    let uri: http::Uri = url.parse().context("bad server URL")?;
    let host = uri
        .host()
        .context("bad server URL")?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let secure = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let mut last = None;
    let mut tcp = None;
    for addr in tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("looking up {host}"))?
    {
        match tokio::time::timeout(Duration::from_secs(8), tokio::net::TcpStream::connect(addr))
            .await
        {
            Ok(Ok(s)) => {
                tcp = Some(s);
                break;
            }
            Ok(Err(e)) => last = Some(anyhow!(e)),
            Err(_) => last = Some(anyhow!("{addr} did not answer")),
        }
    }
    let tcp = match (tcp, last) {
        (Some(t), _) => t,
        (None, Some(e)) => return Err(e.context("connecting to the server")),
        (None, None) => bail!("{host} has no address"),
    };
    let stream = match (secure, tls) {
        (false, _) => tokio_websockets::Connector::Plain.wrap(host, tcp).await,
        (true, Some(c)) => c.wrap(host, tcp).await,
        (true, None) => tokio_websockets::Connector::new()?.wrap(host, tcp).await,
    };
    stream.context("connecting to the server")
}

/// The bytes the server's proof covers, from the TLS connection under
/// `ws`; `None` over plain TCP.
fn exported(ws: &Ws) -> Option<[u8; SERVER_PROOF_LEN]> {
    match ws.get_ref() {
        tokio_websockets::MaybeTlsStream::Rustls(tls) => tls
            .get_ref()
            .1
            .export_keying_material([0u8; SERVER_PROOF_LEN], SERVER_PROOF_LABEL, None)
            .ok(),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Event {
    /// Connected and waiting for the server (each (re)connect).
    Connecting,
    /// Messages from the server, as they arrive (see [`ServerMsg`]).
    Server(ServerMsg),
    /// The connection dropped; retrying in a while.
    Disconnected { error: String },
    /// The client stopped and won't retry.
    Stopped,
}

#[derive(Clone)]
pub struct Client {
    tx: mpsc::UnboundedSender<ClientMsg>,
    stop: watch::Sender<bool>,
    check: Arc<tokio::sync::Notify>,
}

/// How long the server has to answer a check (see
/// [`Client::check_connection`]) before the connection counts as dead.
const CHECK_WAIT: Duration = Duration::from_secs(5);

/// How often the server is pinged.
const PING: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 25_000 });

/// A server silent for this long (it answers pings) is a dead connection.
const SILENT: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 75_000 });

impl Client {
    /// Starts the connection task. Must be called within a Tokio runtime
    /// (inside one, or after `Handle::enter`).
    pub fn spawn(cfg: Config, identity: Arc<Identity>) -> (Client, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let check = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(run(cfg, identity, rx, ev_tx, stop_rx, check.clone()));
        (Client { tx, stop, check }, ev_rx)
    }

    /// Checks at once that the server still answers, as after a network
    /// change, when the connection may be dead without either side knowing:
    /// without an answer within [`CHECK_WAIT`], the client connects again
    /// right away (otherwise it would notice only when the server has been
    /// silent for [`SILENT`]).
    pub fn check_connection(&self) {
        self.check.notify_one();
    }

    /// Sends a message now, or after reconnecting. A [`ClientMsg::Presence`]
    /// is remembered and re-sent on every reconnect.
    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

/// `https://host/x` → `wss://host/x/v1/ws` (`http` → `ws`, for testing).
pub fn ws_url(server: &str) -> Result<String> {
    let s = server.trim_end_matches('/');
    let rest = if let Some(r) = s.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = s.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        bail!("the server address must start with https://");
    };
    Ok(format!("{rest}/v1/ws"))
}

enum End {
    /// Don't reconnect.
    Stop,
    /// Reconnect after the backoff.
    Retry(anyhow::Error),
}

async fn run(
    mut cfg: Config,
    identity: Arc<Identity>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
    events: mpsc::UnboundedSender<Event>,
    mut stop: watch::Receiver<bool>,
    check: Arc<tokio::sync::Notify>,
) {
    let mut presence: Option<ClientMsg> = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        let _ = events.send(Event::Connecting);
        let started = std::time::Instant::now();
        let end = tokio::select! {
            e = session(&mut cfg, &identity, &mut rx, &events, &mut presence, &check) => e,
            _ = stop.wait_for(|s| *s) => End::Stop,
        };
        match end {
            End::Stop => break,
            End::Retry(e) => {
                let _ = events.send(Event::Disconnected {
                    error: format!("{e:#}"),
                });
                // A connection that lasted a while resets the backoff.
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                let wait = backoff + Duration::from_millis(fastrand_ms());
                backoff = (backoff * 2).min(Duration::from_secs(60));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = stop.wait_for(|s| *s) => break,
                }
            }
        }
    }
    let _ = events.send(Event::Stopped);
}

/// Jitter so devices don't reconnect in lockstep after a server restart.
fn fastrand_ms() -> u64 {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    u64::from(n % 1000)
}

async fn session(
    cfg: &mut Config,
    identity: &Identity,
    rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    events: &mpsc::UnboundedSender<Event>,
    presence: &mut Option<ClientMsg>,
    check: &tokio::sync::Notify,
) -> End {
    let res: Result<End> = async {
        let mut ws = connect(cfg).await?;

        // The server speaks first: a nonce to sign.
        // When the server last sent anything (pongs included).
        let mut heard = std::time::Instant::now();
        let nonce = challenge(cfg, &mut ws, &mut heard).await?;
        hello(cfg, identity, &mut ws, &nonce).await?;
        if let Some(p) = presence.as_ref() {
            send(&mut ws, p).await?;
        }

        let mut ping = tokio::time::interval(PING);
        ping.tick().await;
        let mut certs = Certs::default();
        // A check in progress: when it started (see `Client::check_connection`).
        let mut checking: Option<std::time::Instant> = None;
        loop {
            let check_due = checking.map(|t| tokio::time::Instant::from_std(t + CHECK_WAIT));
            tokio::select! {
                msg = recv(&mut ws, &mut heard) => {
                    let Some(mut msg) = msg? else { bail!("server closed the connection") };
                    certs.fill(&mut msg);
                    match &msg {
                        ServerMsg::LoggedIn { session } => {
                            cfg.session = Some(session.clone());
                            cfg.enroll_key = None;
                            cfg.login_with = None;
                        }
                        ServerMsg::Denied { .. } => {
                            cfg.session = None;
                            let _ = events.send(Event::Server(msg));
                            return Ok(End::Stop);
                        }
                        _ => {}
                    }
                    let _ = events.send(Event::Server(msg));
                }
                out = rx.recv() => {
                    let Some(out) = out else { return Ok(End::Stop) };
                    if matches!(out, ClientMsg::Presence { .. }) {
                        *presence = Some(out.clone());
                    }
                    let sign_out = matches!(out, ClientMsg::SignOut);
                    send(&mut ws, &out).await?;
                    if sign_out {
                        let _ = ws.close().await;
                        cfg.session = None;
                        return Ok(End::Stop);
                    }
                }
                _ = ping.tick() => {
                    // Looked at here: the wait in `recv` starts over with
                    // every turn of this loop.
                    if heard.elapsed() >= SILENT {
                        bail!("the server stopped answering");
                    }
                    ws.send(Message::ping(Vec::<u8>::new())).await?;
                }
                _ = check.notified(), if checking.is_none() => {
                    checking = Some(std::time::Instant::now());
                    ws.send(Message::ping(Vec::<u8>::new())).await?;
                }
                _ = tokio::time::sleep_until(check_due.unwrap_or_else(tokio::time::Instant::now)), if check_due.is_some() => {
                    match checking.take() {
                        Some(started) if heard < started => {
                            bail!("the server stopped answering (the network changed)")
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    .await;
    match res {
        Ok(e) => e,
        Err(e) => End::Retry(e),
    }
}

/// Opens the WebSocket to the server.
async fn connect(cfg: &Config) -> Result<Ws> {
    let url = ws_url(&cfg.server)?;
    let builder = ClientBuilder::new()
        .uri(&url)
        .context("bad server URL")?
        .limits(Limits::default().max_payload_len(Some(MAX_FRAME)));
    let (ws, _) = tokio::time::timeout(Duration::from_secs(20), async {
        let stream = connect_stream(&url, cfg.tls.as_deref()).await?;
        builder.connect_on(stream).await.map_err(|e| {
            // Something answers there, but not RemoteSync's API (e.g. the
            // relay on 443 when the API is on another port).
            if e.to_string().contains("got status code 404") {
                anyhow!("no RemoteSync server at {} (check the address)", cfg.server)
            } else {
                anyhow!(e).context("connecting to the server")
            }
        })
    })
    .await
    .map_err(|_| anyhow!("connecting to the server timed out"))??;
    Ok(ws)
}

/// The server's challenge: the nonce to sign, once the server speaks a
/// protocol this device does and proved who it is (`cfg.server_key` follows
/// its new key).
async fn challenge(
    cfg: &mut Config,
    ws: &mut Ws,
    heard: &mut std::time::Instant,
) -> Result<Vec<u8>> {
    match recv(ws, heard).await? {
        Some(ServerMsg::Challenge {
            nonce,
            info,
            server_proof,
        }) => {
            let server = Window {
                current: info.protocol,
                min_major: info.protocol_min_major,
            };
            match PROTOCOL.agree(server) {
                Ok(v) => log::debug!("server protocol {}, using {v}", info.protocol),
                // Kept retrying: the server or this app may be updated.
                Err(Mismatch::TheyAreOlder) => bail!(
                    "the server does not support this version of RemoteSync: the server requires an update"
                ),
                Err(Mismatch::TheyAreNewer) => {
                    bail!(
                        "the server requires a newer version of RemoteSync: update RemoteSync on this device"
                    )
                }
            }
            // The server proves it is the one this device pinned,
            // before anything it says is believed. (Plain TCP has
            // nothing to bind a proof to: local tests.)
            if let (Some(pinned), Some(exported)) = (cfg.server_key, exported(ws)) {
                let key = check_server(&pinned, &info, server_proof.as_deref(), &exported)?;
                if key != pinned {
                    log::info!("followed the server's new key for capabilities");
                }
                cfg.server_key = Some(key);
            }
            parse_hex(&nonce)
        }
        Some(other) => bail!("unexpected first message: {other:?}"),
        None => bail!("server closed the connection"),
    }
}

/// Answers the challenge: who this device is, proven by its key, and how it
/// signs in.
async fn hello(cfg: &Config, identity: &Identity, ws: &mut Ws, nonce: &[u8]) -> Result<()> {
    let mut signed = HELLO_CONTEXT.to_vec();
    signed.extend_from_slice(nonce);
    send(
        ws,
        &ClientMsg::Hello {
            protocol: PROTOCOL.current,
            protocol_min_major: PROTOCOL.min_major,
            cert: hex(identity.cert.as_ref()),
            name: cfg.name.clone(),
            platform: cfg.platform.clone(),
            cli: cfg.cli,
            host: cfg.host,
            asleep: cfg.asleep.load(std::sync::atomic::Ordering::Relaxed),
            away: cfg.away.load(std::sync::atomic::Ordering::Relaxed),
            proof: hex(&identity.sign(&signed)?),
            session: cfg.session.clone(),
            enroll_key: cfg.enroll_key.clone(),
            login_with: cfg.login_with.clone(),
        },
    )
    .await
}

type Ws =
    tokio_websockets::WebSocketStream<tokio_websockets::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, msg: &ClientMsg) -> Result<()> {
    ws.send(Message::text(serde_json::to_string(msg)?)).await?;
    Ok(())
}

/// The next server message; `None` when the server closed the socket.
/// Pings and pongs are handled by the library; a server silent for
/// [`SILENT`] counts as a dead connection. `heard` is set to the time of every
/// frame received, pongs included.
async fn recv(ws: &mut Ws, heard: &mut std::time::Instant) -> Result<Option<ServerMsg>> {
    loop {
        let next = tokio::time::timeout(SILENT, ws.next())
            .await
            .map_err(|_| anyhow!("the server stopped answering"))?;
        let Some(msg) = next else { return Ok(None) };
        let msg = msg?;
        *heard = std::time::Instant::now();
        if msg.is_close() {
            return Ok(None);
        }
        if let Some(text) = msg.as_text() {
            return Ok(Some(
                serde_json::from_str(text).context("bad message from server")?,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    // Test code: unwrap says what failed.
    #![allow(clippy::unwrap_used)]

    use super::*;
    use ed25519_dalek::Signer;

    /// A connection that dies without a word, as with the network it ran on,
    /// is noticed by the server's silence, however often this device pings.
    #[tokio::test]
    async fn a_silent_server_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(Identity::load_or_create(dir.path()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (_, mut ws) = tokio_websockets::ServerBuilder::new()
                    .accept(tcp)
                    .await
                    .unwrap();
                let info =
                    serde_json::from_str(r#"{"protocol":"1.3","protocol_min_major":1}"#).unwrap();
                let msg = ServerMsg::Challenge {
                    nonce: "00".into(),
                    info,
                    server_proof: None,
                };
                ws.send(Message::text(serde_json::to_string(&msg).unwrap()))
                    .await
                    .unwrap();
                // Open, and never looked at again: no answer to any ping.
                held.push(ws);
            }
        });
        let cfg = Config {
            server: format!("http://{at}"),
            name: "a".into(),
            platform: "test".into(),
            cli: true,
            host: false,
            asleep: Arc::default(),
            away: Arc::default(),
            session: None,
            enroll_key: None,
            login_with: None,
            server_key: None,
            tls: None,
        };
        let (client, mut events) = Client::spawn(cfg, identity);
        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Event::Disconnected { error }) = events.recv().await {
                    return error;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(error, "the server stopped answering");
        client.stop();
    }

    #[test]
    fn a_proof_holds_for_its_own_connection_only() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let public = key.verifying_key().to_bytes();
        let info = ServerInfo {
            caps_key: Some(hex(&public)),
            ..serde_json::from_str(r#"{"protocol":"1.3","protocol_min_major":1}"#).unwrap()
        };
        let exported = [1u8; SERVER_PROOF_LEN];
        let proof = hex(&key
            .sign(&[SERVER_PROOF_CONTEXT, &exported].concat())
            .to_bytes());
        assert_eq!(
            check_server(&public, &info, Some(&proof), &exported).unwrap(),
            public
        );
        // Replayed on another connection, missing, or for another key.
        assert!(check_server(&public, &info, Some(&proof), &[2; SERVER_PROOF_LEN]).is_err());
        assert!(check_server(&public, &info, None, &exported).is_err());
        assert!(check_server(&[9; 32], &info, Some(&proof), &exported).is_err());
    }
}
