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
//!
//! An endpoint with a local path ([`RemoteConfig::local`]) also reaches
//! devices on the local network through its own socket (see
//! [`crate::local`]), as one more path of the same connection. Paths are
//! chosen in a fixed order: local, then internet (direct), then the relay
//! ([`Order`]); a connection moves between them while it runs.

use std::collections::HashMap;
use std::net::{SocketAddr, SocketAddrV4};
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

mod punching;
pub use punching::Signal;

use crate::Locked;
use crate::identity::{self, Identity};
use crate::local::{self, Local};
use crate::punch::path::{self as punched, Punched};
use crate::transport::{
    ACCEPT_WAIT, Inner, Kind, POOL_IDLE, PathWatch, Preference, STREAM_ACCEPTED, Stream, Transports,
};

/// Paths open at once on one connection (each side allows the other this
/// many; iroh's own is 8).
const MAX_PATHS: u32 = 32;

/// How often a quiet punched path is pinged.
const PUNCHED_KEEP_ALIVE: Duration = Duration::from_millis(2500);

/// How long a punched path may stay silent before it is abandoned and its
/// traffic moves to another path.
const PUNCHED_IDLE: Duration = Duration::from_secs(6);

/// How long a connection over the local path may take before the other
/// paths are tried (a local path that doesn't answer: a firewall).
const LOCAL_ATTEMPT: Duration = Duration::from_secs(3);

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
    /// The UDP port of its local path: with its private addresses among
    /// `direct`, where devices on its network reach it, mDNS or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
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
            local_port: None,
        }
    }

    /// Its local paths: its private IPv4 addresses with the port of its
    /// local path, if it said which.
    fn local_paths(&self) -> Vec<SocketAddrV4> {
        let Some(port) = self.local_port else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for a in &self.direct {
            if let SocketAddr::V4(v4) = a
                && crate::transport::is_local_ip(a.ip())
            {
                let at = SocketAddrV4::new(*v4.ip(), port);
                if !out.contains(&at) {
                    out.push(at);
                }
            }
        }
        out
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
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).context("key is not hexadecimal")?;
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
    /// The UDP port of a local path (see [`crate::local`]), 0 for any;
    /// `None`: no local path.
    pub local: Option<u16>,
    /// Punched paths on the connections (see [`crate::punch::path`]).
    pub punched: bool,
}

/// Chooses a connection's path in a fixed order: a local path while one
/// answers, then a direct path across the internet, the fastest of them,
/// then the relay. Round-trip times are compared only within a class, so
/// a momentary delay on the local network never moves traffic onto the
/// internet, and the relay, which every device shares, carries traffic only
/// when nothing else answers.
#[derive(Debug)]
struct Order;

impl Order {
    fn class(addr: &iroh::endpoint::transports::Addr) -> u8 {
        use iroh::endpoint::transports::Addr;
        match addr {
            Addr::Custom(c) if c.id() == local::LOCAL_ID => 0,
            Addr::Ip(_) | Addr::Custom(_) => 1,
            Addr::Relay(..) => 2,
        }
    }
}

impl iroh::endpoint::transports::PathSelector for Order {
    fn select(
        &self,
        ctx: &iroh::endpoint::transports::PathSelectionContext<'_>,
    ) -> iroh::endpoint::transports::PathSelection {
        let mut selection = iroh::endpoint::transports::PathSelection::none();
        if let Some(path) = ctx
            .paths()
            .filter_map(|p| {
                let rtt = p.stats()?.rtt;
                Some((Self::class(&p.network_path().remote()), rtt, p))
            })
            .min_by_key(|(class, rtt, _)| (*class, *rtt))
            .map(|(_, _, p)| p)
        {
            selection.set(&path);
        }
        selection
    }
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

/// Serves a stream another device opened.
pub type StreamFn = Arc<dyn Fn(Stream) + Send + Sync>;

/// How often a connection this device opened, while on the relay, tries a
/// punched path again (within the back-off).
const RELAY_REMINDER: Duration = Duration::from_secs(5);

/// A connection kept for the next operations to a device, with that
/// device's ID (verified on its first stream) and when it was last used.
struct Kept {
    conn: Connection,
    peer_id: String,
    used: Instant,
    /// Each stream on it holds a clone (see `Inner::Iroh`).
    lease: Arc<()>,
}

impl Kept {
    fn new(conn: Connection, peer_id: String) -> Kept {
        Kept {
            conn,
            peer_id,
            used: Instant::now(),
            lease: Arc::new(()),
        }
    }
}

#[derive(Clone)]
pub struct Remote {
    ep: iroh::Endpoint,
    lookup: iroh::address_lookup::memory::MemoryLookup,
    cert: Arc<Vec<u8>>,
    alpns: Arc<Vec<Vec<u8>>>,
    /// TCP+TLS, where UDP doesn't get through.
    tcp: Arc<Transports>,
    /// When to punch paths of our own, and how (see `punching.rs`).
    punching: Arc<punching::Punching>,
    /// One connection per device key, each operation a stream on it: as on
    /// the local network (`POOL_IDLE`), so that a device reached only
    /// through the relay is not connected to afresh for every operation.
    pool: Arc<std::sync::Mutex<HashMap<[u8; 32], Kept>>>,
    /// The local path, if this endpoint has one.
    local: Option<Local>,
    /// The punched paths' transport, if this endpoint carries them.
    punched: Option<Punched>,
    /// What is known of each device: its address from the account server
    /// and its local addresses (from mDNS), given to iroh together.
    peers: Arc<std::sync::Mutex<HashMap<[u8; 32], Known>>>,
    /// Connections the other devices opened, by key: operations to them
    /// open streams on these too, so two devices share one connection.
    accepted: Arc<std::sync::Mutex<HashMap<[u8; 32], Kept>>>,
    /// Serves the streams the other side opens (on connections either side
    /// opened).
    on_stream: Arc<std::sync::Mutex<Option<StreamFn>>>,
    /// The relay in use, if any.
    relay: Arc<std::sync::Mutex<Option<RelayUrl>>>,
    /// One connection attempt per device at a time.
    connecting: Arc<std::sync::Mutex<HashMap<[u8; 32], Attempt>>>,
    /// The runtime the endpoint was bound on, for what [`Remote::set_local`]
    /// starts (it is called from threads outside it, such as mDNS's).
    rt: tokio::runtime::Handle,
}

/// One connection attempt to a device: those starting meanwhile wait for it.
type Attempt = Arc<tokio::sync::Mutex<()>>;

/// What a [`Remote`] knows of a device, from the endpoint layer and from
/// its connections.
#[derive(Default)]
struct Known {
    /// Online through the account server, as it lists the device.
    online: bool,
    /// Its address, as the account server lists it.
    addr: Option<PeerAddr>,
    /// Its addresses on this network as mDNS finds them, with its listening
    /// port.
    found: Vec<SocketAddr>,
    /// The addresses it was last reached at.
    remembered: Vec<SocketAddr>,
    /// The other device's address on a punched path.
    punched: Option<SocketAddr>,
    /// Its device ID, once a connection told it (for the log).
    id: Option<String>,
}

impl Remote {
    pub async fn bind(identity: &Identity, cfg: RemoteConfig, allow: AllowFn) -> Result<Remote> {
        if cfg.alpns.is_empty() {
            bail!("an endpoint requires at least one protocol (ALPN)");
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
            // None yet: one can be added later (`Remote::set_relay`).
            None => RelayMode::Custom(RelayMap::empty()),
        };
        let local = match cfg.local {
            Some(port) => Some(Local::bind(port, cfg.loopback)?),
            None => None,
        };
        let mut builder = iroh::endpoint::Builder::empty()
            .secret_key(secret)
            .alpns(cfg.alpns.clone())
            .relay_mode(relay_mode)
            .address_lookup(lookup.clone())
            .hooks(Gate(allow))
            .crypto_provider(identity::provider())
            .transport_config(transport_config())
            .path_selector(Arc::new(Order));
        if let Some(l) = &local {
            builder = builder.add_custom_transport(Arc::new(l.clone()));
        }
        let punched = cfg.punched.then(Punched::default);
        // A punched path crosses the internet: pinged less often than a local
        // one (each ping costs traffic while a connection stays open, and
        // keeps the routers' mappings), and given longer before it counts as
        // gone, as a path across the internet stalls now and then.
        iroh::endpoint::transports::set_custom_path_timers(
            punched::PUNCHED_ID,
            PUNCHED_KEEP_ALIVE,
            PUNCHED_IDLE,
        );
        if let Some(p) = &punched {
            builder = builder.add_custom_transport(Arc::new(p.clone()));
        }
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
        let tcp = Arc::new(Transports::new(
            identity.server_config(&cfg.alpns)?,
            identity.client_config(&cfg.alpns)?,
        )?);
        Ok(Remote {
            ep,
            lookup,
            cert: Arc::new(identity.cert.as_ref().to_vec()),
            alpns: Arc::new(cfg.alpns),
            tcp,
            punching: Arc::default(),
            pool: Arc::default(),
            local,
            punched,
            peers: Arc::default(),
            accepted: Arc::default(),
            connecting: Arc::default(),
            on_stream: Arc::default(),
            relay: Arc::new(std::sync::Mutex::new(
                cfg.relay_url
                    .as_deref()
                    .and_then(|u| RelayUrl::from_str(u).ok()),
            )),
            rt: tokio::runtime::Handle::current(),
        })
    }

