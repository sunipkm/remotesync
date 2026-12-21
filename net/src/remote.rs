//! Connections to devices anywhere, over iroh: QUIC that hole-punches a
//! direct path where the NATs allow it and otherwise goes through a relay
//! (HTTPS/WebSocket, so it also works where UDP is blocked). iroh moves a
//! relayed connection to a direct path in place once punching succeeds.
//!
//! Only the relay given in [`RemoteConfig`] is used: no public relays,
//! DNS or pkarr lookups. Peer addresses come from the caller (the
//! coordination client) through [`Remote::add_peer`].
//!
//! iroh authenticates peers by Ed25519 key only. The device's certificate
//! carries the same key (see `identity`), so right after connecting both
//! sides exchange certificates and check them against the authenticated
//! key; the resulting [`Stream`] has the same device ID as a LAN one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{
    AfterHandshakeOutcome, ConnectOptions, Connection, EndpointHooks, QuicTransportConfig,
    RecvStream, SendStream, VarInt,
};
use iroh::{
    EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::Locked;
use crate::identity::{self, Identity};
use crate::transport::{ACCEPT_WAIT, Inner, POOL_IDLE, STREAM_ACCEPTED, Stream};

/// How long an iroh connection attempt may take, relay setup included.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Where a device can be reached: its key (iroh endpoint ID), the relay
/// it's attached to, and its direct address candidates. Exchanged through
/// the coordination server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAddr {
    /// Ed25519 public key, hex.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct: Vec<SocketAddr>,
}

impl PeerAddr {
    pub fn key_bytes(&self) -> Result<[u8; 32]> {
        parse_key(&self.key)
    }

    fn to_iroh(&self) -> Result<EndpointAddr> {
        let id = endpoint_id(&self.key_bytes()?)?;
        let mut addrs: Vec<TransportAddr> =
            self.direct.iter().map(|a| TransportAddr::Ip(*a)).collect();
        if let Some(r) = &self.relay {
            addrs.push(TransportAddr::Relay(
                RelayUrl::from_str(r).context("bad relay URL")?,
            ));
        }
        Ok(EndpointAddr::from_parts(id, addrs))
    }

    fn from_iroh(a: &EndpointAddr) -> PeerAddr {
        let mut relay = None;
        let mut direct = Vec::new();
        for t in a.addrs.iter() {
            match t {
                TransportAddr::Relay(u) => relay = Some(u.to_string()),
                TransportAddr::Ip(s) => direct.push(*s),
                _ => {}
            }
        }
        PeerAddr {
            key: hex(a.id.as_bytes()),
            relay,
            direct,
        }
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn parse_key(s: &str) -> Result<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        bail!("key must be 64 hex digits");
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).context("key isn't hex")?;
    }
    Ok(out)
}

fn endpoint_id(key: &[u8; 32]) -> Result<EndpointId> {
    EndpointId::from_bytes(key).map_err(|e| anyhow!("bad key: {e}"))
}

#[derive(Debug, Clone, Default)]
pub struct RemoteConfig {
    /// The relay to attach to, e.g. `https://relay.example.org`. `None`:
    /// direct paths only (tests, flat networks).
    pub relay_url: Option<String>,
    /// Sent to the relay as a bearer token (the device's session token, so
    /// the relay admits only signed-in devices).
    pub relay_token: Option<String>,
    /// UDP port of the relay's QUIC address discovery, if it runs one.
    /// Without it devices can't learn their public address, and most NAT
    /// pairs stay on the relay.
    pub relay_quic_port: Option<u16>,
    /// UDP port to bind (0: any).
    pub port: u16,
    /// Bind to loopback only (tests).
    pub loopback: bool,
    /// Relay only, no direct (IP) paths: for measuring the relay.
    pub relay_only: bool,
    /// The protocols (TLS ALPN) this endpoint speaks, preferred first:
    /// accepted connections use the first the other side offers too, and
    /// outgoing ones offer all of them.
    pub alpns: Vec<Vec<u8>>,
}

/// Decides which device keys may connect to this one. Checked after the
/// QUIC handshake, before any application data.
pub type AllowFn = Arc<dyn Fn(&[u8; 32]) -> bool + Send + Sync>;

