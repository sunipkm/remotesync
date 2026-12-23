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
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::mpsc;

use crate::Locked;
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use remotesync_net::transport::Stream;
use remotesync_stream::proto::Caller;

pub const SERVICE: &str = "remotesync.tunnel/1";
/// A UDP flow nobody has used for this long ends.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// Frames larger than this are refused.
const FRAME_MAX: usize = 64 * 1024;

/// A port: TCP (`22`) or UDP (`udp/53`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Port {
    pub udp: bool,
    pub number: u16,
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.udp {
            write!(f, "udp/{}", self.number)
        } else {
            write!(f, "{}", self.number)
        }
    }
}

impl FromStr for Port {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Port> {
        let (udp, n) = match s.split_once('/') {
            Some(("udp", n)) => (true, n),
            Some(("tcp", n)) => (false, n),
            Some((p, _)) => bail!("{p:?} is not tcp or udp"),
            None => (false, s),
        };
        let number: u16 = n.parse().map_err(|_| anyhow!("{s:?} is not a port"))?;
        if number == 0 {
            bail!("port 0 is not a valid port");
        }
        Ok(Port { udp, number })
    }
}

impl Serialize for Port {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Port {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Port, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Which ports a list allows (in the settings): one (`22`, `udp/53`), a
/// range (`8000-8100`, `udp/5000-5010`), or any, TCP or UDP (`any`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortRule {
    Any,
    Range { udp: bool, from: u16, to: u16 },
}

impl PortRule {
    pub fn allows(&self, p: Port) -> bool {
        match *self {
            PortRule::Any => true,
            PortRule::Range { udp, from, to } => udp == p.udp && (from..=to).contains(&p.number),
        }
    }
}

impl From<Port> for PortRule {
    fn from(p: Port) -> PortRule {
        PortRule::Range {
            udp: p.udp,
            from: p.number,
            to: p.number,
        }
    }
}

impl fmt::Display for PortRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PortRule::Any => f.write_str("any"),
            PortRule::Range { udp, from, to } => {
                if udp {
                    f.write_str("udp/")?;
                }
                if from == to {
                    write!(f, "{from}")
                } else {
                    write!(f, "{from}-{to}")
                }
            }
        }
    }
}

impl FromStr for PortRule {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<PortRule> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("any") {
            return Ok(PortRule::Any);
        }
        let (proto, range) = match s.split_once('/') {
            Some((p, r)) => (Some(p), r),
            None => (None, s),
        };
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let at = |n: &str| -> Result<Port> {
            match proto {
                Some(p) => format!("{p}/{}", n.trim()).parse(),
                None => n.trim().parse(),
            }
        };
        let (from, to) = (at(a)?, at(b)?);
        if from.number > to.number {
            bail!("{s:?}: the range is backwards");
        }
        Ok(PortRule::Range {
            udp: from.udp,
            from: from.number,
            to: to.number,
        })
    }
}

impl Serialize for PortRule {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for PortRule {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<PortRule, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A list as typed: `none`, `any`, or ports and ranges, commas between
/// (`22, 5432, 8000-8100, udp/53`).
pub fn parse_port_list(s: &str) -> Result<Vec<PortRule>> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut rules: Vec<PortRule> = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let r: PortRule = part.parse()?;
        if !rules.contains(&r) {
            rules.push(r);
        }
    }
    if rules.contains(&PortRule::Any) {
        rules = vec![PortRule::Any];
    }
    Ok(rules)
}