    /// The UDP port of the local path, if this endpoint has one: announced
    /// by mDNS, for the other devices on the network to reach it.
    pub fn local_port(&self) -> Option<u16> {
        self.local.as_ref().map(Local::port)
    }

    /// Tells the endpoint where a device may be on this network (replacing
    /// what it knew before): the addresses mDNS finds for it and those it was
    /// last reached at, each with its listening port. The IPv4 ones on a
    /// local network are its local paths, at once on a connection open to it
    /// (when this device opened it); all of them are tried over TCP when UDP
    /// doesn't get through.
    pub fn set_lan(
        &self,
        key: &[u8; 32],
        found: Vec<SocketAddr>,
        remembered: Vec<SocketAddr>,
    ) -> Result<()> {
        let id = endpoint_id(key)?;
        let relay = self.relay.locked().clone();
        let added: Vec<TransportAddr> = {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            if known.found == found && known.remembered == remembered {
                return Ok(());
            }
            let before = known.local_paths();
            known.found = found;
            known.remembered = remembered;
            self.lookup.set_endpoint_info(merged(id, known, relay)?);
            known
                .local_paths()
                .into_iter()
                .filter(|a| !before.contains(a))
                .map(|a| TransportAddr::Custom(local::addr(a)))
                .collect()
        };
        self.open_now(id, added);
        Ok(())
    }

    /// Tells the endpoint about a device the account server lists: whether it
    /// is online, and its address (none before it said where it is: every
    /// device attaches to the server's relay, so the key and that relay are
    /// enough to reach it).
    pub fn set_listed(&self, key: &[u8; 32], online: bool, addr: Option<PeerAddr>) -> Result<()> {
        let id = endpoint_id(key)?;
        let relay = self.relay.locked().clone();
        let at = match (&addr, online) {
            (Some(a), true) => format!("{:?} {:?}", a.relay, a.direct),
            _ => "offline".to_string(),
        };
        let added: Vec<TransportAddr> = {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            let before = known.local_paths();
            // Listed offline after being online: it may have quit or
            // restarted, and an idle connection kept to it is closed, for the
            // next operation to connect afresh. It may as well have lost the
            // server only, or gone to sleep: whatever runs carries on.
            if known.online && !online {
                self.close_idle(key);
            }
            known.online = online;
            known.addr = addr;
            self.lookup.set_endpoint_info(merged(id, known, relay)?);
            known
                .local_paths()
                .into_iter()
                .filter(|a| !before.contains(a))
                .map(|a| TransportAddr::Custom(local::addr(a)))
                .collect()
        };
        self.punch_seen(key, at);
        self.open_now(id, added);
        Ok(())
    }

    /// Local paths learnt now: paths of the connections already open to
    /// the device too.
    fn open_now(&self, id: EndpointId, added: Vec<TransportAddr>) {
        if self.local.is_none() || added.is_empty() {
            return;
        }
        let ep = self.ep.clone();
        let addr = EndpointAddr::from_parts(id, added);
        self.rt.spawn(async move {
            let _ = tokio::time::timeout(CONNECT_TIMEOUT, ep.add_remote_addrs(addr)).await;
        });
    }

    /// The path of the connection to the device with this key now: the one
    /// operations use (see `shared_stream`), or else the other one.
    pub fn path(&self, key: &[u8; 32]) -> Option<crate::transport::Path> {
        let path = |pool: &std::sync::Mutex<HashMap<[u8; 32], Kept>>| {
            let conn = pool
                .locked()
                .get(key)
                .filter(|k| k.conn.close_reason().is_none())
                .map(|k| k.conn.clone())?;
            has_selected(&conn).then(|| crate::transport::iroh_path(&conn))
        };
        let (first, second) = if self.key() < *key {
            (&self.pool, &self.accepted)
        } else {
            (&self.accepted, &self.pool)
        };
        path(first).or_else(|| path(second))
    }

    /// Whether the account server lists the device with this key online.
    fn listed_online(&self, key: &[u8; 32]) -> bool {
        self.peers.locked().get(key).is_some_and(|k| k.online)
    }

    /// The device with this key, for the log: its device ID once known.
    fn label(&self, key: &[u8; 32]) -> String {
        match self.peers.locked().get(key).and_then(|k| k.id.clone()) {
            Some(id) => identity::short_id(&id),
            None => hex(key).get(..8).unwrap_or_default().to_string(),
        }
    }

