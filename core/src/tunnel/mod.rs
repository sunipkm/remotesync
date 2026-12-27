//! Tunnels: a TCP or UDP port of one of the account's devices, reached from
//! another over RemoteSync's connections (LAN, hole-punched, or the relay;
//! end-to-end encrypted either way).
//!
//! - `remotesync tunnel <device> <port>` joins stdin/stdout to a port there:
//!   what OpenSSH's `ProxyCommand` wants, so ssh, scp, sftp and rsync run
//!   over RemoteSync (`remotesync ssh-config` writes the `Host` entries).
//! - `remotesync forward <where it runs> to <where you want it>` shows a
//!   service on one side as a port on the other, either way, TCP or UDP.
//!
//! Off on every device until turned on there ([`TunnelSettings::allow`]),
//! and for its own devices only, and the collaborators let in to a user
//! device (`guests.rs`); except that a headless device
//! (`remotesync-cli`, a server or NAS) lets the account's authorized
//! devices in by default (its user devices, signed in through GitHub,
//! headless or not; not managed devices), to any port of its own (so
//! `rss DEVICE` logs in to it, and forwards reach its services), until
//! `allow` is set either way there.
//! Listening there stays as `listen` allows. A device reached only connects to its own
//! localhost, to the ports it allows (`connect`: 22 unless changed), and
//! listens for others only on the ports it allows (`listen`: none unless
//! changed). Enrollment roles (who sends and receives files) don't apply:
//! the switch here does.
//!
//! On the wire (`remotesync.tunnel/1`): the opener sends one [`Open`]
//! frame, the other side one [`Answer`]; then the stream is the tunnel's.
//! TCP: the bytes as they are. UDP: each datagram as a frame (u16 length,
//! big-endian, then the datagram). A listen sends each connection (or UDP
//! sender) back to its owner as a new stream ([`Open::Back`]), the listen's
//! own stream staying open as long as the forward runs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Locked;
use crate::node::Node;
use crate::service::{Flow, Who};
use remotesync_net::transport::Stream;
use remotesync_stream::proto::Caller;

mod access;
mod answer;
pub mod client;
mod flows;
mod forward;
mod ports;
#[doc(hidden)]
pub mod relay;
mod settings;
mod ssh;
#[cfg(test)]
mod tests;

use answer::Callers;
pub use forward::{End, Rule, parse_rules};
pub use ports::{Port, PortRule, parse_port_list, port_list_text};
pub use settings::TunnelSettings;
pub use ssh::{device_host, host_alias, ssh_host};

pub const SERVICE: &str = "remotesync.tunnel/1";
/// A UDP flow nobody has used for this long ends.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// Frames larger than this are refused.
const FRAME_MAX: usize = 64 * 1024;

/// What the opener asks for.
#[derive(Debug, Serialize, Deserialize)]
enum Open {
    /// Connect to `port` on your localhost.
    Connect { port: Port },
    /// Listen on `port` (on your localhost, or every interface with
    /// `lan`); send what comes back to me as [`Open::Back`] with `id`.
    Listen { port: Port, lan: bool, id: u64 },
    /// A connection (or UDP sender) on the listen `id` you asked me for.
    Back { id: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
enum Answer {
    Ok,
    Refused(String),
}

/// Runtime state, on the node.
#[derive(Default)]
pub struct State {
    /// Listens this device asked others for: id → (the device, the port
    /// here its connections go to).
    backs: std::sync::Mutex<HashMap<u64, (String, Port)>>,
    next: AtomicU64,
    /// This process keeps the ssh entries (the app or daemon).
    keeps_ssh: std::sync::atomic::AtomicBool,
    /// Who is behind each TCP connection to a port of this device that is
    /// open for a tunnel, by this process's end of it.
    callers: Callers,
    /// Bumped when who may tunnel here may have changed (capabilities,
    /// collaborators): open tunnels check again (see `until_refused`).
    rules: tokio::sync::watch::Sender<u64>,
}

pub(crate) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    v: &T,
) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin, T: for<'a> Deserialize<'a>>(
    r: &mut R,
) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}

impl Node {
    /// Told when the rules (capabilities, collaborators) may have changed.
    pub(crate) fn tunnel_rules(&self) -> tokio::sync::watch::Receiver<u64> {
        self.tunnel.rules.subscribe()
    }

    /// Who may tunnel here may have changed: open tunnels check again.
    pub(crate) fn tunnel_rules_changed(&self) {
        self.tunnel.rules.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Who is behind a connection from `from` to a port of this device; none:
    /// it is not a tunnel's. The service may see an IPv4 address as IPv6.
    pub fn tunnel_caller(&self, from: SocketAddr) -> Option<Caller> {
        let from = SocketAddr::new(from.ip().to_canonical(), from.port());
        self.tunnel.callers.locked().get(&from).cloned()
    }

    /// Starts answering tunnels (whether they're allowed is checked for
    /// each).
    pub fn start_tunnels(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.answer_tunnel(conn).await
                {
                    log::info!("tunnel: {e:#}");
                }
            }
        });
    }

    /// A stream to `device` for `open`, once it said yes.
    async fn open_tunnel(&self, device: &str, open: Open) -> Result<Stream> {
        let mut s = match self.open_service(device, SERVICE, Flow::Any).await {
            Ok(s) => s,
            Err(e) => {
                if let Some(r) = e.downcast_ref::<crate::service::Rejected>()
                    && r.no_service()
                {
                    bail!("The RemoteSync version on that device is too old. Update it there.");
                }
                return Err(e);
            }
        };
        write_frame(&mut s, &open).await?;
        match read_frame::<_, Answer>(&mut s).await? {
            Answer::Ok => Ok(s),
            Answer::Refused(why) => bail!("{why}"),
        }
    }

    /// A TCP tunnel to `port` on `device`'s localhost.
    pub async fn tunnel_to(&self, device: &str, port: u16) -> Result<Stream> {
        self.open_tunnel(
            device,
            Open::Connect {
                port: Port {
                    udp: false,
                    number: port,
                },
            },
        )
        .await
    }
}