struct Gate(AllowFn);

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate")
    }
}

impl EndpointHooks for Gate {
    async fn after_handshake<'a>(&'a self, conn: &'a Connection) -> AfterHandshakeOutcome {
        if (self.0)(conn.remote_id().as_bytes()) {
            AfterHandshakeOutcome::accept()
        } else {
            AfterHandshakeOutcome::Reject {
                error_code: VarInt::from_u32(403),
                reason: b"not authorised".to_vec(),
            }
        }
    }
}

/// An iroh endpoint carrying RemoteSync's protocol.
/// Told when a connection that had a direct path falls back to the relay:
/// the peer's device ID, and a function that closes that connection (so
/// that its owner connects again, by a better path if one forms).
pub type RelayedFn = Arc<dyn Fn(String, Box<dyn FnOnce() + Send>) + Send + Sync>;

/// Told every [`RELAY_REMINDER`] that a connection this device opened still
/// runs over the relay: the peer's device ID.
pub type OnRelayFn = Arc<dyn Fn(String) + Send + Sync>;

/// See [`OnRelayFn`].
const RELAY_REMINDER: Duration = Duration::from_secs(5);

/// What to do about a connection on the relay.
#[derive(Clone, Default)]
struct RelayHooks {
    fell_back: Option<RelayedFn>,
    still_on: Option<OnRelayFn>,
}

/// A connection kept for the next operations to a device, with that
/// device's ID (verified on its first stream) and when it was last used.
struct Kept {
    conn: Connection,
    peer_id: String,
    used: Instant,
}

#[derive(Clone)]
pub struct Remote {
    ep: iroh::Endpoint,
    lookup: iroh::address_lookup::memory::MemoryLookup,
    cert: Arc<Vec<u8>>,
    alpns: Arc<Vec<Vec<u8>>>,
    relay_hooks: Arc<std::sync::Mutex<RelayHooks>>,
    /// One connection per device key, each operation a stream on it: as on
    /// the local network (`POOL_IDLE`), so that a device reached only
    /// through the relay is not connected to afresh for every operation.
    pool: Arc<std::sync::Mutex<HashMap<[u8; 32], Kept>>>,
}

impl Remote {
    pub async fn bind(identity: &Identity, cfg: RemoteConfig, allow: AllowFn) -> Result<Remote> {
        if cfg.alpns.is_empty() {
            bail!("an endpoint needs at least one protocol (ALPN)");
        }
        let secret = SecretKey::from_bytes(&identity.signing_key()?.to_bytes());
        let lookup = iroh::address_lookup::memory::MemoryLookup::new();
        let relay_mode = match &cfg.relay_url {
            Some(url) => {
                let url = RelayUrl::from_str(url).context("bad relay URL")?;
                let quic = cfg.relay_quic_port.map(iroh_relay::RelayQuicConfig::new);
                let mut rc = RelayConfig::new(url, quic);
                if let Some(t) = &cfg.relay_token {
                    rc = rc.with_auth_token(t.clone());
                }
                RelayMode::Custom(RelayMap::from(rc))
            }
            None => RelayMode::Disabled,
        };
        let mut builder = iroh::endpoint::Builder::empty()
            .secret_key(secret)
            .alpns(cfg.alpns.clone())
            .relay_mode(relay_mode)
            .address_lookup(lookup.clone())
            .hooks(Gate(allow))
            .crypto_provider(identity::provider())
            .transport_config(transport_config());
        if cfg.relay_only {
            builder = builder.clear_ip_transports();
        } else if cfg.loopback || cfg.port != 0 {
            let ip: std::net::IpAddr = if cfg.loopback {
                [127, 0, 0, 1].into()
            } else {
                [0, 0, 0, 0].into()
            };
            builder = builder
                .clear_ip_transports()
                .bind_addr(SocketAddr::new(ip, cfg.port))
                .map_err(|e| anyhow!("{e}"))?;
        }
        let ep = builder
            .bind()
            .await
            .map_err(|e| anyhow!("binding iroh endpoint: {e}"))?;
        Ok(Remote {
            ep,
            lookup,
            cert: Arc::new(identity.cert.as_ref().to_vec()),
            alpns: Arc::new(cfg.alpns),
            relay_hooks: Arc::default(),
            pool: Arc::default(),
        })
    }