    /// Whether this endpoint carries punched paths on its connections.
    pub fn carries_punched(&self) -> bool {
        self.punched.is_some()
    }

    /// Adds the socket a punch to the device with this key won, met at its
    /// address `to`: a path of the connection to it, at once if one is open
    /// (when this device opened it), and of the next one otherwise.
    pub fn add_punched(
        &self,
        key: &[u8; 32],
        sock: Arc<tokio::net::UdpSocket>,
        to: SocketAddr,
    ) -> Result<()> {
        let Some(p) = &self.punched else {
            bail!("this endpoint carries no punched paths");
        };
        let id = endpoint_id(key)?;
        p.add(sock, to);
        {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            // One punched path per device: a newer punch replaces the
            // earlier one (two at once, each way, make two).
            if let Some(before) = known.punched.filter(|b| *b != to) {
                p.remove(before);
            }
            known.punched = Some(to);
            self.lookup
                .set_endpoint_info(merged(id, known, self.relay.locked().clone())?);
        }
        let ours = self.pool.locked().contains_key(key);
        let theirs = self.accepted.locked().contains_key(key);
        log::info!(
            "punched path to {to}: {}",
            match (ours, theirs) {
                (true, _) => "opening it on the connection this device opened",
                (false, true) => "the other device opens it on the connection it opened",
                (false, false) => "no connection yet: the next one takes it",
            }
        );
        let ep = self.ep.clone();
        let addr = EndpointAddr::from_parts(id, [TransportAddr::Custom(punched::addr(to))]);
        self.rt.spawn(async move {
            let _ = tokio::time::timeout(CONNECT_TIMEOUT, ep.add_remote_addrs(addr)).await;
        });
        Ok(())
    }

    /// The other device's address on the punched path to it, if one was
    /// added.
    pub fn punched_to(&self, key: &[u8; 32]) -> Option<SocketAddr> {
        self.peers.locked().get(key).and_then(|k| k.punched)
    }

    /// Whether a punched path to the device with this key was added only now,
    /// or has heard from it lately: no new punch is needed.
    pub fn punched_fresh(&self, key: &[u8; 32]) -> bool {
        let Some(p) = &self.punched else {
            return false;
        };
        self.peers
            .locked()
            .get(key)
            .and_then(|k| k.punched)
            .is_some_and(|to| p.fresh(to))
    }

    /// Whether a punched path to the device with this key is held, and has
    /// heard from it lately.
    pub fn has_punched(&self, key: &[u8; 32]) -> bool {
        let Some(p) = &self.punched else {
            return false;
        };
        self.peers
            .locked()
            .get(key)
            .and_then(|k| k.punched)
            .is_some_and(|to| p.has(to))
    }

    /// Whether a local address of the device with this key is known.
    pub fn has_local(&self, key: &[u8; 32]) -> bool {
        self.peers
            .locked()
            .get(key)
            .is_some_and(|k| !k.local_paths().is_empty())
    }

    /// This device's current address (key, home relay, direct candidates),
    /// to publish through the coordination server.
    pub fn addr(&self) -> PeerAddr {
        PeerAddr {
            local_port: self.local_port(),
            ..PeerAddr::from_iroh(&self.ep.addr())
        }
    }

    /// Waits until the address changes (new relay, new public address after
    /// a network change), then returns the new one.
    pub async fn addr_changed(&self) -> PeerAddr {
        use n0_watcher::Watcher;
        let mut w = self.ep.watch_addr();
        let _ = w.updated().await;
        PeerAddr {
            local_port: self.local_port(),
            ..PeerAddr::from_iroh(&w.get())
        }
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
        self.set_listed(&addr.key_bytes()?, true, Some(addr.clone()))
    }

    pub fn remove_peer(&self, key: &[u8; 32]) {
        self.peers.locked().remove(key);
        if let Ok(id) = endpoint_id(key) {
            self.lookup.remove_endpoint_info(id);
        }
    }

    /// Connects to the device with this key, by any path iroh can find.
    pub async fn connect(&self, key: &[u8; 32]) -> Result<Stream> {
        self.close_unused();
        // A connection either device opened: one per pair of devices.
        if let Some(s) = self.shared_stream(key).await {
            return Ok(s);
        }
        // Operations starting together wait for one connection, and share it.
        let one = self.connecting.locked().entry(*key).or_default().clone();
        let _one = one.lock().await;
        if let Some(s) = self.shared_stream(key).await {
            return Ok(s);
        }
        let id = endpoint_id(key)?;
        // Through the account server: both devices start iroh's hole punching.
        if self.listed_online(key)
            && let Some(signal) = self.signal()
        {
            signal.introduce(key);
        }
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
        let lease = {
            let kept = Kept::new(conn.clone(), peer_id.clone());
            let lease = kept.lease.clone();
            self.pool.locked().insert(*key, kept);
            lease
        };
        // The other device opens streams on it too.
        self.serve_streams(conn.clone(), peer_id.clone(), &lease);
        self.watch_path(&conn, *key, peer_id.clone(), true);
        Ok(iroh_stream(conn, send, recv, peer_id, Some(lease)))
    }

    /// Opens a stream to the device with this key, by the best path that
    /// forms: a connection open to it (either device's), or a new one, over
    /// the local path first when the device may be on this network (briefly,
    /// so that one that doesn't answer leaves time for the rest), then,
    /// while the account server lists it online, a punched path of our own
    /// when it isn't on this network, iroh's own paths and the relay; then
    /// TCP to its addresses on this network, where UDP doesn't get through.
    /// Fails with every attempt's error, for the caller to tell the user
    /// (none when there was nothing to try).
    pub async fn open(
        &self,
        key: &[u8; 32],
        pref: Preference,
    ) -> std::result::Result<Stream, Vec<anyhow::Error>> {
        let label = self.label(key);
        let mut errors = Vec::new();
        let (online, on_this_network, tcp) = {
            let peers = self.peers.locked();
            let known = peers.get(key);
            let mut tcp: Vec<SocketAddr> = known
                .map(|k| k.found.iter().chain(&k.remembered).copied().collect())
                .unwrap_or_default();
            tcp.sort_by_key(SocketAddr::is_ipv6);
            tcp.dedup();
            (
                known.is_some_and(|k| k.online),
                known.is_some_and(|k| !k.found.is_empty()),
                tcp,
            )
        };
        if pref != Preference::Tcp {
            if self.has_local(key) {
                match tokio::time::timeout(LOCAL_ATTEMPT, self.connect(key)).await {
                    Ok(Ok(s)) => return Ok(s),
                    Ok(Err(e)) => {
                        log::debug!("no local path to {label}: {e:#}");
                        errors.push(e);
                    }
                    Err(_) => {
                        log::debug!("no local path to {label}: timed out");
                        errors.push(anyhow!("the local path timed out"));
                    }
                }
            }
            if online {
                if !on_this_network && let Err(e) = self.punched_path_to(key).await {
                    log::debug!("no punched path to {label}: {e:#}");
                }
                match self.connect(key).await {
                    Ok(s) => return Ok(s),
                    Err(e) => {
                        log::debug!("connecting to {label} through the account: {e:#}");
                        errors.push(e);
                    }
                }
            }
        }
        if pref != Preference::Quic {
            for addr in tcp {
                match self.tcp.connect(addr).await {
                    Ok(s) => return Ok(s),
                    Err(e) => {
                        log::debug!("connecting to {label} at {addr} over TCP: {e:#}");
                        errors.push(e);
                    }
                }
            }
        }
        // Empty: nothing to try (not online, and no address on this network).
        Err(errors)
    }

