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
//! key; the resulting [`Stream`](crate::transport::Stream) has the same device ID as a LAN one.
//!
//! An endpoint with a local path ([`RemoteConfig::local`]) also reaches
//! devices on the local network through its own socket (see
//! [`crate::local`]), as one more path of the same connection. Paths are
//! chosen in a fixed order: local, then internet (direct), then the relay
//! ([`Order`]); a connection moves between them while it runs.

mod addr;
mod known;
mod paths;
mod punching;
mod streams;

pub use addr::{PeerAddr, hex, parse_key};
pub(crate) use paths::{has_selected, is_local, is_punched, is_relayed, selected_addr};
pub use punching::Signal;
pub use streams::{StreamFn, next_stream};

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{
    AfterHandshakeOutcome, Connection, EndpointHooks, QuicTransportConfig, VarInt,
};
use iroh::{RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey};

use crate::identity::Identity;
use crate::local::Local;
use crate::punch::path as punched;
use crate::punch::path::Punched;
use crate::transport::Transports;
use crate::{Locked, identity};
use known::Known;
use paths::Order;
use streams::{Attempt, Kept};

/// Paths open at once on one connection (each side allows the other this
/// many; iroh's own is 8).
const MAX_PATHS: u32 = 32;

/// How often a quiet punched path is pinged.
const PUNCHED_KEEP_ALIVE: Duration = Duration::from_millis(2500);

/// How long a punched path may stay silent before it is abandoned and its
/// traffic moves to another path.
const PUNCHED_IDLE: Duration = Duration::from_secs(6);

/// How long an iroh connection attempt may take, relay setup included.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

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

    pub async fn close(&self) {
        self.ep.close().await;
    }

    pub fn key(&self) -> [u8; 32] {
        *self.ep.id().as_bytes()
    }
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
mod tests;
