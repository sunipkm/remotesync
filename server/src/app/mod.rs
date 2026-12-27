//! The coordination service: one WebSocket per signed-in device.
//!
//! Presence (who's online, at which addresses) lives in memory; accounts,
//! devices, sessions and contacts in the database. Every change is pushed
//! to the devices it concerns: the account's own devices, and the devices
//! of accounts that accepted it as a contact.

mod admin;
mod authority;
mod collaborators;
mod keys;
mod members;
mod messages;
mod orgs;
mod presence;
mod sign_in;
mod socket;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use remotesync_coord::PeerAddr;
use remotesync_coord::proto::{Account, PROTOCOL, ServerInfo, ServerMsg};
use remotesync_net::Locked;
use remotesync_net::remote::hex;
use tokio::sync::mpsc;

use crate::auth::Provider;
use crate::config::Config;
use crate::db::Db;

pub use admin::backup_message;
pub use keys::{IssuedKey, issue_key, list_keys, revoke_key};
pub use sign_in::{LoginError, PendingLogin};

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).map_err(|e| anyhow!("no randomness from the OS: {e}"))?;
    Ok(hex(&b))
}

struct Conn {
    key: String,
    account: u64,
    ip: IpAddr,
    since_ms: i64,
    tx: mpsc::UnboundedSender<ServerMsg>,
    addr: Option<PeerAddr>,
    /// Its app knows pending devices (protocol 1.2): it's shown them, to
    /// approve. Older ones would take them for the account's own.
    sees_pending: bool,
    /// One of its person's own devices (signed in through GitHub, no
    /// capabilities): an admin's gets the managed devices' list.
    user_device: bool,
    /// The device said it's asleep (see `DeviceInfo::asleep`).
    asleep: bool,
    /// Its user isn't using it (see `DeviceInfo::away`).
    away: bool,
}

/// Fixed-window counter per client address.
#[derive(Default)]
struct RateLimiter(Mutex<HashMap<IpAddr, (Instant, u32)>>);

impl RateLimiter {
    fn allow(&self, ip: IpAddr, per_minute: u32) -> bool {
        let mut m = self.0.locked();
        let now = Instant::now();
        if m.len() > 10_000 {
            m.retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(60));
        }
        let e = m.entry(ip).or_insert((now, 0));
        if now.duration_since(e.0) >= Duration::from_secs(60) {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1 <= per_minute
    }
}

pub struct App {
    pub cfg: Config,
    pub db: Db,
    pub provider: Arc<dyn Provider>,
    pub info: ServerInfo,
    /// The address responder's sockets, until `lib::start` serves them.
    pub(crate) punch: Mutex<Vec<std::net::UdpSocket>>,
    /// Live connections by connection ID. A device may hold several (the
    /// app, and a CLI command run meanwhile); the newest one with an
    /// address is where others reach it, as on the relay.
    conns: Mutex<HashMap<u64, Conn>>,
    /// The collaborator list each account was last sent (its JSON): a
    /// change to another account's devices that it does not see is not
    /// sent to it again.
    sent_contacts: Mutex<HashMap<u64, String>>,
    logins: Mutex<HashMap<String, PendingLogin>>,
    next_conn: AtomicU64,
    limiter: RateLimiter,
    /// Set once the relay runs, so removed devices can be cut off at once.
    pub relay: OnceLock<iroh_relay::server::http_server::RelayService>,
    /// Session hashes the relay admitted each device key with (shown on the
    /// admin screen).
    pub(crate) admitted: Mutex<HashMap<String, HashSet<String>>>,
    started_ms: i64,
    /// The pages for people (`/`, `/install`, `/download/...`).
    pub site: crate::site::Site,
    /// Totals for the admin (see `stats.rs`).
    pub stats: crate::stats::Stats,
    /// A newer server release, from the daily check (see `update.rs`).
    pub update_available: Mutex<Option<String>>,
}

impl App {
    pub fn new(cfg: Config, db: Db, provider: Arc<dyn Provider>) -> Arc<App> {
        // The address responder (see `remotesync_net::punch`): bound now,
        // so the ports devices are told are the ones it has.
        let punch: Vec<std::net::UdpSocket> = cfg
            .relay
            .as_ref()
            .map(|r| r.punch_addrs())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| match crate::config::bind_udp(a) {
                Ok(s) => Some(s),
                Err(e) => {
                    log::warn!("address responder on UDP {a}: {e}");
                    None
                }
            })
            .collect();
        let info = ServerInfo {
            punch_ports: punch
                .iter()
                .filter_map(|s| s.local_addr().ok().map(|a| a.port()))
                .collect(),
            protocol: PROTOCOL.current,
            protocol_min_major: PROTOCOL.min_major,
            relay_url: cfg.relay.as_ref().map(|r| r.url.clone()),
            relay_quic_port: cfg
                .relay
                .as_ref()
                .and_then(|r| r.quic_listen)
                .map(|a| a.port()),
            // Filled in when sent (see `server_info`): it changes.
            github_org: None,
            caps_key: Some(remotesync_net::remote::hex(&db.caps_key())),
            caps_handover: db.caps_handover(),
            caps_handovers: db.caps_handovers(),
            version: crate::VERSION.into(),
            commit: crate::COMMIT.into(),
        };
        let stats = crate::stats::Stats::new(
            db.stats_hours().unwrap_or_else(|e| {
                log::warn!("reading statistics: {e:#}");
                vec![]
            }),
            db.stats_earlier().unwrap_or_else(|e| {
                log::warn!("reading statistics: {e:#}");
                Default::default()
            }),
        );
        let site = crate::site::Site::new((!cfg.releases.is_empty()).then(|| cfg.releases.clone()));
        Arc::new(App {
            cfg,
            db,
            provider,
            info,
            conns: Mutex::new(HashMap::new()),
            sent_contacts: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            limiter: RateLimiter::default(),
            relay: OnceLock::new(),
            admitted: Mutex::new(HashMap::new()),
            started_ms: crate::db::now_ms(),
            site,
            stats,
            update_available: Mutex::new(None),
            punch: Mutex::new(punch),
        })
    }

    /// The client's address: the peer's, or Cloudflare's report of it when
    /// the connection comes from cloudflared on this host.
    /// The client's address. IPv4 clients of a dual-stack listener show as
    /// `::ffff:a.b.c.d`; they're taken as the IPv4 address they are.
    pub fn client_ip(peer: SocketAddr) -> IpAddr {
        peer.ip().to_canonical()
    }

    pub fn allow_connect(&self, ip: IpAddr) -> bool {
        self.limiter.allow(ip, self.cfg.limits.connects_per_minute)
    }

    /// Devices with a live connection now.
    pub fn devices_online(&self) -> u32 {
        let c = self.conns.locked();
        c.values().map(|c| &c.key).collect::<HashSet<_>>().len() as u32
    }

    /// The server's description for devices, with its organizations now.
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            github_org: crate::auth::org_names(&self.provider.orgs()),
            ..self.info.clone()
        }
    }

    pub fn online_count(&self) -> usize {
        self.conns.locked().len()
    }

    pub fn account_of_device(&self, key: &str) -> Option<Account> {
        let (a, _) = self.db.device(key).ok()??;
        self.db.account(a).ok()?
    }
}

/// Device names: printable, trimmed, at most 64 characters.
fn clean_name(name: &str) -> String {
    let n: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if n.is_empty() { "device".into() } else { n }
}