    /// What to do when a connection falls back from a direct path to the
    /// relay (see [`RelayedFn`]).
    pub fn on_relayed(&self, f: RelayedFn) {
        self.relay_hooks.locked().fell_back = Some(f);
    }

    /// What to do, again and again, while a connection this device opened
    /// runs over the relay (see [`OnRelayFn`]).
    pub fn while_on_relay(&self, f: OnRelayFn) {
        self.relay_hooks.locked().still_on = Some(f);
    }

    fn relay_hooks(&self) -> RelayHooks {
        self.relay_hooks.locked().clone()
    }

    /// This device's current address (key, home relay, direct candidates),
    /// to publish through the coordination server.
    pub fn addr(&self) -> PeerAddr {
        PeerAddr::from_iroh(&self.ep.addr())
    }

    /// Waits until the address changes (new relay, new public address after
    /// a network change), then returns the new one.
    pub async fn addr_changed(&self) -> PeerAddr {
        use n0_watcher::Watcher;
        let mut w = self.ep.watch_addr();
        let _ = w.updated().await;
        PeerAddr::from_iroh(&w.get())
    }

    /// Waits until the endpoint is attached to its relay (if it has one).
    pub async fn online(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.ep.online())
            .await
            .is_ok()
    }

    /// Tells the endpoint where a peer can be reached (replacing what it
    /// knew before).
    pub fn add_peer(&self, addr: &PeerAddr) -> Result<()> {
        self.lookup.set_endpoint_info(addr.to_iroh()?);
        Ok(())
    }

    pub fn remove_peer(&self, key: &[u8; 32]) {
        if let Ok(id) = endpoint_id(key) {
            self.lookup.remove_endpoint_info(id);
        }
    }

    /// Connects to the device with this key, by any path iroh can find.
    pub async fn connect(&self, key: &[u8; 32]) -> Result<Stream> {
        if let Some(s) = self.kept_stream(key).await {
            return Ok(s);
        }
        let id = endpoint_id(key)?;
        let (first, rest) = self
            .alpns
            .split_first()
            .ok_or_else(|| anyhow!("no protocol to offer"))?;
        let opts = ConnectOptions::new().with_additional_alpns(rest.to_vec());
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, async {
            self.ep
                .connect_with_opts(id, first, opts)
                .await
                .map_err(|e| anyhow!("{e}"))?
                .await
                .map_err(|e| anyhow!("{e}"))
        })
        .await
        .map_err(|_| anyhow!("connection timed out"))??;
        let (mut send, mut recv) = conn.open_bi().await?;
        let peer_id = exchange_certs(&mut send, &mut recv, &self.cert, &conn).await?;
        self.pool.locked().insert(
            *key,
            Kept {
                conn: conn.clone(),
                peer_id: peer_id.clone(),
                used: Instant::now(),
            },
        );
        Ok(stream(conn, send, recv, peer_id, self.relay_hooks()))
    }

    /// A new stream on the kept connection to the device with this key, if
    /// there is one that takes it.
    async fn kept_stream(&self, key: &[u8; 32]) -> Option<Stream> {
        let (conn, peer_id) = {
            let mut pool = self.pool.locked();
            let now = Instant::now();
            pool.retain(|_, k| {
                k.conn.close_reason().is_none() && now.duration_since(k.used) < POOL_IDLE
            });
            let k = pool.get_mut(key)?;
            k.used = now;
            (k.conn.clone(), k.peer_id.clone())
        };
        match later_stream(&conn).await {
            Ok((send, recv)) => Some(iroh_stream(conn, send, recv, peer_id)),
            Err(e) => {
                log::debug!(
                    "kept connection to {}: {e:#}; connecting again",
                    identity::short_id(&peer_id)
                );
                let mut pool = self.pool.locked();
                if pool
                    .get(key)
                    .is_some_and(|k| k.conn.stable_id() == conn.stable_id())
                {
                    pool.remove(key);
                }
                None
            }
        }
    }

    /// Accepts the next incoming connection and its operation stream.
    /// `None` once the endpoint is closed.
    pub async fn accept(&self) -> Option<Result<Stream>> {
        let incoming = self.ep.accept().await?;
        let cert = self.cert.clone();
        // The device that opened it looks for a better path.
        let hooks = RelayHooks {
            still_on: None,
            ..self.relay_hooks()
        };
        Some(
            async move {
                let conn = tokio::time::timeout(Duration::from_secs(20), incoming)
                    .await
                    .map_err(|_| anyhow!("handshake timed out"))?
                    .map_err(|e| anyhow!("{e}"))?;
                let (mut send, mut recv) =
                    tokio::time::timeout(Duration::from_secs(30), conn.accept_bi()).await??;
                let peer_id = exchange_certs(&mut send, &mut recv, &cert, &conn).await?;
                Ok(stream(conn, send, recv, peer_id, hooks))
            }
            .await,
        )
    }

    pub async fn close(&self) {
        self.ep.close().await;
    }

    pub fn key(&self) -> [u8; 32] {
        *self.ep.id().as_bytes()
    }
}