    /// A stream on a connection either device opened. When both opened one
    /// (at the same moment), both use the one the device with the lower key
    /// opened, and the other closes once unused (see `close_unused`).
    async fn shared_stream(&self, key: &[u8; 32]) -> Option<Stream> {
        if self.key() < *key {
            if let Some(s) = self.kept_stream(&self.pool, key, true).await {
                return Some(s);
            }
            self.kept_stream(&self.accepted, key, false).await
        } else {
            if let Some(s) = self.kept_stream(&self.accepted, key, false).await {
                return Some(s);
            }
            self.kept_stream(&self.pool, key, true).await
        }
    }

    /// Closes the connection this device opened to the device with this key,
    /// if no stream runs on it. (One the other device opened doesn't count
    /// its streams here, and stays: if it is dead, the next operation finds
    /// out within [`ACCEPT_WAIT`].)
    fn close_idle(&self, key: &[u8; 32]) {
        let mut pool = self.pool.locked();
        if pool
            .get(key)
            .is_some_and(|k| Arc::strong_count(&k.lease) == 1)
            && let Some(k) = pool.remove(key)
        {
            log::debug!(
                "connection to {}: closed, idle and the device went offline",
                identity::short_id(&k.peer_id)
            );
            k.conn.close(0u32.into(), b"offline");
        }
    }

    /// Closes the connections this device opened that have been unused for
    /// [`POOL_IDLE`] and carry no stream any more (telling the other device),
    /// so that a pair of devices doesn't keep two.
    fn close_unused(&self) {
        let now = Instant::now();
        self.pool.locked().retain(|_, k| {
            if k.conn.close_reason().is_some() {
                return false;
            }
            let unused =
                now.duration_since(k.used) >= POOL_IDLE && Arc::strong_count(&k.lease) == 1;
            if unused {
                k.conn.close(0u32.into(), b"unused");
            }
            !unused
        });
    }

    /// Serves the streams the other device opens on a connection this one
    /// opened, through [`Remote::on_stream`], until it closes.
    fn serve_streams(&self, conn: Connection, peer_id: String, lease: &Arc<()>) {
        let on_stream = self.on_stream.clone();
        // Weak: waiting for the next stream holds no lease.
        let lease = Arc::downgrade(lease);
        self.rt.spawn(async move {
            loop {
                match leased_stream(&conn, &peer_id, Some(&lease)).await {
                    Ok(s) => {
                        let f = on_stream.locked().clone();
                        match f {
                            Some(f) => f(s),
                            None => drop(s),
                        }
                    }
                    Err(_) if conn.close_reason().is_none() => {}
                    Err(_) => break,
                }
            }
        });
    }

    /// Who serves the streams other devices open on connections this one
    /// opened (those on connections they opened come through
    /// [`Remote::accept`] and [`next_stream`]).
    pub fn on_stream(&self, f: StreamFn) {
        *self.on_stream.locked() = Some(f);
    }

    /// Uses `url` as the relay (with `token`, and QUIC address discovery on
    /// `quic_port` if the relay runs it), in place of any before: once
    /// signed in to an account.
    pub async fn set_relay(
        &self,
        url: &str,
        token: Option<String>,
        quic_port: Option<u16>,
    ) -> Result<()> {
        let url = RelayUrl::from_str(url).context("bad relay URL")?;
        let mut rc = RelayConfig::new(url.clone(), quic_port.map(iroh_relay::RelayQuicConfig::new));
        if let Some(t) = token {
            rc = rc.with_auth_token(t);
        }
        let before = self.relay.locked().replace(url.clone());
        if let Some(b) = before.filter(|b| *b != url) {
            self.ep.remove_relay(&b).await;
        }
        self.ep.insert_relay(url, Arc::new(rc)).await;
        // Signed in (again): punches that failed before may work now.
        self.punch_reset();
        Ok(())
    }

    /// Stops using the relay: signed out.
    pub async fn clear_relay(&self) {
        let before = self.relay.locked().take();
        if let Some(b) = before {
            self.ep.remove_relay(&b).await;
        }
    }

    /// The network may have changed (the computer woke up): the endpoint
    /// looks again at once.
    pub async fn network_change(&self) {
        self.ep.network_change().await;
    }

