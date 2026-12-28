//! The path a connection uses: the order they are chosen in, which one is
//! selected, and following it as it changes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use iroh::TransportAddr;
use iroh::endpoint::Connection;

use super::Remote;
use super::streams::Kept;
use crate::punch::path as punched;
use crate::transport::{Kind, PathWatch};
use crate::{Locked, identity, local};

/// Chooses a connection's path in a fixed order: a local path while one
/// answers, then a direct path across the internet, the fastest of them,
/// then the relay. Round-trip times are compared only within a class, so
/// a momentary delay on the local network never moves traffic onto the
/// internet, and the relay, which every device shares, carries traffic only
/// when nothing else answers.
#[derive(Debug)]
pub(super) struct Order;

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

/// How often a connection this device opened, while on the relay, tries a
/// punched path again (within the back-off).
const RELAY_REMINDER: Duration = Duration::from_secs(5);

impl Remote {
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

    /// Logs the connection's path as it changes, from the path signal; and
    /// tries a new punched path when the connection falls back to the relay, and,
    /// on a connection this device opened (`ours`), again and again while it
    /// stays there. Ends with the connection.
    pub(super) fn watch_path(&self, conn: &Connection, key: [u8; 32], peer_id: String, ours: bool) {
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
            // The other device opened the connection, which fell back to the
            // relay: this one tries a punched path too, once, unless the
            // other has by the next reminder.
            let mut help = false;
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
                                me.fell_back(&key);
                                reminded = Instant::now();
                                if ours {
                                    me.punch_soon(&key);
                                } else {
                                    help = true;
                                }
                            }
                        }
                        Some(_) => {}
                    }
                    if p.kind == Kind::Punched {
                        me.punched_lost(&key, false);
                    }
                    last = Some(now);
                }
                if (ours || help)
                    && last.as_deref() == Some("relay")
                    && reminded.elapsed() >= RELAY_REMINDER
                {
                    reminded = Instant::now();
                    help = false;
                    me.punch_soon(&key);
                }
            }
        });
    }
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