/// A list as text: `none`, `any`, or `22, 8000-8100`.
pub fn port_list_text(l: &[PortRule]) -> String {
    if l.is_empty() {
        "none".into()
    } else {
        l.iter()
            .map(PortRule::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The settings, in `config.toml` (`[tunnel]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelSettings {
    /// The account's other devices may open tunnels to this one.
    #[serde(default)]
    pub allow: bool,
    /// `allow` was set (`tunnel allow on|off`, or the switch): no default
    /// for a headless device then.
    #[serde(default)]
    pub chosen: bool,
    /// Listening ports: on this device's localhost, something listens
    /// there for them to connect to (ssh on 22 unless changed).
    #[serde(default = "default_connect")]
    pub connect: Vec<PortRule>,
    /// Incoming ports: this device may open them for them, each attached
    /// to a port of theirs (their services shown here).
    #[serde(default)]
    pub listen: Vec<PortRule>,
    /// Collaborators let in, whatever `allow` says (see `guests.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guests: Vec<crate::guests::Guest>,
}

fn default_connect() -> Vec<PortRule> {
    vec![PortRule::Range {
        udp: false,
        from: 22,
        to: 22,
    }]
}

impl Default for TunnelSettings {
    fn default() -> Self {
        TunnelSettings {
            allow: false,
            chosen: false,
            connect: default_connect(),
            listen: Vec::new(),
            guests: Vec::new(),
        }
    }
}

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

type Callers = Arc<std::sync::Mutex<HashMap<SocketAddr, Caller>>>;

/// A connection in [`State::callers`], until it ends.
struct Known(Callers, SocketAddr);

impl Drop for Known {
    fn drop(&mut self) {
        self.0.locked().remove(&self.1);
    }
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

async fn write_datagram<W: AsyncWrite + Unpin>(w: &mut W, d: &[u8]) -> Result<()> {
    let len = u16::try_from(d.len()).context("datagram too large")?;
    w.write_u16(len).await?;
    w.write_all(d).await?;
    w.flush().await?;
    Ok(())
}

/// The next datagram; None at the end of the stream.
async fn read_datagram<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>> {
    let len = match r.read_u16().await {
        Ok(n) => n as usize,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

fn localhost(port: u16) -> [SocketAddr; 2] {
    [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
    ]
}

/// A TCP connection to `port` on this device's localhost (IPv4, then
/// IPv6).
async fn connect_local(port: u16) -> Result<TcpStream> {
    let mut last = None;
    for a in localhost(port) {
        match TcpStream::connect(a).await {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(|| anyhow!("no address"), Into::into))
}

/// A UDP socket that sends to `port` on this device's localhost.
async fn udp_local(port: u16) -> Result<UdpSocket> {
    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    s.connect((Ipv4Addr::LOCALHOST, port)).await?;
    Ok(s)
}

/// One UDP flow: datagrams from `stream` to `socket` (connected) and back,
/// until either ends or it's idle for [`UDP_IDLE`].
async fn udp_flow(stream: Stream, socket: UdpSocket) {
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut buf = vec![0u8; 65535];
    loop {
        tokio::select! {
            d = read_datagram(&mut rd) => match d {
                Ok(Some(d)) => {
                    let _ = socket.send(&d).await;
                }
                _ => break,
            },
            n = socket.recv(&mut buf) => match n {
                Ok(n) => {
                    if write_datagram(&mut wr, &buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            },
            _ = tokio::time::sleep(UDP_IDLE) => break,
        }
    }
    let _ = wr.shutdown().await;
}

/// A UDP port shared by many senders: each sender gets a stream of its own
/// (from `open`), its replies go back to it.
async fn udp_serve<F, Fut>(socket: Arc<UdpSocket>, open: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Stream>> + Send + 'static,
{
    let open = Arc::new(open);
    let mut flows: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut buf = vec![0u8; 65535];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        let d = buf[..n].to_vec();
        if let Some(tx) = flows.get(&from) {
            match tx.try_send(d) {
                Ok(()) => continue,
                Err(mpsc::error::TrySendError::Full(_)) => continue, // dropped, as UDP may
                Err(mpsc::error::TrySendError::Closed(d)) => {
                    flows.remove(&from);
                    flows.insert(from, start_flow(&socket, &open, from, d));
                }
            }
        } else {
            // Senders come and go for as long as the forward runs.
            flows.retain(|_, tx| !tx.is_closed());
            flows.insert(from, start_flow(&socket, &open, from, d));
        }
    }
}

fn start_flow<F, Fut>(
    socket: &Arc<UdpSocket>,
    open: &Arc<F>,
    from: SocketAddr,
    first: Vec<u8>,
) -> mpsc::Sender<Vec<u8>>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Stream>> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
    let _ = tx.try_send(first);
    let socket = socket.clone();
    let open = open.clone();
    tokio::spawn(async move {
        let stream = match open().await {
            Ok(s) => s,
            Err(e) => {
                log::info!("tunnel: UDP from {from}: {e:#}");
                return;
            }
        };
        let (mut rd, mut wr) = tokio::io::split(stream);
        loop {
            tokio::select! {
                d = rx.recv() => match d {
                    Some(d) => {
                        if write_datagram(&mut wr, &d).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                d = read_datagram(&mut rd) => match d {
                    Ok(Some(d)) => {
                        let _ = socket.send_to(&d, from).await;
                    }
                    _ => break,
                },
                _ = tokio::time::sleep(UDP_IDLE) => break,
            }
        }
        let _ = wr.shutdown().await;
    });
    tx
}

/// Whether the local service on `tcp` greets as an ssh server does
/// (`SSH-`), within a moment; one that waits for the client says nothing.
async fn speaks_ssh(tcp: &TcpStream) -> bool {
    let mut buf = [0u8; 4];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, tcp.peek(&mut buf)).await {
            Ok(Ok(n)) if n >= 4 => return &buf == b"SSH-",
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    false
}

/// Copies both ways between a tunnel and a TCP connection until both ends
/// are done (one side finishing carries over as a half-close).
async fn tcp_join(stream: Stream, mut tcp: TcpStream) {
    let mut stream = stream;
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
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

    /// [`connect_local`] for `device`, which [`Node::tunnel_caller`] states
    /// until the result's second part is dropped. It does so before the
    /// service accepts the connection: one that asks immediately would
    /// otherwise take it for one of this device.
    async fn connect_for(&self, device: &str, name: &str, port: u16) -> Result<(TcpStream, Known)> {
        let caller = Caller {
            device: device.into(),
            device_name: name.into(),
            person: self.config.locked().person_behind(device),
        };
        let mut last = None;
        for to in localhost(port) {
            let socket = if to.is_ipv4() {
                TcpSocket::new_v4()
            } else {
                TcpSocket::new_v6()
            }?;
            // This system may have no IPv6.
            let from = socket
                .bind(SocketAddr::new(to.ip(), 0))
                .and_then(|()| socket.local_addr());
            let from = match from {
                Ok(a) => a,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            let callers = self.tunnel.callers.clone();
            callers.locked().insert(from, caller.clone());
            let known = Known(callers, from);
            match socket.connect(to).await {
                Ok(s) => return Ok((s, known)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(|| anyhow!("no address"), Into::into))
    }

    /// Returns once the rules no longer allow `device`'s tunnel to `port`
    /// (`listen`: listening on it): it's then closed.
    async fn until_refused(&self, device: &str, port: Port, listen: bool, ssh: bool) {
        let mut rules = self.tunnel.rules.subscribe();
        loop {
            if rules.changed().await.is_err() {
                return std::future::pending().await;
            }
            if let Some(why) = self.refusal(device, port, listen, ssh) {
                log::info!("tunnel: closing port {port} for {device}: {why}");
                return;
            }
        }
    }

    /// This process is the app or daemon: it keeps the ssh entries (see
    /// [`Node::devices_changed`]).
    pub fn keep_ssh_entries(&self) {
        self.tunnel.keeps_ssh.store(true, Ordering::Relaxed);
    }

    /// The account's devices changed (one joined, with a key or by
    /// signing in; one left or its key was revoked; one was renamed; or
    /// the list came at start-up): the ssh entries follow, written if
    /// there are none yet. Only by the app or daemon (not one-off commands
    /// or tests), and never over a `remotesync.conf` it didn't write.
    pub(crate) fn devices_changed(&self) {
        if !self.tunnel.keeps_ssh.load(Ordering::Relaxed) || !ssh_entries_ours() {
            return;
        }
        if let Err(e) = self.write_ssh_entries(false) {
            log::info!("ssh entries: {e:#}");
        }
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

    /// Whether this device is headless and its tunnel setting was never
    /// chosen: then the account's authorized devices may come in.
    fn cli_default(&self) -> bool {
        self.cli.load(std::sync::atomic::Ordering::Relaxed) && !self.config.locked().tunnel.chosen
    }

    /// Whether `peer` is one of the account's authorized devices: a user
    /// device (signed in through GitHub, without capabilities), headless
    /// or not, as the account server lists it.
    pub(crate) fn is_authorized_device(&self, peer: &str) -> bool {
        if self.config.locked().relation(peer) != Some(crate::config::Relation::Device) {
            return false;
        }
        self.account
            .locked()
            .devices
            .iter()
            .find(|d| remotesync_coord::ids::device_id(d).is_ok_and(|id| id == peer))
            .is_some_and(|d| d.user && d.caps.is_none())
    }

    /// Why a tunnel from `peer` to `port` (`listen`: listening on it)
    /// isn't allowed here, if it isn't.
    fn tunnel_refusal(&self, peer: &str, port: Port, listen: bool) -> Option<String> {
        // Port 22 means the ssh server, wherever it listens (sshport.rs).
        let ssh = !listen
            && !port.udp
            && (port.number == 22 || crate::sshport::ports().contains(&port.number));
        self.refusal(peer, port, listen, ssh)
    }

    /// [`Node::tunnel_refusal`], with whether it reaches the ssh server
    /// decided (see `answer_tunnel`: a port sshd's settings don't name).
    fn refusal(&self, peer: &str, port: Port, listen: bool, ssh: bool) -> Option<String> {
        let name = self.name();
        let (grant, ssh_ok, theirs, chosen) = {
            let cfg = self.config.locked();
            (
                cfg.grant(peer),
                cfg.ssh_allowed(peer),
                cfg.caps_of(peer),
                cfg.tunnel.chosen,
            )
        };
        // A managed device that may only SSH to some devices.
        if ssh && theirs.is_some_and(|c| !c.ssh_out.includes(self.id())) {
            return Some(format!("SSH from that device to {name} is not permitted"));
        }
        // A managed device's capabilities decide: SSH apart (its
        // sponsor, and the collaborators SSH In names), ports by Accept.
        // Its own settings, once chosen, can only narrow them.
        if grant != crate::config::Grant::Usual {
            let ok = if ssh {
                ssh_ok == Some(true)
            } else {
                match &grant {
                    crate::config::Grant::Gets(g) => remotesync_coord::caps::covers(
                        if listen { &g.listen } else { &g.tunnel },
                        port.number,
                    ),
                    _ => false,
                }
            };
            if !ok {
                return Some(if ssh {
                    format!("SSH into {name} is not permitted")
                } else if grant == crate::config::Grant::Refused {
                    "Not allowed".to_string()
                } else if listen {
                    format!("Listening on port {port} is not permitted there")
                } else {
                    format!("Port {port} is not permitted there")
                });
            }
            if !chosen {
                return None;
            }
        } else {
            // A user device: its own devices as below, and the
            // collaborators it lets in.
            let cfg = self.config.locked();
            match cfg.relation(peer) {
                Some(crate::config::Relation::Device) => {}
                Some(crate::config::Relation::Contact) => {
                    return cfg.guest_refusal(peer, port, listen, ssh);
                }
                None => {
                    return Some("Not associated with this account or a collaborator".into());
                }
            }
        }
        let allowed = self.config.locked().tunnel.allow
            || (self.cli_default() && self.is_authorized_device(peer));
        if !allowed {
            return Some(if self.cli_default() {
                format!(
                    "{} permits only your authorized devices by default. To permit others, run `remotesync tunnel allow on` on that device.",
                    self.name()
                )
            } else {
                format!(
                    "{} does not permit tunnels. Turn them on there (`remotesync tunnel allow on`, \
                     or Settings → Network).",
                    self.name()
                )
            });
        }
        // In by a headless device's default: any port of its own to
        // reach (forwards to its services); listening still as allowed.
        if !listen && !self.config.locked().tunnel.allow && self.cli_default() {
            return None;
        }
        let cfg = self.config.locked();
        let t = &cfg.tunnel;
        let list = if listen { &t.listen } else { &t.connect };
        if !list.iter().any(|r| r.allows(port)) {
            return Some(if listen {
                format!("Listening on port {port} is not permitted there")
            } else {
                format!("Port {port} is not permitted there")
            });
        }
        None
    }

    /// The other side of [`Node::open_tunnel`].
    async fn answer_tunnel(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let who = if conn.peer_name.is_empty() {
            crate::identity::short_id(&device).to_string()
        } else {
            conn.peer_name.clone()
        };
        let mut s = conn.stream;
        let open: Open = read_frame(&mut s).await?;
        match open {
            Open::Connect { port } => {
                if let Some(why) = self.tunnel_refusal(&device, port, false) {
                    log::info!("tunnel: refused {who} port {port}: {why}");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
                if port.udp {
                    let socket = udp_local(port.number).await?;
                    write_frame(&mut s, &Answer::Ok).await?;
                    log::info!("tunnel: {who} to port {port} here");
                    tokio::select! {
                        _ = udp_flow(s, socket) => {}
                        _ = self.until_refused(&device, port, false, false) => {}
                    }
                } else if port.number == 22 {
                    // This device's ssh, wherever it listens (see
                    // `sshport.rs`).
                    let ports = crate::sshport::ports();
                    let tcp = match crate::sshport::connect(&ports, connect_local).await {
                        Ok((t, at)) => {
                            if at != 22 {
                                log::info!("tunnel: ssh is on port {at} here");
                            }
                            t
                        }
                        Err(_) => {
                            let why = crate::sshport::none_here(&self.name());
                            write_frame(&mut s, &Answer::Refused(why)).await?;
                            s.finish().await;
                            return Ok(());
                        }
                    };
                    write_frame(&mut s, &Answer::Ok).await?;
                    log::info!("tunnel: {who} to ssh here");
                    tokio::select! {
                        _ = tcp_join(s, tcp) => {}
                        _ = self.until_refused(&device, port, false, true) => {}
                    }
                } else {
                    let (tcp, _known) = match self.connect_for(&device, &who, port.number).await {
                        Ok(t) => t,
                        Err(_) => {
                            let why = format!("Nothing is listening on port {port} there");
                            write_frame(&mut s, &Answer::Refused(why)).await?;
                            s.finish().await;
                            return Ok(());
                        }
                    };
                    // An ssh server on a port its settings don't name is
                    // still SSH, where that's given apart (a device with
                    // capabilities, a collaborator): sshd speaks first.
                    let apart = {
                        let cfg = self.config.locked();
                        cfg.my_caps().is_some()
                            || cfg.relation(&device) == Some(crate::config::Relation::Contact)
                    };
                    let ssh = apart && speaks_ssh(&tcp).await;
                    if ssh && let Some(why) = self.refusal(&device, port, false, true) {
                        log::info!("tunnel: refused {who} port {port} (ssh): {why}");
                        write_frame(&mut s, &Answer::Refused(why)).await?;
                        s.finish().await;
                        return Ok(());
                    }
                    write_frame(&mut s, &Answer::Ok).await?;
                    log::info!("tunnel: {who} to port {port} here");
                    tokio::select! {
                        _ = tcp_join(s, tcp) => {}
                        _ = self.until_refused(&device, port, false, ssh) => {}
                    }
                    log::info!("tunnel: {who} to port {port} here: closed");
                }
            }
            Open::Listen { port, lan, id } => {
                let device_for_rules = device.clone();
                if let Some(why) = self.tunnel_refusal(&device, port, true) {
                    log::info!("tunnel: refused {who} listening on {port}: {why}");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
                let ip: IpAddr = if lan {
                    Ipv4Addr::UNSPECIFIED.into()
                } else {
                    Ipv4Addr::LOCALHOST.into()
                };
                let node = self.clone();
                let back = move || {
                    let node = node.clone();
                    let device = device.clone();
                    async move { node.open_tunnel(&device, Open::Back { id }).await }
                };
                let serving: tokio::task::JoinHandle<()> = if port.udp {
                    let socket = match UdpSocket::bind((ip, port.number)).await {
                        Ok(u) => Arc::new(u),
                        Err(e) => {
                            let why = format!("Port {port} is in use there ({e})");
                            write_frame(&mut s, &Answer::Refused(why)).await?;
                            s.finish().await;
                            return Ok(());
                        }
                    };
                    tokio::spawn(udp_serve(socket, back))
                } else {
                    let listener = match TcpListener::bind((ip, port.number)).await {
                        Ok(l) => l,
                        Err(e) => {
                            let why = format!("Port {port} is in use there ({e})");
                            write_frame(&mut s, &Answer::Refused(why)).await?;
                            s.finish().await;
                            return Ok(());
                        }
                    };
                    tokio::spawn(async move {
                        while let Ok((tcp, _)) = listener.accept().await {
                            let back = back.clone();
                            tokio::spawn(async move {
                                match back().await {
                                    Ok(stream) => tcp_join(stream, tcp).await,
                                    Err(e) => log::info!("tunnel: back: {e:#}"),
                                }
                            });
                        }
                    })
                };
                write_frame(&mut s, &Answer::Ok).await?;
                log::info!(
                    "tunnel: {who}'s service on port {port} here{}",
                    if lan { " (open to the network)" } else { "" }
                );
                // Until the forward ends (the stream closes), or the rules
                // no longer allow it.
                let mut sink = [0u8; 64];
                tokio::select! {
                    _ = async { while matches!(s.read(&mut sink).await, Ok(n) if n > 0) {} } => {}
                    _ = self.until_refused(&device_for_rules, port, true, false) => {}
                }
                serving.abort();
                log::info!("tunnel: {who}'s service on port {port} here: stopped");
            }
            Open::Back { id } => {
                let found = self.tunnel.backs.locked().get(&id).cloned();
                let Some((owner, port)) = found.filter(|(d, _)| *d == device) else {
                    write_frame(&mut s, &Answer::Refused("Invalid endpoint".into())).await?;
                    s.finish().await;
                    return Ok(());
                };
                let _ = owner;
                if port.udp {
                    let socket = udp_local(port.number).await?;
                    write_frame(&mut s, &Answer::Ok).await?;
                    udp_flow(s, socket).await;
                } else {
                    let (tcp, _known) = match self.connect_for(&device, &who, port.number).await {
                        Ok(t) => t,
                        Err(_) => {
                            let why = format!("Nothing is listening on port {port} here");
                            log::info!("tunnel: {who}: {why}");
                            write_frame(&mut s, &Answer::Refused(why)).await?;
                            s.finish().await;
                            return Ok(());
                        }
                    };
                    write_frame(&mut s, &Answer::Ok).await?;
                    tcp_join(s, tcp).await;
                }
            }
        }
        Ok(())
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

    /// Runs `rule` until the task is dropped: says when it's ready
    /// through `report`, errors through the result.
    pub async fn run_forward(
        self: Arc<Self>,
        rule: Rule,
        report: mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let ip: IpAddr = if rule.lan {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        match (&rule.from.device, &rule.to.device) {
            // A service there, shown here.
            (Some(device), None) => {
                let there = Port {
                    udp: rule.udp,
                    number: rule.from.port,
                };
                // Asked once up front, so a refusal shows now, not at the
                // first connection.
                drop(
                    self.open_tunnel(device, Open::Connect { port: there })
                        .await?,
                );
                let open = {
                    let node = self.clone();
                    let device = device.clone();
                    move || {
                        let node = node.clone();
                        let device = device.clone();
                        async move {
                            node.open_tunnel(&device, Open::Connect { port: there })
                                .await
                        }
                    }
                };
                if rule.udp {
                    let socket = UdpSocket::bind((ip, rule.to.port))
                        .await
                        .with_context(|| format!("port udp/{} here", rule.to.port))?;
                    let _ = report.send(format!("{rule}: ready"));
                    udp_serve(Arc::new(socket), open).await;
                    Ok(())
                } else {
                    let listener = TcpListener::bind((ip, rule.to.port))
                        .await
                        .with_context(|| format!("port {} here", rule.to.port))?;
                    let _ = report.send(format!("{rule}: ready"));
                    loop {
                        let (tcp, from) = listener.accept().await?;
                        let open = open.clone();
                        let report = report.clone();
                        let rule = rule.clone();
                        tokio::spawn(async move {
                            match open().await {
                                Ok(stream) => tcp_join(stream, tcp).await,
                                Err(e) => {
                                    let _ = report.send(format!("{rule}: {from}: {e:#}"));
                                }
                            }
                        });
                    }
                }
            }
            // A service here, shown there.
            (None, Some(device)) => {
                let here = Port {
                    udp: rule.udp,
                    number: rule.from.port,
                };
                let id = self.tunnel.next.fetch_add(1, Ordering::Relaxed) + 1;
                self.tunnel
                    .backs
                    .locked()
                    .insert(id, (device.clone(), here));
                let _forget = Forget(self.clone(), id);
                let mut control = self
                    .open_tunnel(
                        device,
                        Open::Listen {
                            port: Port {
                                udp: rule.udp,
                                number: rule.to.port,
                            },
                            lan: rule.lan,
                            id,
                        },
                    )
                    .await?;
                let _ = report.send(format!("{rule}: ready"));
                // Until the other side stops (or this is dropped).
                let mut sink = [0u8; 64];
                while matches!(control.read(&mut sink).await, Ok(n) if n > 0) {}
                bail!("{device} stopped it")
            }
            _ => bail!("one end must be here"),
        }
    }
}

impl Node {
    /// `rule` with its device (as written) turned into an ID.
    pub fn resolve_rule(&self, mut rule: Rule) -> Result<Rule> {
        for end in [&mut rule.from, &mut rule.to] {
            if let Some(d) = &end.device {
                end.device = Some(self.find_device(d).ok_or_else(|| {
                    anyhow!("no device matches {d:?} (see `remotesync devices`)")
                })?);
            }
        }
        Ok(rule)
    }

    /// `remotesync tunnel allow`/`deny`: `on`/`off`, listening ports
    /// (`5432`, `udp/53`, `8000-8100`, `any`), and `incoming` (or
    /// `listen`) before incoming ports. The settings after, as text.
    pub fn tunnel_settings(&self, what: &[String], allow: bool) -> Result<String> {
        {
            let mut cfg = self.config.locked();
            let t = &mut cfg.tunnel;
            let mut listen = false;
            for w in what {
                match w.as_str() {
                    "on" => (t.allow, t.chosen) = (true, true),
                    "off" => (t.allow, t.chosen) = (false, true),
                    "listen" | "incoming" => listen = true,
                    p => {
                        let rules = parse_port_list(p)?;
                        let list = if listen {
                            &mut t.listen
                        } else {
                            &mut t.connect
                        };
                        for rule in rules {
                            list.retain(|x| *x != rule);
                            if allow && !list.contains(&PortRule::Any) {
                                if rule == PortRule::Any {
                                    list.clear();
                                }
                                list.push(rule);
                            }
                        }
                    }
                }
            }
        }
        if !what.is_empty() {
            self.save_config()?;
            self.notify();
        }
        Ok(self.tunnel_status())
    }

    /// The tunnel settings, as text.
    pub fn tunnel_status(&self) -> String {
        let t = self.config.locked().tunnel.clone();
        let from = if t.allow {
            "on"
        } else if self.cli_default() {
            "from your authorized devices (the default on a headless device)"
        } else {
            "off"
        };
        format!(
            "Tunnels from your devices: {}\nListening ports (your devices connect to these on this device): {}\nIncoming ports (your devices attach their ports to these on this device): {}",
            from,
            if !t.allow && self.cli_default() {
                "any".to_string()
            } else {
                port_list_text(&t.connect)
            },
            port_list_text(&t.listen)
        )
    }

    /// Sets a whole list (`listen`: the incoming ports; else the listening
    /// ones) from text: `none`, `any`, or `22, 5432, 8000-8100`.
    pub fn set_tunnel_ports(&self, listen: bool, text: &str) -> Result<()> {
        let rules = parse_port_list(text)?;
        {
            let mut cfg = self.config.locked();
            let t = &mut cfg.tunnel;
            if listen {
                t.listen = rules;
            } else {
                t.connect = rules;
            }
        }
        self.save_config()?;
        self.notify();
        Ok(())
    }

    /// Writes `~/.ssh/remotesync.conf` (a `Host <name>.rs.internal` entry per own
    /// device, through `remotesync tunnel`) and includes it from
    /// `~/.ssh/config`; or, `print`ing, returns the entries.
    pub fn ssh_config(&self, print: bool) -> Result<String> {
        let (text, hosts, file, config) = self.write_ssh_entries(print)?;
        if print {
            return Ok(text);
        }
        Ok(if hosts.is_empty() {
            "No devices. Run the command again after your other devices have signed in.".into()
        } else {
            format!(
                "Wrote {} and included it from {}.\nYour devices: {}\nTo connect, run: ssh {}",
                file.display(),
                config.display(),
                hosts.join(", "),
                hosts[0]
            )
        })
    }

    /// The ssh entries' host names after writing them (see
    /// [`Node::ssh_config`]).
    pub fn ssh_hosts(&self) -> Result<Vec<String>> {
        Ok(self.write_ssh_entries(false)?.1)
    }

    /// The entries' text and host names; written unless `print`, with the
    /// file's path and ssh's config's.
    #[allow(clippy::type_complexity)]
    fn write_ssh_entries(
        &self,
        print: bool,
    ) -> Result<(String, Vec<String>, std::path::PathBuf, std::path::PathBuf)> {
        let exe = crate::fsutil::current_exe().context("finding this program")?;
        #[cfg(unix)]
        let exe = exe.canonicalize().unwrap_or(exe);
        // The account's devices, and collaborators' that let this one SSH
        // in (written `name.sponsor`: theirs may share a name).
        let devices: Vec<(String, String)> = {
            let cfg = self.config.locked();
            cfg.peers
                .iter()
                .filter_map(|p| match cfg.relation(&p.id) {
                    Some(crate::config::Relation::Device) => {
                        Some((p.id.clone(), host_alias(&p.name)))
                    }
                    Some(crate::config::Relation::Contact) => {
                        let lets_in = cfg.collaborator_access(&p.id).is_some_and(|a| a.ssh);
                        let sponsor = cfg.person_of(&p.id).map(|x| x.name.clone())?;
                        lets_in
                            .then(|| (p.id.clone(), device_host(&format!("{}@{sponsor}", p.name))))
                    }
                    None => None,
                })
                .collect()
        };
        let mut used = std::collections::HashSet::new();
        let mut renamed: Vec<(String, String)> = Vec::new();
        let mut text = String::from(
            "# Written by `remotesync ssh-config`: your devices, reached through RemoteSync.\n\
             # RemoteSync rewrites it when your devices change: changes made here are lost.\n",
        );
        let mut hosts = Vec::new();
        for (id, alias) in devices {
            let mut alias = alias;
            if alias.is_empty() || !used.insert(alias.clone()) {
                alias = format!("{alias}-{}", crate::identity::short_id(&id).to_lowercase());
                used.insert(alias.clone());
            }
            renamed.push((format!("{alias}.rs"), ssh_host(&alias)));
            let alias = ssh_host(&alias);
            text.push_str(&format!(
                "\nHost {alias}\n    HostKeyAlias {alias}\n    ProxyCommand \"{}\" tunnel {id} %p\n",
                exe.display()
            ));
            hosts.push(alias);
        }
        if print {
            return Ok((text, hosts, Default::default(), Default::default()));
        }
        let ssh = dirs::home_dir().context("no home directory")?.join(".ssh");
        std::fs::create_dir_all(&ssh)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700));
        }
        let file = ssh.join("remotesync.conf");
        // Unchanged: left alone (it's checked every minute).
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&file, &text)?;
            // Hosts once named `<name>.rs`: the keys ssh trusted for them
            // go on to the new names, so nobody's asked again.
            for (old, new) in &renamed {
                carry_known_host(old, new);
            }
        }
        // Included first: an Include after a Host line only applies inside it.
        let config = ssh.join("config");
        let current = std::fs::read_to_string(&config).unwrap_or_default();
        let line = "Include remotesync.conf";
        if !current.lines().any(|l| l.trim() == line) {
            std::fs::write(&config, format!("{line}\n\n{current}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600));
            }
        }
        Ok((text, hosts, file, config))
    }
}

/// Whether `~/.ssh/remotesync.conf` may be written: there's none, or it's
/// one RemoteSync wrote.
fn ssh_entries_ours() -> bool {
    let Some(file) = dirs::home_dir().map(|h| h.join(".ssh").join("remotesync.conf")) else {
        return false;
    };
    match std::fs::read_to_string(&file) {
        Ok(t) => t.starts_with("# Written by `remotesync ssh-config`"),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// A device's name as an ssh host name: lowercase letters, digits and
/// dashes.
/// Copies `old`'s entries in ~/.ssh/known_hosts to `new`, unless `new`
/// has some already (best effort: ssh-keygen finds them, hashed or not).
fn carry_known_host(old: &str, new: &str) {
    let found = |host: &str| -> Vec<String> {
        std::process::Command::new("ssh-keygen")
            .args(["-F", host])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    if !found(new).is_empty() {
        return;
    }
    let lines: Vec<String> = found(old)
        .iter()
        .filter_map(|l| {
            // HOST KEYTYPE KEY [comment]
            let mut f = l.split_whitespace();
            let (_, kind, key) = (f.next()?, f.next()?, f.next()?);
            Some(format!("{new} {kind} {key}\n"))
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    let Some(file) = dirs::home_dir().map(|h| h.join(".ssh").join("known_hosts")) else {
        return;
    };
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.extend(lines);
    if std::fs::write(&file, text).is_ok() {
        log::info!("ssh: {old}'s known host key now also for {new}");
    }
}

/// The ssh host name for a device's alias: under `.internal`, which ICANN
/// keeps for private use, so it can't be a real host.
pub fn ssh_host(alias: &str) -> String {
    format!("{alias}.rs.internal")
}

pub fn host_alias(name: &str) -> String {
    remotesync_coord::names::alias(name)
}

/// The host label for a device as written: `name`, or a collaborator's
/// `name@sponsor` as `name.sponsor`.
pub fn device_host(device: &str) -> String {
    match remotesync_coord::names::split(device) {
        Some((n, s)) => format!("{}.{}", host_alias(n), host_alias(s)),
        None => host_alias(device),
    }
}

/// Forgets a listen's back-route when its forward ends.
struct Forget(Arc<Node>, u64);

impl Drop for Forget {
    fn drop(&mut self) {
        self.0.tunnel.backs.locked().remove(&self.1);
    }
}

/// One side of a forward: a port on a device (its ID), or here (None).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct End {
    pub device: Option<String>,
    pub port: u16,
}

/// `<from> to <to>`: the service at `from`, shown at `to`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub from: End,
    pub to: End,
    pub udp: bool,
    /// The listening side listens on every interface, not only localhost.
    pub lan: bool,
    /// How the devices were written, for messages.
    #[serde(default)]
    pub text: String,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// One side as written: `here:5432`, `5432`, `dragonfly:5432`,
/// `dragonfly:udp/53`. (device as written or None, port.)
fn parse_end(s: &str) -> Result<(Option<String>, Port)> {
    match s.rsplit_once(':') {
        Some((device, port)) => {
            let port: Port = port.parse()?;
            if device.is_empty() {
                bail!("{s:?}: a device before the colon");
            }
            let device = (device != "here").then(|| device.to_string());
            Ok((device, port))
        }
        None => Ok((None, s.parse()?)),
    }
}

/// Parses `A to B [C to D …]`. Devices stay as written (`resolve` turns
/// them into IDs).
pub fn parse_rules(
    args: &[String],
    lan: bool,
    resolve: impl Fn(&str) -> Result<String>,
) -> Result<Vec<Rule>> {
    if args.is_empty() || !args.len().is_multiple_of(3) {
        bail!(
            "no rule given: for example, `dragonfly:5432 to here:5432` or `here:3000 to dragonfly:3000`"
        );
    }
    let mut rules = Vec::new();
    for w in args.chunks(3) {
        if w[1] != "to" {
            bail!("expected `to` between {:?} and {:?}", w[0], w[2]);
        }
        let (fd, fp) = parse_end(&w[0])?;
        let (td, tp) = parse_end(&w[2])?;
        match (&fd, &td) {
            (None, None) => bail!("{} to {}: one end must be another device", w[0], w[2]),
            (Some(_), Some(_)) => {
                bail!("{} to {}: one end must be here", w[0], w[2])
            }
            _ => {}
        }
        let udp = fp.udp || tp.udp;
        rules.push(Rule {
            from: End {
                device: fd.as_deref().map(&resolve).transpose()?,
                port: fp.number,
            },
            to: End {
                device: td.as_deref().map(&resolve).transpose()?,
                port: tp.number,
            },
            udp,
            lan,
            text: format!("{} to {}", w[0], w[2]),
        });
    }
    Ok(rules)
}

/// Lets `remotesync tunnel` and `forward` use the running app or daemon
/// (its live connections) over the local control socket. After the request
/// line and the answer line, both ways carry frames: u32 length (big-endian)
/// and data; length 0 ends that way.
#[doc(hidden)]
pub mod relay {
    use super::*;
    use std::io::{Read, Write};

    pub fn write_chunk(w: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
        w.write_all(&(data.len() as u32).to_be_bytes())?;
        w.write_all(data)?;
        w.flush()
    }

    /// A datagram's chunk: its length has the top bit set.
    const DATAGRAM: u32 = 1 << 31;

    /// A datagram (see `transport::Datagrams`), as a chunk of its own.
    pub fn write_datagram(w: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
        w.write_all(&(data.len() as u32 | DATAGRAM).to_be_bytes())?;
        w.write_all(data)?;
        w.flush()
    }

    /// A route's chunk: its length has the second bit set, and its one byte
    /// says whether the stream goes through the relay.
    const ROUTE: u32 = 1 << 30;

    /// The stream's path, as a chunk of its own: whether it goes through the
    /// relay (sent to programs of service links, see [`pipe_with`]).
    pub fn write_route(w: &mut impl Write, relayed: bool) -> std::io::Result<()> {
        w.write_all(&(1 | ROUTE).to_be_bytes())?;
        w.write_all(&[u8::from(relayed)])?;
        w.flush()
    }

    /// What a chunk carries.
    pub enum Frame {
        /// The stream's bytes; empty at the end.
        Bytes(Vec<u8>),
        Datagram(Vec<u8>),
        /// The stream's path changed: through the relay, or not.
        Route(bool),
    }

    /// The next chunk, of the stream's bytes or a datagram.
    pub fn read_frame(r: &mut impl Read) -> std::io::Result<Frame> {
        let mut len = [0u8; 4];
        if let Err(e) = r.read_exact(&mut len) {
            return if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Ok(Frame::Bytes(Vec::new()))
            } else {
                Err(e)
            };
        }
        let len = u32::from_be_bytes(len);
        let datagram = len & DATAGRAM != 0;
        let route = len & ROUTE != 0;
        let len = (len & !DATAGRAM & !ROUTE) as usize;
        if len > 1 << 20 {
            return Err(std::io::Error::other("chunk too large"));
        }
        let mut buf = vec![0; len];
        r.read_exact(&mut buf)?;
        Ok(if route {
            Frame::Route(buf.first() == Some(&1))
        } else if datagram {
            Frame::Datagram(buf)
        } else {
            Frame::Bytes(buf)
        })
    }

    /// The next chunk of the stream's bytes (datagrams skipped); empty at
    /// the end.
    pub fn read_chunk(r: &mut impl Read) -> std::io::Result<Vec<u8>> {
        loop {
            if let Frame::Bytes(b) = read_frame(r)? {
                return Ok(b);
            }
        }
    }

    /// A local connection read and written from two threads at once: the
    /// control socket, or (tests) a socket pair. Concrete impls only: a
    /// generic bound over `&C: Read + Write` sends the macOS compiler into
    /// Core Foundation's impls until it gives up.
    pub trait Conn: Send + Sync {
        fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize>;
        fn write_some(&self, buf: &[u8]) -> std::io::Result<usize>;
        fn flush_out(&self) -> std::io::Result<()>;
    }

    impl Conn for interprocess::local_socket::Stream {
        fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut r: &interprocess::local_socket::Stream = self;
            r.read(buf)
        }
        fn write_some(&self, buf: &[u8]) -> std::io::Result<usize> {
            let mut w: &interprocess::local_socket::Stream = self;
            w.write(buf)
        }
        fn flush_out(&self) -> std::io::Result<()> {
            let mut w: &interprocess::local_socket::Stream = self;
            w.flush()
        }
    }

    #[cfg(unix)]
    impl Conn for std::os::unix::net::UnixStream {
        fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut r: &std::os::unix::net::UnixStream = self;
            r.read(buf)
        }
        fn write_some(&self, buf: &[u8]) -> std::io::Result<usize> {
            let mut w: &std::os::unix::net::UnixStream = self;
            w.write(buf)
        }
        fn flush_out(&self) -> std::io::Result<()> {
            let mut w: &std::os::unix::net::UnixStream = self;
            w.flush()
        }
    }

    /// A [`Conn`] as `Read` and `Write`.
    struct Io<'a>(&'a dyn Conn);

    impl Read for Io<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read_some(buf)
        }
    }

    impl Write for Io<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write_some(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush_out()
        }
    }

    /// The running instance's side of `remotesync tunnel`: opens the tunnel,
    /// answers, then relays chunks until either side ends.
    pub fn serve_tunnel(node: Arc<Node>, conn: Arc<dyn Conn>, device: String, port: u16) {
        let rt = node.rt.clone();
        let answer = |ok: bool, msg: String| {
            let line = serde_json::to_string(&crate::ipc::IpcResponse { ok, message: msg })
                .unwrap_or_default();
            let mut c = Io(&*conn);
            c.write_all(format!("{line}\n").as_bytes())
        };
        let Some(device) = node.find_device(&device) else {
            let _ = answer(false, format!("no device matches {device:?}"));
            return;
        };
        let stream = match rt.block_on(node.tunnel_to(&device, port)) {
            Ok(s) => s,
            Err(e) => {
                let _ = answer(false, format!("{e:#}"));
                return;
            }
        };
        if answer(true, "ok".into()).is_err() {
            return;
        }
        pipe(&rt, conn, stream);
    }

    /// Relays chunks between `conn` and `stream` until either side ends.
    pub fn pipe(rt: &tokio::runtime::Handle, conn: Arc<dyn Conn>, stream: Stream) {
        let _ = pipe_with(rt, conn, stream, None, false);
    }

    /// [`pipe`], with the stream's datagrams too (as datagram chunks), and,
    /// with `routes`, its path: whether it goes through the relay, at the
    /// start and whenever that changes (as route chunks).
    pub fn pipe_with(
        rt: &tokio::runtime::Handle,
        conn: Arc<dyn Conn>,
        stream: Stream,
        datagrams: Option<remotesync_net::transport::Datagrams>,
        routes: bool,
    ) -> String {
        use remotesync_net::transport::Kind;
        let mut path = routes.then(|| stream.path());
        let mut datagrams = datagrams.map(Arc::new);
        let up_datagrams = datagrams.clone();
        let (mut rd, mut wr) = tokio::io::split(stream);
        let up = {
            let conn = conn.clone();
            let rt = rt.clone();
            std::thread::spawn(move || {
                let mut c = Io(&*conn);
                let why = loop {
                    match read_frame(&mut c) {
                        Ok(Frame::Bytes(d)) if !d.is_empty() => {
                            if let Err(e) = rt.block_on(wr.write_all(&d)) {
                                break format!("sending to the device failed ({e})");
                            }
                        }
                        Ok(Frame::Datagram(d)) => {
                            if let Some(dg) = &up_datagrams {
                                let _ = dg.send(&d);
                            }
                        }
                        // Programs send none (the path is the device's to say).
                        Ok(Frame::Route(_)) => {}
                        Ok(Frame::Bytes(_)) => break "the program ended it".to_string(),
                        Err(e) => break format!("the program disconnected ({e})"),
                    }
                };
                let _ = rt.block_on(wr.shutdown());
                why
            })
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut c = Io(&*conn);
        enum Got {
            Read(std::io::Result<usize>),
            Datagram(Option<bytes::Bytes>),
            /// The path changed (None: it no longer can).
            Route(bool),
        }
        let relayed = |p: &Option<remotesync_net::transport::PathWatch>| {
            p.as_ref().is_some_and(|w| w.kind() == Kind::Relay)
        };
        if path.is_some() && write_route(&mut c, relayed(&path)).is_err() {
            path = None;
        }
        let down = loop {
            let got = rt.block_on(async {
                tokio::select! {
                    r = rd.read(&mut buf) => Got::Read(r),
                    d = async {
                        match &datagrams {
                            Some(dg) => dg.recv().await,
                            None => std::future::pending().await,
                        }
                    } => Got::Datagram(d),
                    p = async {
                        match path.as_mut() {
                            Some(w) => w.changed().await.is_some(),
                            None => std::future::pending().await,
                        }
                    } => Got::Route(p),
                }
            });
            match got {
                Got::Read(Ok(n)) if n > 0 => {
                    if write_chunk(&mut c, buf.get(..n).unwrap_or_default()).is_err() {
                        break "the program disconnected".to_string();
                    }
                }
                Got::Datagram(Some(d)) => {
                    if write_datagram(&mut c, &d).is_err() {
                        break "the program disconnected".to_string();
                    }
                }
                // The connection's datagrams ended: the stream goes on,
                // without them (else their end is met again at once).
                Got::Datagram(None) => datagrams = None,
                Got::Route(true) => {
                    if write_route(&mut c, relayed(&path)).is_err() {
                        break "the program disconnected".to_string();
                    }
                }
                // The path can't change any more.
                Got::Route(false) => path = None,
                Got::Read(Ok(_)) => break "the device ended it".to_string(),
                Got::Read(Err(e)) => break format!("the device's stream failed ({e})"),
            }
        };
        let _ = write_chunk(&mut c, &[]);
        let up = up
            .join()
            .unwrap_or_else(|_| "the relay's thread failed".to_string());
        format!("from the device: {down}; to the device: {up}")
    }

    /// The running instance's side of `remotesync forward`: runs the rules,
    /// sending what they say as lines, until the command goes away.
    pub fn serve_forward(node: Arc<Node>, conn: Arc<dyn Conn>, rules: Vec<Rule>) {
        let rt = node.rt.clone();
        let rules = match rules
            .into_iter()
            .map(|r| node.resolve_rule(r))
            .collect::<Result<Vec<_>>>()
        {
            Ok(r) => r,
            Err(e) => {
                let line = serde_json::to_string(&crate::ipc::IpcResponse {
                    ok: false,
                    message: format!("{e:#}"),
                })
                .unwrap_or_default();
                let mut c = Io(&*conn);
                let _ = c.write_all(format!("{line}\n").as_bytes());
                return;
            }
        };
        {
            let line = serde_json::to_string(&crate::ipc::IpcResponse {
                ok: true,
                message: "ok".into(),
            })
            .unwrap_or_default();
            let mut c = Io(&*conn);
            if c.write_all(format!("{line}\n").as_bytes()).is_err() {
                return;
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let tasks: Vec<_> = rules
            .into_iter()
            .map(|rule| {
                let node = node.clone();
                let tx = tx.clone();
                rt.spawn(async move {
                    let text = rule.to_string();
                    if let Err(e) = node.run_forward(rule, tx.clone()).await {
                        let _ = tx.send(format!("{text}: {e:#}"));
                    }
                })
            })
            .collect();
        drop(tx);
        let writer = {
            let conn = conn.clone();
            let rt = rt.clone();
            std::thread::spawn(move || {
                let mut c = Io(&*conn);
                while let Some(line) = rt.block_on(rx.recv()) {
                    if write_chunk(&mut c, line.as_bytes()).is_err() {
                        break;
                    }
                }
            })
        };
        // Until the command ends (its connection closes).
        let mut c = Io(&*conn);
        while matches!(read_chunk(&mut c), Ok(d) if !d.is_empty()) {}
        for t in tasks {
            t.abort();
        }
        let _ = writer.join();
    }
}

/// The command's side of the relay (see [`relay`]).
pub mod client {
    use super::relay::{read_chunk, write_chunk};
    use super::*;
    use std::io::{Read, Write};
    use std::path::Path;

    /// Sends `req` and reads the one-line answer (byte by byte: what
    /// follows is the relay's).
    pub(crate) fn ask<C: Read + Write>(conn: &mut C, req: &crate::ipc::IpcRequest) -> Result<()> {
        ask_message(conn, req).map(|_| ())
    }

    /// [`ask`], with the answer's message.
    pub(crate) fn ask_message<C: Read + Write>(
        conn: &mut C,
        req: &crate::ipc::IpcRequest,
    ) -> Result<String> {
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        conn.write_all(line.as_bytes())?;
        conn.flush()?;
        let mut reply = Vec::new();
        let mut b = [0u8; 1];
        loop {
            if conn.read(&mut b)? == 0 {
                bail!("RemoteSync closed the connection");
            }
            if b[0] == b'\n' {
                break;
            }
            reply.push(b[0]);
        }
        let r: crate::ipc::IpcResponse = serde_json::from_slice(&reply)?;
        if !r.ok {
            bail!("{}", r.message);
        }
        Ok(r.message)
    }

    /// `remotesync tunnel` through the running app or daemon: stdin and
    /// stdout joined to `port` on `device`. False if none is running.
    pub fn tunnel(home: &Path, device: &str, port: u16) -> Result<bool> {
        let Some(mut conn) = crate::ipc::connect(home) else {
            return Ok(false);
        };
        ask(
            &mut conn,
            &crate::ipc::IpcRequest::Tunnel {
                device: device.into(),
                port,
            },
        )?;
        let conn = Arc::new(conn);
        {
            let conn = conn.clone();
            std::thread::spawn(move || {
                let mut c = &*conn;
                let mut stdin = std::io::stdin().lock();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            if write_chunk(&mut c, &buf[..n]).is_err() {
                                return;
                            }
                        }
                        _ => break,
                    }
                }
                let _ = write_chunk(&mut c, &[]);
            });
        }
        let mut c = &*conn;
        let mut stdout = std::io::stdout().lock();
        loop {
            let d = read_chunk(&mut c)?;
            if d.is_empty() {
                break;
            }
            stdout.write_all(&d)?;
            stdout.flush()?;
        }
        Ok(true)
    }

    /// `remotesync forward` through the running app or daemon: runs until
    /// the command is stopped, printing what the forwards say. False if
    /// none is running.
    pub fn forward(home: &Path, rules: Vec<Rule>) -> Result<bool> {
        let Some(mut conn) = crate::ipc::connect(home) else {
            return Ok(false);
        };
        ask(&mut conn, &crate::ipc::IpcRequest::Forward { rules })?;
        loop {
            let d = read_chunk(&mut conn)?;
            if d.is_empty() {
                bail!("RemoteSync stopped");
            }
            println!("{}", String::from_utf8_lossy(&d));
        }
    }

    /// `remotesync tunnel` with no app or daemon running: this process
    /// reaches the device itself.
    pub async fn tunnel_here(node: &Arc<Node>, device: &str, port: u16) -> Result<()> {
        let stream = node.tunnel_to(device, port).await?;
        let (mut rd, mut wr) = tokio::io::split(stream);
        let up = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut wr).await;
            let _ = wr.shutdown().await;
        });
        let mut stdout = tokio::io::stdout();
        let _ = tokio::io::copy(&mut rd, &mut stdout).await;
        let _ = stdout.flush().await;
        up.abort();
        Ok(())
    }

    /// `remotesync forward` with no app or daemon running: this process
    /// serves (forwards to other devices need it reachable) until Ctrl+C.
    pub async fn forward_here(node: &Arc<Node>, rules: Vec<Rule>) -> Result<()> {
        if let Err(e) = node.start_server().await {
            log::warn!("not reachable for forwards to other devices: {e:#}");
        }
        node.start_tunnels();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let tasks: Vec<_> = rules
            .into_iter()
            .map(|rule| {
                let node = node.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let text = rule.to_string();
                    if let Err(e) = node.run_forward(rule, tx.clone()).await {
                        let _ = tx.send(format!("{text}: {e:#}"));
                    }
                })
            })
            .collect();
        drop(tx);
        loop {
            tokio::select! {
                line = rx.recv() => match line {
                    Some(l) => println!("{l}"),
                    None => break,
                },
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        for t in tasks {
            t.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// A relay's chunks keep their kinds: the stream's bytes, a datagram and
    /// a route each read back as themselves, in order.
    #[test]
    fn route_chunks_read_back() {
        use super::relay::{Frame, read_frame, write_chunk, write_datagram, write_route};
        let mut out = Vec::new();
        write_chunk(&mut out, b"bytes").unwrap();
        write_route(&mut out, true).unwrap();
        write_datagram(&mut out, b"media").unwrap();
        write_route(&mut out, false).unwrap();
        let mut r = out.as_slice();
        assert!(matches!(read_frame(&mut r).unwrap(), Frame::Bytes(b) if b == b"bytes"));
        assert!(matches!(read_frame(&mut r).unwrap(), Frame::Route(true)));
        assert!(matches!(read_frame(&mut r).unwrap(), Frame::Datagram(d) if d == b"media"));
        assert!(matches!(read_frame(&mut r).unwrap(), Frame::Route(false)));
    }

    use super::*;

    /// An ssh server is told by its greeting; a service that waits for
    /// the client isn't taken for one.
    #[tokio::test]
    async fn ssh_servers_are_told_by_their_greeting() {
        async fn server(greeting: &'static [u8]) -> u16 {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut c, _)) = l.accept().await {
                    let _ = c.write_all(greeting).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            port
        }
        let sshd = server(b"SSH-2.0-OpenSSH_9.6\r\n").await;
        let http = server(b"").await;
        let c = TcpStream::connect(("127.0.0.1", sshd)).await.unwrap();
        assert!(speaks_ssh(&c).await);
        let c = TcpStream::connect(("127.0.0.1", http)).await.unwrap();
        assert!(!speaks_ssh(&c).await);
    }

    #[test]
    fn ports_read_and_write() {
        assert_eq!(
            "22".parse::<Port>().unwrap(),
            Port {
                udp: false,
                number: 22
            }
        );
        assert_eq!(
            "udp/53".parse::<Port>().unwrap(),
            Port {
                udp: true,
                number: 53
            }
        );
        assert_eq!("tcp/80".parse::<Port>().unwrap().to_string(), "80");
        assert!("udp/0".parse::<Port>().is_err());
        assert!("sctp/1".parse::<Port>().is_err());
        assert!("x".parse::<Port>().is_err());
        let t: TunnelSettings =
            toml::from_str("allow = true\nlisten = [\"3000\", \"udp/53\"]").unwrap();
        assert!(t.allow);
        assert_eq!(t.connect, default_connect(), "22 unless changed");
        assert_eq!(t.listen.len(), 2);
        assert!(t.listen[1].allows("udp/53".parse().unwrap()));
        assert!(!TunnelSettings::default().allow, "off unless turned on");
    }

    #[test]
    fn port_lists() {
        let l = parse_port_list(" 22, 5432 ,8000-8100, udp/53, udp/5000-5010, 22").unwrap();
        assert_eq!(
            port_list_text(&l),
            "22, 5432, 8000-8100, udp/53, udp/5000-5010"
        );
        let p = |s: &str| s.parse::<Port>().unwrap();
        assert!(l.iter().any(|r| r.allows(p("8050"))));
        assert!(
            !l.iter().any(|r| r.allows(p("udp/8050"))),
            "TCP ranges are TCP"
        );
        assert!(l.iter().any(|r| r.allows(p("udp/5005"))));
        assert!(!l.iter().any(|r| r.allows(p("9000"))));
        assert_eq!(parse_port_list("none").unwrap(), vec![]);
        assert_eq!(parse_port_list("").unwrap(), vec![]);
        assert_eq!(parse_port_list("22, any").unwrap(), vec![PortRule::Any]);
        assert!(PortRule::Any.allows(p("udp/9")));
        assert!(parse_port_list("9-8").is_err());
        assert!(parse_port_list("x").is_err());
        // Written as text in config.toml, read back the same.
        let t: TunnelSettings =
            toml::from_str("connect = [\"any\"]\nlisten = [\"3000-3010\"]").unwrap();
        assert_eq!(t.connect, vec![PortRule::Any]);
        assert!(toml::to_string(&t).unwrap().contains("\"3000-3010\""));
    }

    #[test]
    fn host_aliases() {
        assert_eq!(host_alias("Sunip's MacBook Pro"), "sunip-s-macbook-pro");
        assert_eq!(host_alias("dragonfly"), "dragonfly");
        assert_eq!(host_alias("  --  "), "");
    }

    #[test]
    fn forward_rules_read_like_sentences() {
        let ids = |d: &str| Ok(format!("id-{d}"));
        let r = parse_rules(
            &["dragonfly:5432".into(), "to".into(), "here:6000".into()],
            false,
            ids,
        )
        .unwrap();
        assert_eq!(
            r[0].from,
            End {
                device: Some("id-dragonfly".into()),
                port: 5432
            }
        );
        assert_eq!(
            r[0].to,
            End {
                device: None,
                port: 6000
            }
        );
        assert!(!r[0].udp);
        // A bare port is here; UDP from either side.
        let r = parse_rules(
            &["dragonfly:udp/53".into(), "to".into(), "5353".into()],
            true,
            ids,
        )
        .unwrap();
        assert!(r[0].udp && r[0].lan);
        assert_eq!(r[0].to.device, None);
        // The other way, and several at once.
        let args: Vec<String> = "here:3000 to dragonfly:3000 pi:80 to 8080"
            .split(' ')
            .map(String::from)
            .collect();
        let r = parse_rules(&args, false, ids).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].to.device.as_deref(), Some("id-dragonfly"));
        // Mistakes.
        for bad in ["5432 to 6000", "a:1 to b:2", "a:1 into 2", "a:1 to"] {
            let args: Vec<String> = bad.split(' ').map(String::from).collect();
            assert!(parse_rules(&args, false, ids).is_err(), "{bad}");
        }
    }
}