    /// A new stream on a kept connection to the device with this key, from
    /// `pool` (this device opened it, if `ours`), if there is one that takes
    /// it.
    async fn kept_stream(
        &self,
        pool: &std::sync::Mutex<HashMap<[u8; 32], Kept>>,
        key: &[u8; 32],
        ours: bool,
    ) -> Option<Stream> {
        let (conn, peer_id, lease) = {
            let mut pool = pool.locked();
            pool.retain(|_, k| k.conn.close_reason().is_none());
            let k = pool.get_mut(key)?;
            k.used = Instant::now();
            (
                k.conn.clone(),
                k.peer_id.clone(),
                ours.then(|| k.lease.clone()),
            )
        };
        match later_stream(&conn).await {
            Ok((send, recv)) => Some(iroh_stream(conn, send, recv, peer_id, lease)),
            Err(e) => {
                log::debug!(
                    "kept connection to {}: {e:#}; connecting again",
                    identity::short_id(&peer_id)
                );
                let mut pool = pool.locked();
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
        let accepted = self.accepted.clone();
        let me = self.clone();
        Some(
            async move {
                let conn = tokio::time::timeout(Duration::from_secs(20), incoming)
                    .await
                    .map_err(|_| anyhow!("handshake timed out"))?
                    .map_err(|e| anyhow!("{e}"))?;
                let (mut send, mut recv) =
                    tokio::time::timeout(Duration::from_secs(30), conn.accept_bi()).await??;
                let peer_id = exchange_certs(&mut send, &mut recv, &cert, &conn).await?;
                // Operations from this device to it use it too.
                let key = *conn.remote_id().as_bytes();
                accepted
                    .locked()
                    .insert(key, Kept::new(conn.clone(), peer_id.clone()));
                // (The device that opened it keeps looking for a better path.)
                me.watch_path(&conn, key, peer_id.clone(), false);
                Ok(iroh_stream(conn, send, recv, peer_id, None))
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

impl Remote {
    /// Logs the connection's path as it changes, from the path signal; and
    /// tries a punched path when the connection falls back to the relay, and,
    /// on a connection this device opened (`ours`), again and again while it
    /// stays there. Ends with the connection.
    fn watch_path(&self, conn: &Connection, key: [u8; 32], peer_id: String, ours: bool) {
        self.peers.locked().entry(key).or_default().id = Some(peer_id.clone());
        let peer = identity::short_id(&peer_id);
        let describe = |p: &crate::transport::Path| match (p.kind, p.addr) {
            (Kind::Relay, _) => "relay".to_string(),
            (kind, Some(a)) => format!("{kind} ({a})"),
            (kind, None) => kind.to_string(),
        };
        let mut watch = PathWatch::of(conn);
        // Logged once a path is selected (none for a moment at first, at times).
        let mut last = has_selected(conn).then(|| describe(&watch.now()));
        if let Some(now) = &last {
            log::info!("connection to {peer}: {now}");
        }
        let weak = conn.weak_handle();
        let me = self.clone();
        let start = Instant::now();
        self.rt.spawn(async move {
            let mut reminded = start;
            loop {
                let changed = tokio::select! {
                    p = watch.changed() => p,
                    () = tokio::time::sleep(RELAY_REMINDER) => None,
                };
                let Some(c) = weak.upgrade() else { return };
                if c.close_reason().is_some() {
                    return;
                }
                if let Some(p) = changed {
                    let now = describe(&p);
                    match &last {
                        None => log::info!("connection to {peer}: {now}"),
                        Some(before) if *before != now => {
                            log::info!(
                                "connection to {peer}: {before} → {now} after {:.1} s",
                                start.elapsed().as_secs_f64()
                            );
                            if p.kind == Kind::Relay {
                                me.punch_soon(&key, true);
                            }
                        }
                        Some(_) => {}
                    }
                    last = Some(now);
                }
                if ours && last.as_deref() == Some("relay") && reminded.elapsed() >= RELAY_REMINDER
                {
                    reminded = Instant::now();
                    me.punch_soon(&key, false);
                }
            }
        });
    }
}

impl Known {
    /// Its local paths: from mDNS and memory, and as the server lists it.
    fn local_paths(&self) -> Vec<SocketAddrV4> {
        let mut out = Vec::new();
        for a in self.found.iter().chain(&self.remembered) {
            if let SocketAddr::V4(v4) = a
                && crate::transport::is_local_ip(a.ip())
                && !out.contains(v4)
            {
                out.push(*v4);
            }
        }
        for a in self.addr.iter().flat_map(PeerAddr::local_paths) {
            if !out.contains(&a) {
                out.push(a);
            }
        }
        out
    }
}

/// A device's addresses for iroh: those from the account server (or, online
/// but not yet located, the relay: every device attaches to it), its local
/// paths and its punched path.
fn merged(id: EndpointId, known: &Known, relay: Option<RelayUrl>) -> Result<EndpointAddr> {
    let mut addrs: Vec<TransportAddr> = match (&known.addr, relay) {
        (Some(a), _) => a.to_iroh()?.addrs.into_iter().collect(),
        (None, Some(r)) if known.online => vec![TransportAddr::Relay(r)],
        (None, _) => Vec::new(),
    };
    addrs.extend(
        known
            .local_paths()
            .into_iter()
            .map(|a| TransportAddr::Custom(local::addr(a))),
    );
    addrs.extend(
        known
            .punched
            .map(|a| TransportAddr::Custom(punched::addr(a))),
    );
    Ok(EndpointAddr::from_parts(id, addrs))
}

fn iroh_stream(
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    peer_id: String,
    lease: Option<Arc<()>>,
) -> Stream {
    let peer_addr = selected_addr(&conn).unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)));
    // Every stream starts as bulk data, until its operation says otherwise
    // (QUIC's default priority, 0, would rank it below bulk).
    let _ = send.set_priority(crate::transport::Class::Bulk.priority());
    Stream {
        alpn: conn.alpn().to_vec(),
        peer_key: Some(*conn.remote_id().as_bytes()),
        meter: None,
        inner: Inner::Iroh {
            send,
            recv,
            conn,
            _lease: lease,
        },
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
        .map_err(|_| anyhow!("the other device did not accept a second stream"))??;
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
    leased_stream(conn, peer_id, None).await
}

/// [`next_stream`], the stream holding a lease of `lease` (on a connection
/// this device opened), taken once the stream has come.
async fn leased_stream(
    conn: &Connection,
    peer_id: &str,
    lease: Option<&std::sync::Weak<()>>,
) -> Result<Stream> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let mut byte = [0u8; 1];
    tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte)).await??;
    if byte[0] != STREAM_ACCEPTED {
        bail!("unexpected first byte {} on a kept connection", byte[0]);
    }
    send.write_all(&[STREAM_ACCEPTED]).await?;
    let lease = lease.and_then(std::sync::Weak::upgrade);
    Ok(iroh_stream(
        conn.clone(),
        send,
        recv,
        peer_id.to_string(),
        lease,
    ))
}

/// The IP address of the selected path, if it's a direct or a local one.
pub(crate) fn selected_addr(conn: &Connection) -> Option<SocketAddr> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .and_then(|p| match p.remote_addr() {
            TransportAddr::Ip(a) => Some(*a),
            TransportAddr::Custom(c) => local::socket_addr(c)
                .map(SocketAddr::V4)
                .or_else(|| punched::socket_addr(c)),
            _ => None,
        })
}

/// Whether the connection currently runs over a local path.
pub(crate) fn is_local(conn: &Connection) -> bool {
    conn.paths().iter().find(|p| p.is_selected()).is_some_and(
        |p| matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == local::LOCAL_ID),
    )
}

/// Whether the connection currently runs over the relay. A moment with no
/// path selected, which iroh passes through while it changes paths, is not.
pub(crate) fn is_relayed(conn: &Connection) -> bool {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .is_some_and(|p| p.is_relay())
}

/// Whether the connection currently runs over a punched path.
pub(crate) fn is_punched(conn: &Connection) -> bool {
    conn.paths().iter().find(|p| p.is_selected()).is_some_and(
        |p| matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == punched::PUNCHED_ID),
    )
}

/// Whether iroh has selected a path for the connection: not for a moment
/// while it changes paths.
pub(crate) fn has_selected(conn: &Connection) -> bool {
    conn.paths().iter().any(|p| p.is_selected())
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
        .ok_or_else(|| anyhow!("the peer's certificate is not Ed25519"))?;
    if key != *conn.remote_id().as_bytes() {
        bail!("the peer's certificate does not match its key");
    }
    Ok(identity::fingerprint(&cert.into()))
}