/// The first stream of a new connection, whose path is watched from now on.
fn stream(
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    peer_id: String,
    hooks: RelayHooks,
) -> Stream {
    watch_path(&conn, peer_id.clone(), hooks);
    iroh_stream(conn, send, recv, peer_id)
}

fn iroh_stream(conn: Connection, send: SendStream, recv: RecvStream, peer_id: String) -> Stream {
    let peer_addr = selected_addr(&conn).unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)));
    Stream {
        alpn: conn.alpn().to_vec(),
        inner: Inner::Iroh { send, recv, conn },
        peer_id,
        peer_addr,
    }
}

/// Client side: a later operation stream on a kept connection. The two
/// devices first exchange [`STREAM_ACCEPTED`]: a device that takes a single
/// stream per connection (an earlier build) never accepts this one, and this
/// fails within [`ACCEPT_WAIT`] for the caller to connect afresh, before
/// anything of the operation is sent.
async fn later_stream(conn: &Connection) -> Result<(SendStream, RecvStream)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&[STREAM_ACCEPTED]).await?;
    let mut byte = [0u8; 1];
    tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte))
        .await
        .map_err(|_| anyhow!("the other device didn't take a second stream"))??;
    if byte[0] != STREAM_ACCEPTED {
        bail!("unexpected answer {} on a kept connection", byte[0]);
    }
    Ok((send, recv))
}

/// Server side: the next operation stream on a connection the other device
/// keeps (its first stream came through [`Remote::accept`]); an error once
/// the connection closed. The other device sends [`STREAM_ACCEPTED`] first,
/// and gets it back. `peer_id` is the device verified on the first stream.
pub async fn next_stream(conn: &Connection, peer_id: &str) -> Result<Stream> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let mut byte = [0u8; 1];
    tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte)).await??;
    if byte[0] != STREAM_ACCEPTED {
        bail!("unexpected first byte {} on a kept connection", byte[0]);
    }
    send.write_all(&[STREAM_ACCEPTED]).await?;
    Ok(iroh_stream(conn.clone(), send, recv, peer_id.to_string()))
}

/// The IP address of the selected path, if it's a direct one.
pub(crate) fn selected_addr(conn: &Connection) -> Option<SocketAddr> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .and_then(|p| match p.remote_addr() {
            TransportAddr::Ip(a) => Some(*a),
            _ => None,
        })
}

/// Logs the connection's path when it changes (relay → direct is hole
/// punching succeeding), with the time since connecting; and tells
/// `hooks` when a direct path falls back to the relay, and while the
/// connection stays on it.
fn watch_path(conn: &Connection, peer_id: String, hooks: RelayHooks) {
    let peer = identity::short_id(&peer_id);
    let weak = conn.weak_handle();
    let path = |c: &Connection| {
        if is_relayed(c) {
            "relay".to_string()
        } else {
            match selected_addr(c) {
                Some(a) => format!("direct ({a})"),
                None => "direct".to_string(),
            }
        }
    };
    let mut last = path(conn);
    log::info!("connection to {peer}: {last}");
    let start = std::time::Instant::now();
    tokio::spawn(async move {
        let mut reminded = start;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let Some(c) = weak.upgrade() else { return };
            let now = path(&c);
            if now != last {
                log::info!(
                    "connection to {peer}: {last} → {now} after {:.1} s",
                    start.elapsed().as_secs_f64()
                );
                if now == "relay"
                    && let Some(f) = &hooks.fell_back
                {
                    let weak = c.weak_handle();
                    f(
                        peer_id.clone(),
                        Box::new(move || {
                            if let Some(c) = weak.upgrade() {
                                c.close(0u32.into(), b"a better path");
                            }
                        }),
                    );
                }
                last = now;
            }
            if last == "relay"
                && reminded.elapsed() >= RELAY_REMINDER
                && let Some(f) = &hooks.still_on
            {
                reminded = Instant::now();
                f(peer_id.clone());
            }
        }
    });
}

