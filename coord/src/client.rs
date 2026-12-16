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
    Certs, ClientMsg, HELLO_CONTEXT, MAX_FRAME, Mismatch, PROTOCOL, ServerMsg, Window,
};

#[derive(Debug, Clone)]
pub struct Config {
    /// The server's base URL, e.g. `https://sync.example.org`.
    pub server: String,
    pub name: String,
    pub platform: String,
    /// A terminal-only device (see `DeviceInfo::cli`).
    pub cli: bool,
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
}

impl Client {
    /// Starts the connection task. Must be called within a Tokio runtime
    /// (inside one, or after `Handle::enter`).
    pub fn spawn(cfg: Config, identity: Arc<Identity>) -> (Client, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        tokio::spawn(run(cfg, identity, rx, ev_tx, stop_rx));
        (Client { tx, stop }, ev_rx)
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
) {
    let mut presence: Option<ClientMsg> = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        let _ = events.send(Event::Connecting);
        let started = std::time::Instant::now();
        let end = tokio::select! {
            e = session(&mut cfg, &identity, &mut rx, &events, &mut presence) => e,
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
) -> End {
    let res: Result<End> = async {
        let url = ws_url(&cfg.server)?;
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(20),
            ClientBuilder::new()
                .uri(&url)
                .context("bad server URL")?
                .limits(Limits::default().max_payload_len(Some(MAX_FRAME)))
                .connect(),
        )
        .await
        .map_err(|_| anyhow!("connecting to the server timed out"))?
        .map_err(|e| {
            // Something answers there, but not RemoteSync's API (e.g. the
            // relay on 443 when the API is on another port).
            if e.to_string().contains("got status code 404") {
                anyhow!("no RemoteSync server at {} (check the address)", cfg.server)
            } else {
                anyhow!(e).context("connecting to the server")
            }
        })?;

        // The server speaks first: a nonce to sign.
        let nonce = match recv(&mut ws).await? {
            Some(ServerMsg::Challenge { nonce, info }) => {
                let server = Window {
                    current: info.protocol,
                    min_major: info.protocol_min_major,
                };
                match PROTOCOL.agree(server) {
                    Ok(v) => log::debug!("server protocol {}, using {v}", info.protocol),
                    // Kept retrying: the server or this app may be updated.
                    Err(Mismatch::TheyAreOlder) => bail!(
                        "the server is too old for this version of RemoteSync; ask its \
                         administrator to update it"
                    ),
                    Err(Mismatch::TheyAreNewer) => {
                        bail!("the server needs a newer version of RemoteSync; update this app")
                    }
                }
                parse_hex(&nonce)?
            }
            Some(other) => bail!("unexpected first message: {other:?}"),
            None => bail!("server closed the connection"),
        };
        let mut signed = HELLO_CONTEXT.to_vec();
        signed.extend_from_slice(&nonce);
        send(
            &mut ws,
            &ClientMsg::Hello {
                protocol: PROTOCOL.current,
                protocol_min_major: PROTOCOL.min_major,
                cert: hex(identity.cert.as_ref()),
                name: cfg.name.clone(),
                platform: cfg.platform.clone(),
                cli: cfg.cli,
                asleep: cfg.asleep.load(std::sync::atomic::Ordering::Relaxed),
                away: cfg.away.load(std::sync::atomic::Ordering::Relaxed),
                proof: hex(&identity.sign(&signed)?),
                session: cfg.session.clone(),
                enroll_key: cfg.enroll_key.clone(),
                login_with: cfg.login_with.clone(),
            },
        )
        .await?;
        if let Some(p) = presence.as_ref() {
            send(&mut ws, p).await?;
        }

        let mut ping = tokio::time::interval(Duration::from_secs(25));
        ping.tick().await;
        let mut certs = Certs::default();
        loop {
            tokio::select! {
                msg = recv(&mut ws) => {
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
                    ws.send(Message::ping(Vec::<u8>::new())).await?;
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

type Ws =
    tokio_websockets::WebSocketStream<tokio_websockets::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, msg: &ClientMsg) -> Result<()> {
    ws.send(Message::text(serde_json::to_string(msg)?)).await?;
    Ok(())
}

/// The next server message; `None` when the server closed the socket.
/// Pings and pongs are handled by the library; anything silent for
/// 75 s counts as a dead connection.
async fn recv(ws: &mut Ws) -> Result<Option<ServerMsg>> {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(75), ws.next())
            .await
            .map_err(|_| anyhow!("server stopped answering"))?;
        let Some(msg) = next else { return Ok(None) };
        let msg = msg?;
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
