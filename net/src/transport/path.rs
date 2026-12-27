//! The path a connection runs over, as operations see it: its kind, its
//! address, and a signal of its changes.

use std::net::{IpAddr, SocketAddr};

/// The path a stream runs over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// TCP+TLS, where UDP doesn't get through (or by choice), or for a first
    /// contact.
    Tcp,
    /// iroh, on its local path (see `local.rs`).
    Local,
    /// iroh, on a punched path of our own (see `punch/path.rs`).
    Punched,
    /// iroh, on a direct (hole-punched) path of its own.
    Direct,
    /// iroh, through the relay.
    Relay,
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Kind::Tcp => "TCP",
            Kind::Local => "local",
            Kind::Punched => "punched",
            Kind::Direct => "direct",
            Kind::Relay => "relay",
        })
    }
}

/// Where the other device is, by the path: on a local network (a private
/// address, a VPN's included), across the internet (a public one), or
/// reachable only through the relay. What the app shows; keyboard and
/// mouse sharing is for local devices only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Local,
    Internet,
    Relay,
}

impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Reach::Local => "local",
            Reach::Internet => "internet",
            Reach::Relay => "relay",
        })
    }
}

/// An address on a local network: private (RFC 1918), shared (100.64/10,
/// carrier NAT and VPNs such as Tailscale), link-local or loopback; for
/// IPv6, unique local (fc00::/7), link-local or loopback.
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private()
                || v.is_link_local()
                || v.is_loopback()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => is_local_ip(IpAddr::V4(v4)),
            None => {
                let s = v.segments()[0];
                v.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
            }
        },
    }
}

pub(super) fn reach_of(addr: Option<SocketAddr>) -> Reach {
    match addr {
        Some(a) if is_local_ip(a.ip()) => Reach::Local,
        _ => Reach::Internet,
    }
}

/// A path as services see it: its kind, where the other device is, and the
/// address it runs to (none for the relay).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Path {
    pub kind: Kind,
    pub reach: Reach,
    pub addr: Option<SocketAddr>,
}

/// The path a stream runs on, now and as it changes: the transport pushes
/// each change of an iroh connection's path as iroh reports it (a TCP
/// stream's never changes). Services that care wait for changes instead of
/// asking again and again. Doesn't keep the connection alive; once it is
/// gone, the last path stays.
#[derive(Clone)]
pub struct PathWatch(tokio::sync::watch::Receiver<Path>);

impl PathWatch {
    /// The path now (or last, once the connection is gone).
    pub fn now(&self) -> Path {
        *self.0.borrow()
    }

    pub fn kind(&self) -> Kind {
        self.now().kind
    }

    /// Where the other device is (see [`Reach`]).
    pub fn reach(&self) -> Reach {
        self.now().reach
    }

    /// Waits for the path to change, and returns the new one; `None` once it
    /// can't change any more (a TCP stream, or the connection gone).
    pub async fn changed(&mut self) -> Option<Path> {
        self.0.changed().await.ok()?;
        Some(self.now())
    }

    /// A path that never changes.
    pub(super) fn fixed(path: Path) -> PathWatch {
        PathWatch(tokio::sync::watch::channel(path).1)
    }

    /// The path of an iroh connection, kept up to date from its path events
    /// while anyone watches and the connection lasts.
    pub(crate) fn of(conn: &iroh::endpoint::Connection) -> PathWatch {
        use n0_future::StreamExt;
        let (tx, rx) = tokio::sync::watch::channel(iroh_path(conn));
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return PathWatch(rx);
        };
        let weak = conn.weak_handle();
        let mut events = conn.path_events();
        rt.spawn(async move {
            loop {
                tokio::select! {
                    event = events.next() => if event.is_none() { break },
                    () = tx.closed() => break,
                }
                let Some(c) = weak.upgrade() else { break };
                // A moment with no path selected (iroh passes through one
                // while it changes paths) is not a change.
                if crate::remote::has_selected(&c) {
                    let now = iroh_path(&c);
                    tx.send_if_modified(|p| {
                        let changed = *p != now;
                        *p = now;
                        changed
                    });
                }
            }
        });
        PathWatch(rx)
    }
}

pub(crate) fn iroh_path(c: &iroh::endpoint::Connection) -> Path {
    let addr = crate::remote::selected_addr(c);
    let (kind, reach) = if crate::remote::is_relayed(c) {
        (Kind::Relay, Reach::Relay)
    } else if crate::remote::is_local(c) {
        (Kind::Local, Reach::Local)
    } else if crate::remote::is_punched(c) {
        (Kind::Punched, reach_of(addr))
    } else {
        (Kind::Direct, reach_of(addr))
    };
    Path { kind, reach, addr }
}