/// Whether the connection currently runs over the relay.
pub(crate) fn is_relayed(conn: &Connection) -> bool {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .is_none_or(|p| p.is_relay())
}

const MAX_CERT: usize = 16 << 10;

/// Both sides send their device certificate (length-prefixed DER) and check
/// the other's against the key iroh authenticated. Returns the peer's
/// device ID.
async fn exchange_certs(
    send: &mut SendStream,
    recv: &mut RecvStream,
    mine: &[u8],
    conn: &Connection,
) -> Result<String> {
    send.write_all(&(mine.len() as u32).to_be_bytes()).await?;
    send.write_all(mine).await?;
    let len = tokio::time::timeout(Duration::from_secs(20), recv.read_u32())
        .await
        .map_err(|_| anyhow!("peer sent no certificate"))?? as usize;
    if len > MAX_CERT {
        bail!("peer certificate too large");
    }
    let mut cert = vec![0u8; len];
    recv.read_exact(&mut cert).await?;
    let key = identity::cert_public_key(&cert)
        .ok_or_else(|| anyhow!("peer certificate isn't Ed25519"))?;
    if key != *conn.remote_id().as_bytes() {
        bail!("peer certificate doesn't match its key");
    }
    Ok(identity::fingerprint(&cert.into()))
}

/// Windows as on the LAN stack; Bbr3 congestion control (noq marks it
/// experimental: `REMOTESYNC_CC=cubic` or `newreno` switches back). iroh
/// manages keep-alives and idle timeouts per path itself.
fn transport_config() -> QuicTransportConfig {
    use noq::congestion;
    let mut b = QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(32 << 20))
        .receive_window(VarInt::from_u32(64 << 20))
        .send_window(64 << 20);
    b = match std::env::var("REMOTESYNC_CC").as_deref() {
        Ok("cubic") => b,
        Ok("newreno") => {
            b.congestion_controller_factory(Arc::new(congestion::NewRenoConfig::default()))
        }
        _ => b.congestion_controller_factory(Arc::new(congestion::Bbr3Config::default())),
    };
    if let Some(mtu) = std::env::var("REMOTESYNC_MTU")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        b = b.initial_mtu(mtu);
    }
    b.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Locked;
    use crate::transport::Kind;
    use tokio::io::AsyncWriteExt;

    async fn endpoint(dir: &std::path::Path, allow: AllowFn) -> (Identity, Remote) {
        let id = Identity::load_or_create(dir).unwrap();
        let cfg = RemoteConfig {
            loopback: true,
            relay_only: false,
            alpns: vec![b"test/1".to_vec()],
            ..Default::default()
        };
        let r = Remote::bind(&id, cfg, allow).await.unwrap();
        (id, r)
    }

    #[tokio::test]
    async fn connect_by_key_with_device_ids_and_gate() {
        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let a_key = Arc::new(std::sync::Mutex::new([0u8; 32]));
        let gate_key = a_key.clone();
        // B admits only A.
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(move |k| *k == *gate_key.locked())).await;
        let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (_c, rc) = endpoint(dirs[2].path(), Arc::new(|_| true)).await;
        *a_key.locked() = a.public_key();
        assert_eq!(ra.key(), a.public_key());

        let server = tokio::spawn({
            let rb = rb.clone();
            let a_id = a.id.clone();
            async move {
                let mut s = rb.accept().await.unwrap().unwrap();
                assert_eq!(s.peer_id, a_id);
                let mut buf = [0u8; 4];
                s.read_exact(&mut buf).await.unwrap();
                s.write_all(&buf).await.unwrap();
                s.finish().await;
            }
        });

        let b_addr = rb.addr();
        assert!(!b_addr.direct.is_empty());
        ra.add_peer(&b_addr).unwrap();
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        assert_eq!(s.peer_id, b.id);
        assert_eq!(s.kind(), Kind::Direct);
        s.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        s.finish().await;
        server.await.unwrap();

        // C isn't on B's list: refused at the handshake, promptly.
        let acceptor = tokio::spawn(async move { while rb.accept().await.is_some() {} });
        rc.add_peer(&b_addr).unwrap();
        let t = std::time::Instant::now();
        assert!(rc.connect(&b.public_key()).await.is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        acceptor.abort();
    }

    /// Sends `byte` on a new operation to `key` and returns the answer and
    /// the ID of the connection it went on.
    async fn ask(r: &Remote, key: &[u8; 32], byte: u8) -> (u8, usize) {
        let mut s = r.connect(key).await.unwrap();
        let conn = s.iroh_connection().unwrap().stable_id();
        s.write_all(&[byte]).await.unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).await.unwrap();
        s.finish().await;
        (b[0], conn)
    }

    /// Each operation is a stream on one kept connection (as the account's
    /// accept loop serves them), not a new connection each time.
    #[tokio::test]
    async fn operations_share_one_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        let rb2 = rb.clone();
        tokio::spawn(async move {
            while let Some(Ok(first)) = rb2.accept().await {
                tokio::spawn(async move {
                    let echo = |mut s: Stream| {
                        tokio::spawn(async move {
                            let mut b = [0u8; 1];
                            if s.read_exact(&mut b).await.is_ok() {
                                let _ = s.write_all(&[b[0] + 1]).await;
                                s.finish().await;
                            }
                        });
                    };
                    let conn = first.iroh_connection().unwrap();
                    let peer = first.peer_id.clone();
                    echo(first);
                    while let Ok(s) = next_stream(&conn, &peer).await {
                        echo(s);
                    }
                });
            }
        });
        ra.add_peer(&rb.addr()).unwrap();
        let (r1, c1) = ask(&ra, &b.public_key(), 1).await;
        let (r2, c2) = ask(&ra, &b.public_key(), 5).await;
        let (r3, c3) = ask(&ra, &b.public_key(), 9).await;
        assert_eq!((r1, r2, r3), (2, 6, 10));
        assert_eq!((c1, c1), (c2, c3), "one connection");
    }

    /// A device that takes one stream per connection (an earlier build)
    /// never accepts a second: the operation goes on a new connection
    /// instead, within `ACCEPT_WAIT`, and works.
    #[tokio::test]
    async fn a_device_taking_one_stream_per_connection_still_works() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        let rb2 = rb.clone();
        tokio::spawn(async move {
            while let Some(Ok(mut s)) = rb2.accept().await {
                tokio::spawn(async move {
                    // The earlier way: the first stream only, the
                    // connection held open a while.
                    let mut b = [0u8; 1];
                    if s.read_exact(&mut b).await.is_ok() {
                        let _ = s.write_all(&[b[0] + 1]).await;
                    }
                    let _conn = s.iroh_connection();
                    s.finish().await;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                });
            }
        });
        ra.add_peer(&rb.addr()).unwrap();
        let (r1, c1) = ask(&ra, &b.public_key(), 1).await;
        let t = Instant::now();
        let (r2, c2) = ask(&ra, &b.public_key(), 5).await;
        assert_eq!((r1, r2), (2, 6));
        assert_ne!(c1, c2, "a new connection");
        assert!(
            t.elapsed() < ACCEPT_WAIT + Duration::from_secs(3),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn peer_addr_round_trips() {
        let a = PeerAddr {
            key: "ab".repeat(32),
            relay: Some("https://relay.example.org./".into()),
            direct: vec!["192.0.2.1:5000".parse().unwrap()],
        };
        let k = a.key_bytes().unwrap();
        assert_eq!(hex(&k), a.key);
        assert!(parse_key("zz").is_err());
    }
}