/// Windows as on the LAN stack; congestion control by traffic class
/// (`classes.rs`: Cubic, with room in its window for real-time and
/// interactive streams). `REMOTESYNC_CC=bbr3` selects Bbr3 started afresh
/// after any quiet spell (`restart.rs`), which stalled a remote desktop at
/// keyframes on some paths; `cubic` or `newreno` noq's own. iroh manages
/// keep-alives and idle timeouts per path itself.
fn transport_config() -> QuicTransportConfig {
    use noq::congestion;
    let mut b = QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(32 << 20))
        .receive_window(VarInt::from_u32(64 << 20))
        .send_window(64 << 20)
        // Back pressure: a stream at its limit waits to write until the peer
        // acknowledges some of it. A real-time stream holds about 200 ms of a
        // remote desktop at 20 Mbit/s, so that its writer drops what can't be
        // sent in time instead of queueing it (the host's queue drops frames
        // until a keyframe); an interactive one 1 MB (SSH through a tunnel:
        // 25 MB/s at 40 ms). Instruments' streams and bulk data are bounded by
        // the connection's window only.
        .send_buffer_by_priority(vec![
            (crate::transport::Class::RealTime.priority(), 512 << 10),
            (crate::transport::Class::Interactive.priority(), 1 << 20),
        ])
        // Room for paths: iroh's hole punching tries each of the other
        // device's addresses, and on a connection between two networks those
        // that never answer hold their place until they time out, round after
        // round. With iroh's 8, a punched or local path added to a running
        // connection found no place to open.
        .max_concurrent_multipath_paths(MAX_PATHS);
    b = match std::env::var("REMOTESYNC_CC").as_deref() {
        Ok("cubic") => b,
        Ok("newreno") => {
            b.congestion_controller_factory(Arc::new(congestion::NewRenoConfig::default()))
        }
        // Bbr3, started afresh after any quiet spell (see `restart.rs`).
        Ok("bbr3") => {
            b.congestion_controller_factory(Arc::new(crate::restart::RestartingConfig::default()))
        }
        // By traffic class (see `classes.rs`).
        _ => b.congestion_controller_factory(Arc::new(crate::classes::ClassesConfig::default())),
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

    /// A device listed offline after being online (it may only have lost the
    /// server): a stream that runs carries on, on either side, and an idle
    /// connection to it is closed.
    #[tokio::test]
    async fn a_device_gone_offline_loses_only_an_idle_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        let (a_addr, b_addr) = (ra.addr(), rb.addr());
        ra.add_peer(&b_addr).unwrap();
        let (a_key, b_key) = (a.public_key(), b.public_key());
        ra.set_listed(&b_key, true, Some(b_addr.clone())).unwrap();
        rb.set_listed(&a_key, true, Some(a_addr)).unwrap();
        let accepting = {
            let rb = rb.clone();
            tokio::spawn(async move { rb.accept().await.unwrap().unwrap() })
        };
        let mut s = ra.connect(&b_key).await.unwrap();
        let conn = s.iroh_connection().unwrap();
        s.write_all(b"one").await.unwrap();
        let mut theirs = accepting.await.unwrap();
        let mut buf = [0u8; 3];
        theirs.read_exact(&mut buf).await.unwrap();

        // Both listed offline to each other while the stream runs.
        ra.set_listed(&b_key, false, None).unwrap();
        rb.set_listed(&a_key, false, None).unwrap();
        s.write_all(b"two").await.unwrap();
        theirs.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"two");
        theirs.write_all(b"yes").await.unwrap();
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"yes");
        assert!(conn.close_reason().is_none());

        // Online again, and offline once the stream has ended: closed.
        ra.set_listed(&b_key, true, Some(b_addr)).unwrap();
        tokio::join!(s.finish(), theirs.finish());
        ra.set_listed(&b_key, false, None).unwrap();
        assert!(conn.close_reason().is_some());
    }

    /// A stream starts as bulk data, and its class sets its priority, on
    /// either device.
    #[tokio::test]
    async fn a_streams_class_is_its_priority() {
        use crate::transport::Class;
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        let priority = |s: &Stream| match &s.inner {
            Inner::Iroh { send, .. } => send.priority().unwrap(),
            Inner::Tcp(_) => panic!("not on iroh"),
        };
        let b_addr = rb.addr();
        let server = tokio::spawn(async move {
            let mut s = rb.accept().await.unwrap().unwrap();
            let mut buf = [0u8; 1];
            s.read_exact(&mut buf).await.unwrap();
            let before = priority(&s);
            s.set_class(Class::Interactive);
            let after = priority(&s);
            s.write_all(&buf).await.unwrap();
            s.finish().await;
            (before, after)
        });
        ra.add_peer(&b_addr).unwrap();
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        assert_eq!(priority(&s), Class::Bulk.priority());
        s.set_class(Class::RealTime);
        assert_eq!(priority(&s), i32::MAX);
        s.write_all(b"x").await.unwrap();
        let mut buf = [0u8; 1];
        s.read_exact(&mut buf).await.unwrap();
        s.finish().await;
        assert_eq!(
            server.await.unwrap(),
            (Class::Bulk.priority(), Class::Interactive.priority())
        );
    }

    /// A tunnel's stream drops to bulk as it sends a lot, by itself.
    #[tokio::test]
    async fn a_heavy_tunnel_yields() {
        use crate::transport::Class;
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        ra.add_peer(&rb.addr()).unwrap();
        sink(rb);
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        let priority = |s: &Stream| match &s.inner {
            Inner::Iroh { send, .. } => send.priority().unwrap(),
            Inner::Tcp(_) => panic!("not on iroh"),
        };
        s.yield_when_heavy();
        s.write_all(b"ls").await.unwrap();
        assert_eq!(priority(&s), Class::Interactive.priority());
        s.write_all(&vec![0; 3 << 20]).await.unwrap();
        assert_eq!(priority(&s), Class::Bulk.priority());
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

    async fn local_endpoint(dir: &std::path::Path) -> (Identity, Remote) {
        let id = Identity::load_or_create(dir).unwrap();
        let cfg = RemoteConfig {
            loopback: true,
            alpns: vec![b"test/1".to_vec()],
            local: Some(0),
            ..Default::default()
        };
        let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
        (id, r)
    }

    /// The other endpoint's local address, as mDNS would give it.
    fn local_of(r: &Remote) -> Vec<SocketAddr> {
        vec![SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            r.local_port().unwrap(),
        ))]
    }

    /// Reads and drops everything of every stream: a sink for transfers.
    fn sink(r: Remote) {
        tokio::spawn(async move {
            while let Some(Ok(mut s)) = r.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1 << 16];
                    while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
                });
            }
        });
    }

    /// Writes to `s` until `done` says so or `limit` passes; whether `done`
    /// did.
    async fn write_until(s: &mut Stream, limit: Duration, done: impl Fn(&Stream) -> bool) -> bool {
        let chunk = vec![7u8; 64 << 10];
        let t = Instant::now();
        while t.elapsed() < limit {
            if done(s) {
                return true;
            }
            tokio::time::timeout(Duration::from_secs(1), s.write_all(&chunk))
                .await
                .ok();
        }
        done(s)
    }

    /// A connection to a device whose local address is known runs on the
    /// local path. When that path stops answering, a running transfer
    /// moves to the direct path, without failing, and back once it answers
    /// again.
    #[tokio::test]
    async fn local_path_first_and_moved_off_while_it_fails() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = local_endpoint(dirs[0].path()).await;
        let (b, rb) = local_endpoint(dirs[1].path()).await;
        sink(rb.clone());
        ra.add_peer(&rb.addr()).unwrap();
        ra.set_lan(&b.public_key(), local_of(&rb), Vec::new())
            .unwrap();
        assert!(ra.has_local(&b.public_key()));
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        let on_local = |s: &Stream| s.kind() == Kind::Local;
        assert!(
            write_until(&mut s, Duration::from_secs(5), on_local).await,
            "on {}",
            s.kind()
        );
        assert_eq!(s.reach(), crate::transport::Reach::Local);

        let blocked = ra.local.as_ref().unwrap().blocked.clone();
        blocked.store(true, std::sync::atomic::Ordering::Relaxed);
        let t = Instant::now();
        let direct = |s: &Stream| s.kind() == Kind::Direct;
        assert!(
            write_until(&mut s, Duration::from_secs(10), direct).await,
            "still on {}",
            s.kind()
        );
        log::info!("moved off the local path after {:?}", t.elapsed());
        blocked.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(
            write_until(&mut s, Duration::from_secs(10), on_local).await,
            "on {}",
            s.kind()
        );
        s.write_all(b"still the same stream").await.unwrap();
        s.finish().await;
    }

    /// A device whose address (from the server) says the port of its local
    /// path is reached on it, without mDNS.
    #[tokio::test]
    async fn local_path_from_the_listed_address() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = local_endpoint(dirs[0].path()).await;
        let (b, rb) = local_endpoint(dirs[1].path()).await;
        sink(rb.clone());
        let listed = rb.addr();
        assert_eq!(listed.local_port, rb.local_port());
        ra.add_peer(&listed).unwrap();
        assert!(ra.has_local(&b.public_key()));
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        let on_local = |s: &Stream| s.kind() == Kind::Local;
        assert!(
            write_until(&mut s, Duration::from_secs(5), on_local).await,
            "on {}",
            s.kind()
        );
        s.finish().await;
    }

    /// The path signal reports the path, and its change when the local path
    /// stops answering, without anyone asking again.
    #[tokio::test]
    async fn the_path_signal_reports_changes() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = local_endpoint(dirs[0].path()).await;
        let (b, rb) = local_endpoint(dirs[1].path()).await;
        sink(rb.clone());
        ra.add_peer(&rb.addr()).unwrap();
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        let on_local = |s: &Stream| s.kind() == Kind::Local;
        assert!(write_until(&mut s, Duration::from_secs(5), on_local).await);
        let mut path = s.path();
        assert_eq!(path.kind(), Kind::Local);
        assert_eq!(path.now().reach, crate::transport::Reach::Local);
        ra.local
            .as_ref()
            .unwrap()
            .blocked
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let writer = async {
            loop {
                if tokio::time::timeout(Duration::from_millis(200), s.write_all(&[0u8; 4096]))
                    .await
                    .is_err()
                {
                    tokio::task::yield_now().await;
                }
            }
        };
        let changed = tokio::select! {
            p = tokio::time::timeout(Duration::from_secs(10), path.changed()) => p,
            () = writer => panic!("the writer never ends"),
        };
        let p = changed
            .expect("a change within 10 s")
            .expect("still connected");
        assert_eq!(p.kind, Kind::Direct, "{p:?}");
    }

    /// A local address learnt while a connection runs becomes its path.
    #[tokio::test]
    async fn local_path_added_to_a_running_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = local_endpoint(dirs[0].path()).await;
        let (b, rb) = local_endpoint(dirs[1].path()).await;
        sink(rb.clone());
        // Its address without its local path's port: no local path yet.
        ra.add_peer(&PeerAddr {
            local_port: None,
            ..rb.addr()
        })
        .unwrap();
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        let direct = |s: &Stream| s.kind() == Kind::Direct;
        assert!(write_until(&mut s, Duration::from_secs(5), direct).await);
        ra.set_lan(&b.public_key(), local_of(&rb), Vec::new())
            .unwrap();
        let on_local = |s: &Stream| s.kind() == Kind::Local;
        assert!(
            write_until(&mut s, Duration::from_secs(5), on_local).await,
            "on {}",
            s.kind()
        );
        s.finish().await;
    }

    /// Two endpoints that know each other only by a punched path (each with
    /// a socket a punch would have won): the connection forms over it,
    /// scrambled, and carries data.
    #[tokio::test]
    async fn a_connection_over_a_punched_path() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let bind = |dir: std::path::PathBuf| async move {
            let id = Identity::load_or_create(&dir).unwrap();
            let cfg = RemoteConfig {
                loopback: true,
                alpns: vec![b"test/1".to_vec()],
                punched: true,
                ..Default::default()
            };
            let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
            (id, r)
        };
        let (a, ra) = bind(dirs[0].path().to_path_buf()).await;
        let (b, rb) = bind(dirs[1].path().to_path_buf()).await;
        assert!(ra.carries_punched());
        let sa = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sb = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (at_a, at_b) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
        ra.add_punched(&b.public_key(), sa, at_b).unwrap();
        rb.add_punched(&a.public_key(), sb, at_a).unwrap();
        sink(rb.clone());
        // No IP or relay address: the punched path is the only one.
        ra.add_peer(&PeerAddr {
            key: hex(&b.public_key()),
            relay: None,
            direct: Vec::new(),
            local_port: None,
        })
        .unwrap();
        // (iroh may add a loopback IP path afterwards, which is as good:
        // the punched socket must have carried the handshake both ways.)
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        assert!(ra.has_punched(&b.public_key()), "heard on the punched path");
        assert!(rb.has_punched(&a.public_key()));
        write_until(&mut s, Duration::from_millis(500), |_| false).await;
        s.write_all(b"done").await.unwrap();
        s.finish().await;
    }

    /// Two devices share one connection: an operation from the device that
    /// accepted a connection goes on it too, and the device that opened it
    /// serves it.
    #[tokio::test]
    async fn two_devices_share_one_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        // A serves B's first stream; B serves what A opens on B's connection.
        let ra2 = ra.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut tx = Some(tx);
            while let Some(Ok(mut s)) = ra2.accept().await {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(s.iroh_connection().unwrap().stable_id());
                }
                let mut byte = [0u8; 1];
                let _ = s.read_exact(&mut byte).await;
                s.finish().await;
            }
        });
        rb.on_stream(Arc::new(|mut s: Stream| {
            tokio::spawn(async move {
                let mut byte = [0u8; 1];
                if s.read_exact(&mut byte).await.is_ok() {
                    let _ = s.write_all(&[byte[0] + 1]).await;
                }
                s.finish().await;
            });
        }));
        rb.add_peer(&ra.addr()).unwrap();
        let mut first = rb.connect(&a.public_key()).await.unwrap();
        first.write_all(&[0]).await.unwrap();
        first.finish().await;
        let theirs = rx.await.unwrap();
        let (answer, conn) = ask(&ra, &b.public_key(), 41).await;
        assert_eq!(answer, 42);
        assert_eq!(conn, theirs, "on the connection B opened");
    }

    /// A punched path added to a running connection becomes one of its
    /// paths (a connection on the relay moves to it this way).
    #[tokio::test]
    async fn a_punched_path_joins_a_running_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let bind = |dir: std::path::PathBuf| async move {
            let id = Identity::load_or_create(&dir).unwrap();
            let cfg = RemoteConfig {
                loopback: true,
                alpns: vec![b"test/1".to_vec()],
                punched: true,
                ..Default::default()
            };
            let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
            (id, r)
        };
        let (a, ra) = bind(dirs[0].path().to_path_buf()).await;
        let (b, rb) = bind(dirs[1].path().to_path_buf()).await;
        sink(rb.clone());
        ra.add_peer(&rb.addr()).unwrap();
        let mut s = ra.connect(&b.public_key()).await.unwrap();
        s.write_all(b"first").await.unwrap();
        let conn = s.iroh_connection().unwrap();
        let sa = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sb = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (at_a, at_b) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
        rb.add_punched(&a.public_key(), sb, at_a).unwrap();
        ra.add_punched(&b.public_key(), sa, at_b).unwrap();
        let has_punched_path = || {
            conn.paths().iter().any(|p| {
                matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == punched::PUNCHED_ID)
            })
        };
        let t = Instant::now();
        while !has_punched_path() && t.elapsed() < Duration::from_secs(5) {
            s.write_all(&[0u8; 1024]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            has_punched_path(),
            "paths: {:?}",
            conn.paths()
                .iter()
                .map(|p| format!("{:?}", p.remote_addr()))
                .collect::<Vec<_>>()
        );
        s.finish().await;
    }

    /// `open` falls back to TCP, at the device's address on this network,
    /// when UDP is not to be used.
    #[tokio::test]
    async fn open_reaches_a_device_over_tcp() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = local_endpoint(dirs[0].path()).await;
        let b = Identity::load_or_create(dirs[1].path()).unwrap();
        let alpns = [b"test/1".to_vec()];
        let tb = Transports::new(
            b.server_config(&alpns).unwrap(),
            b.client_config(&alpns).unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let acceptor = tb.tls_acceptor();
        tokio::spawn(async move {
            let (tcp, from) = listener.accept().await.unwrap();
            let mut s = crate::transport::accept_tcp(&acceptor, tcp, from)
                .await
                .unwrap();
            let mut byte = [0u8; 1];
            s.read_exact(&mut byte).await.unwrap();
            s.write_all(&[byte[0] + 1]).await.unwrap();
            s.finish().await;
        });
        ra.set_lan(&b.public_key(), vec![at], Vec::new()).unwrap();
        let mut s = ra
            .open(&b.public_key(), Preference::Tcp)
            .await
            .map_err(|e| anyhow!("{e:?}"))
            .unwrap();
        assert_eq!(s.kind(), Kind::Tcp);
        assert_eq!(s.peer_id, b.id);
        s.write_all(&[41]).await.unwrap();
        let mut byte = [0u8; 1];
        s.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], 42);
    }

    /// Answers each stream with its first byte plus one: those of
    /// connections the other device opened, and those it opens on
    /// connections this one opened.
    fn echo(r: &Remote) {
        let answer = |mut s: Stream| {
            tokio::spawn(async move {
                let mut b = [0u8; 1];
                if s.read_exact(&mut b).await.is_ok() {
                    let _ = s.write_all(&[b[0] + 1]).await;
                }
                s.finish().await;
            });
        };
        r.on_stream(Arc::new(answer));
        let r = r.clone();
        tokio::spawn(async move {
            while let Some(Ok(first)) = r.accept().await {
                tokio::spawn(async move {
                    let conn = first.iroh_connection().unwrap();
                    let peer = first.peer_id.clone();
                    answer(first);
                    while let Ok(s) = next_stream(&conn, &peer).await {
                        answer(s);
                    }
                });
            }
        });
    }

    /// Two devices that connect to each other at the same moment end up
    /// with two connections; both then use the one the device with the
    /// lower key opened.
    #[tokio::test]
    async fn both_devices_use_the_lower_keys_connection() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        echo(&ra);
        echo(&rb);
        ra.add_peer(&rb.addr()).unwrap();
        rb.add_peer(&ra.addr()).unwrap();
        let (ak, bk) = (a.public_key(), b.public_key());
        let (sa, sb) = tokio::join!(ra.connect(&bk), rb.connect(&ak));
        for mut s in [sa.unwrap(), sb.unwrap()] {
            s.write_all(&[1]).await.unwrap();
            let mut x = [0u8; 1];
            s.read_exact(&mut x).await.unwrap();
            s.finish().await;
        }
        let (low, lk, high, hk) = if a.public_key() < b.public_key() {
            (&ra, a.public_key(), &rb, b.public_key())
        } else {
            (&rb, b.public_key(), &ra, a.public_key())
        };
        let id_of = |pool: &std::sync::Mutex<HashMap<[u8; 32], Kept>>, key: &[u8; 32]| {
            pool.locked().get(key).map(|k| k.conn.stable_id())
        };
        // The lower key's device uses the connection it opened...
        let (answer, conn) = ask(low, &hk, 1).await;
        assert_eq!(answer, 2);
        assert_eq!(Some(conn), id_of(&low.pool, &hk));
        // ...and the other device uses that one too, as one it accepted.
        let (answer, conn) = ask(high, &lk, 5).await;
        assert_eq!(answer, 6);
        assert_eq!(Some(conn), id_of(&high.accepted, &lk));
    }

    /// A connection this device opened closes once it has been unused for
    /// `POOL_IDLE`, but not while a stream on it is still open.
    #[tokio::test]
    async fn an_unused_connection_closes_but_not_under_a_stream() {
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
        let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
        echo(&rb);
        ra.add_peer(&rb.addr()).unwrap();
        let held = ra.connect(&b.public_key()).await.unwrap();
        let conn = held.iroh_connection().unwrap();
        let backdate = || {
            if let Some(k) = ra.pool.locked().get_mut(&b.public_key()) {
                k.used = Instant::now() - POOL_IDLE - Duration::from_secs(1);
            }
        };
        backdate();
        ra.close_unused();
        assert!(conn.close_reason().is_none(), "a stream is still open");
        drop(held);
        backdate();
        ra.close_unused();
        assert!(conn.close_reason().is_some(), "unused: closed");
    }

    #[test]
    fn peer_addr_round_trips() {
        let a = PeerAddr {
            key: "ab".repeat(32),
            relay: Some("https://relay.example.org./".into()),
            direct: vec!["192.0.2.1:5000".parse().unwrap()],
            local_port: None,
        };
        let k = a.key_bytes().unwrap();
        assert_eq!(hex(&k), a.key);
        assert!(parse_key("zz").is_err());
    }
}
