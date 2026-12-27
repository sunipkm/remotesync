//! The byte streams operations run over, and TCP+TLS.
//!
//! Every connection to another device is an iroh connection (see
//! `remote.rs`), which moves between a local path, punched and direct paths
//! across the internet and the relay while it runs. TCP+TLS remains for
//! networks that block UDP, and for a first contact with a device whose key
//! is not known yet (iroh needs it to connect): a device reached at an
//! address typed in, or pairing. Both carry the same TLS 1.3 identity and
//! the same framed protocol; an operation runs over one bidirectional
//! stream either way, so everything above this module (`sync.rs`, `node/`)
//! is transport-agnostic.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::identity;

/// A connection to another device is kept for its next operations, each a
/// new stream on it, rather than a handshake (with certificates) each:
/// periodic exchanges (the desk's state, the screen layout, the sync) would
/// otherwise make a new connection every few seconds. One unused this long
/// leaves the pool; it closes once no stream holds it either.
pub(crate) const POOL_IDLE: Duration = Duration::from_secs(90);

/// On a kept connection, the receiving side answers each stream after the
/// first with this byte as it accepts it.
pub(crate) const STREAM_ACCEPTED: u8 = 0x01;

/// How long to wait for [`STREAM_ACCEPTED`] on a kept connection.
pub(crate) const ACCEPT_WAIT: Duration = Duration::from_millis(1500);

/// Whether a connection failed because the two sides share no protocol
/// version (TLS ALPN): neither offered one the other speaks.
pub fn is_version_mismatch(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_ascii_lowercase();
    // TLS alert 120 (no_application_protocol), as rustls and iroh word it.
    [
        "noapplicationprotocol",
        "no_application_protocol",
        "no application protocol",
        "doesn't support any known protocol",
        "error 120",
    ]
    .iter()
    .any(|m| text.contains(m))
}

/// Whether `e` is a connection, or a stream on it, ending under an
/// operation: the other device went away, or its path did.
pub fn is_connection_lost(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<iroh::endpoint::ConnectionError>()
        .is_some()
        || e.downcast_ref::<iroh::endpoint::ReadError>().is_some()
        || e.downcast_ref::<iroh::endpoint::WriteError>().is_some()
}

/// Which transports to use (*Settings → Network → Transport*).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preference {
    /// iroh (UDP) first, TCP if UDP doesn't get through.
    #[default]
    Auto,
    /// UDP only: iroh. (Named for the QUIC both carry.)
    Quic,
    /// TCP only.
    Tcp,
}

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

fn reach_of(addr: Option<SocketAddr>) -> Reach {
    match addr {
        Some(a) if is_local_ip(a.ip()) => Reach::Local,
        _ => Reach::Internet,
    }
}

pub(crate) enum Inner {
    Tcp(Box<tokio_rustls::TlsStream<TcpStream>>),
    Iroh {
        send: iroh::endpoint::SendStream,
        recv: iroh::endpoint::RecvStream,
        conn: iroh::endpoint::Connection,
        /// Held while the stream lasts, on a connection this device opened:
        /// one with no stream left may be closed once unused.
        _lease: Option<Arc<()>>,
    },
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
    fn fixed(path: Path) -> PathWatch {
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

/// A stream's traffic class: the order in which the streams of one
/// connection are sent when it has more to send than its window admits.
/// Each class is a QUIC stream priority, sent highest first; streams of one
/// class take turns. The values leave room for a class between two of
/// them, or below [`Class::Bulk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Remote desktop, calls, keyboard and mouse: late data is worth less
    /// than dropped data.
    RealTime,
    /// Small exchanges that someone waits for: SSH, chat, presence,
    /// control.
    Interactive,
    /// Instruments' streams of records and files, ahead of other data.
    Instrument,
    /// Transfers and synchronization: throughput. A stream starts in it.
    Bulk,
}

impl Class {
    /// Its QUIC stream priority.
    pub const fn priority(self) -> i32 {
        match self {
            Class::RealTime => i32::MAX,
            Class::Interactive => 10_000,
            Class::Instrument => 1_000,
            Class::Bulk => 99,
        }
    }
}

/// What an interactive stream may send at once and stay interactive (see
/// [`Stream::yield_when_heavy`]): a terminal's screens, a page.
const LIGHT_BURST: u64 = 1 << 20;
/// And steadily, in bytes a second (1 Mbit/s).
const LIGHT_RATE: u64 = 125_000;

/// Tells an interactive stream (typing) from one that carries bulk data (a
/// file copied over SSH) by what it sends: an allowance of [`LIGHT_BURST`]
/// that refills at [`LIGHT_RATE`]. Used up, the stream is heavy, until half
/// of it is back (some 4 s of near silence).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Meter {
    left: u64,
    at: Instant,
    heavy: bool,
}

impl Meter {
    fn new(now: Instant) -> Meter {
        Meter {
            left: LIGHT_BURST,
            at: now,
            heavy: false,
        }
    }

    /// `bytes` were sent: the class the stream changes to, if it does.
    fn sent(&mut self, bytes: u64, now: Instant) -> Option<Class> {
        let ms = now.saturating_duration_since(self.at).as_millis();
        let back = u64::try_from(ms)
            .unwrap_or(u64::MAX)
            .saturating_mul(LIGHT_RATE)
            / 1000;
        // (Kept until it makes a byte: many small writes in a row.)
        if back > 0 {
            self.left = self.left.saturating_add(back).min(LIGHT_BURST);
            self.at = now;
        }
        let light_again = self.heavy && self.left >= LIGHT_BURST / 2;
        self.left = self.left.saturating_sub(bytes);
        if !self.heavy && self.left == 0 {
            self.heavy = true;
            Some(Class::Bulk)
        } else if light_again && self.left > 0 {
            self.heavy = false;
            Some(Class::Interactive)
        } else {
            None
        }
    }
}

/// One authenticated, bidirectional byte stream to a peer.
pub struct Stream {
    pub(crate) inner: Inner,
    /// Of a stream that yields when heavy.
    pub(crate) meter: Option<Meter>,
    pub peer_id: String,
    pub peer_addr: SocketAddr,
    /// The other device's Ed25519 key (its iroh endpoint ID), if its
    /// certificate carries one: what connects to it over iroh next time.
    pub peer_key: Option<[u8; 32]>,
    /// The protocol (TLS ALPN) both sides agreed on: the highest version
    /// both speak.
    pub alpn: Vec<u8>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("peer_id", &self.peer_id)
            .field("peer_addr", &self.peer_addr)
            .field("kind", &self.kind())
            .field("alpn", &String::from_utf8_lossy(&self.alpn))
            .finish()
    }
}

impl Stream {
    /// Puts the stream in `class` (see [`Class`]). On TCP, which carries one
    /// stream a connection, it changes nothing.
    pub fn set_class(&mut self, class: Class) {
        self.meter = None;
        self.prioritize(class);
    }

    /// Interactive, and bulk while it sends a lot ([`Meter`]): a tunnel, which
    /// may carry a terminal or a large copy. Each device tells by what it
    /// sends itself.
    pub fn yield_when_heavy(&mut self) {
        self.meter = Some(Meter::new(Instant::now()));
        self.prioritize(Class::Interactive);
    }

    fn prioritize(&self, class: Class) {
        if let Inner::Iroh { send, .. } = &self.inner {
            // (A stream already closed has nothing left to send.)
            let _ = send.set_priority(class.priority());
        }
    }

    /// The path in use now. An iroh connection moves between paths while it
    /// runs.
    pub fn kind(&self) -> Kind {
        match &self.inner {
            Inner::Tcp(_) => Kind::Tcp,
            Inner::Iroh { conn, .. } => iroh_path(conn).kind,
        }
    }

    /// The iroh connection a stream runs on, which carries the other
    /// device's next operations too (see [`crate::remote::next_stream`]).
    pub fn iroh_connection(&self) -> Option<iroh::endpoint::Connection> {
        match &self.inner {
            Inner::Iroh { conn, .. } => Some(conn.clone()),
            Inner::Tcp(_) => None,
        }
    }

    /// The stream's own datagrams (unreliable, unordered messages on its
    /// connection: media, which skip what's lost rather than wait), where
    /// the path carries them: iroh's, not TCP. Their reader runs on `rt`.
    pub fn datagrams(&self, rt: &tokio::runtime::Handle) -> Option<Datagrams> {
        let Inner::Iroh { conn, send, .. } = &self.inner else {
            return None;
        };
        conn.max_datagram_size()?;
        Datagrams::open(conn.clone(), u64::from(send.id()), rt)
    }

    /// The path, now and as it changes (see [`PathWatch`]).
    pub fn path(&self) -> PathWatch {
        match &self.inner {
            Inner::Iroh { conn, .. } => PathWatch::of(conn),
            Inner::Tcp(_) => PathWatch::fixed(Path {
                kind: Kind::Tcp,
                reach: reach_of(Some(self.peer_addr)),
                addr: Some(self.peer_addr),
            }),
        }
    }

    /// The state of the path an iroh stream runs on now, for the log (None
    /// over TCP). Keeps the connection: only for as long as the stream is
    /// used.
    pub fn path_report(&self) -> Option<impl Fn() -> String + Send + Sync + 'static> {
        let conn = self.iroh_connection()?;
        Some(move || {
            let paths = conn.paths();
            let Some(p) = paths.iter().find(|p| p.is_selected()) else {
                return "no path selected".to_string();
            };
            let s = p.stats();
            format!(
                "{}: window {} KB, round trip {} ms, {} of {} packets lost",
                iroh_path(&conn).kind,
                s.cwnd / 1000,
                s.rtt.as_millis(),
                s.lost_packets,
                s.sent_packets
            )
        })
    }

    /// Where the other device is (see [`Reach`]).
    pub fn reach(&self) -> Reach {
        match &self.inner {
            Inner::Iroh { conn, .. } => iroh_path(conn).reach,
            Inner::Tcp(_) => reach_of(Some(self.peer_addr)),
        }
    }

    /// Writes all of `data`. On iroh, the connection keeps a reference to
    /// the memory until the peer has it, instead of copying it.
    pub async fn write_bytes(&mut self, data: Bytes) -> io::Result<()> {
        match &mut self.inner {
            Inner::Tcp(s) => s.write_all(&data).await,
            Inner::Iroh { send, .. } => send.write_chunk(data).await.map_err(io::Error::other),
        }
    }

    /// Ends the stream gracefully, making sure everything written has
    /// reached the peer before the connection goes away. (Dropping a QUIC
    /// connection closes it immediately, discarding unacknowledged data,
    /// so this must be called after the last write of an operation.)
    pub async fn finish(self) {
        match self.inner {
            Inner::Tcp(mut s) => {
                let _ = tokio::time::timeout(Duration::from_secs(5), s.shutdown()).await;
            }
            // The connection stays open for the next operations (it is kept
            // for `POOL_IDLE`); it closes once nothing holds it.
            Inner::Iroh { mut send, recv, .. } => {
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(10), send.stopped()).await;
                drop(recv);
            }
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Inner::Iroh { recv, .. } => Pin::new(recv).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = match &mut this.inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Inner::Iroh { send, .. } => {
                Pin::new(send).poll_write(cx, buf).map_err(io::Error::other)
            }
        };
        if let Poll::Ready(Ok(n)) = &r
            && let Some(m) = &mut this.meter
            && let Some(class) = m.sent(*n as u64, Instant::now())
        {
            log::debug!("a tunnel to {}: {class:?} now", this.peer_id);
            this.prioritize(class);
        }
        r
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Inner::Iroh { send, .. } => Pin::new(send).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Inner::Iroh { send, .. } => Pin::new(send).poll_shutdown(cx),
        }
    }
}

/// Requested UDP socket buffer size, for the local path. OS defaults are
/// far too small for a fast QUIC link (macOS: 768 KB receive / 9 KB send;
/// Windows: 64 KB): bursts overflow them and the drops look like
/// congestion. The OS may grant less (Linux caps at `net.core.rmem_max`
/// unless raised).
const UDP_BUFFER: usize = 8 << 20;

pub(crate) fn udp_socket(addr: SocketAddr) -> Result<std::net::UdpSocket> {
    let sock = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    // Tuning override for testing: REMOTESYNC_UDPBUF=<bytes>.
    let want = std::env::var("REMOTESYNC_UDPBUF")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(UDP_BUFFER);
    // macOS rejects sizes over its limit (kern.ipc.maxsockbuf) instead of
    // capping them: step down until one is accepted.
    let sizes = [want, want / 2, want / 4, want / 8];
    let _ = sizes
        .iter()
        .find(|&&n| sock.set_recv_buffer_size(n).is_ok());
    let _ = sizes
        .iter()
        .find(|&&n| sock.set_send_buffer_size(n).is_ok());
    // Info level for the listening endpoint (once per app run), not for
    // every CLI command's.
    let level = if addr.port() == 0 {
        log::Level::Debug
    } else {
        log::Level::Info
    };
    log::log!(
        level,
        "local path: UDP buffers recv {} KB, send {} KB",
        sock.recv_buffer_size().unwrap_or(0) / 1024,
        sock.send_buffer_size().unwrap_or(0) / 1024,
    );
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

/// The TLS configurations, and TCP connections with them.
pub struct Transports {
    server_tls: Arc<rustls::ServerConfig>,
    client_tls: Arc<rustls::ClientConfig>,
}

impl Transports {
    pub fn new(
        server_tls: Arc<rustls::ServerConfig>,
        client_tls: Arc<rustls::ClientConfig>,
    ) -> Result<Self> {
        Ok(Transports {
            server_tls,
            client_tls,
        })
    }

    pub fn tls_acceptor(&self) -> tokio_rustls::TlsAcceptor {
        tokio_rustls::TlsAcceptor::from(self.server_tls.clone())
    }

    /// A TCP+TLS connection to `addr`, which carries one operation.
    pub async fn connect(&self, addr: SocketAddr) -> Result<Stream> {
        let tcp = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow!("TCP connect timed out"))??;
        tune_tcp(&tcp);
        let connector = tokio_rustls::TlsConnector::from(self.client_tls.clone());
        let tls = tokio::time::timeout(
            Duration::from_secs(10),
            connector.connect(identity::server_name()?, tcp),
        )
        .await
        .map_err(|_| anyhow!("TLS handshake timed out"))??;
        let (peer_id, peer_key) = tls_peer(tls.get_ref().1.peer_certificates())?;
        Ok(Stream {
            alpn: tls.get_ref().1.alpn_protocol().unwrap_or_default().to_vec(),
            inner: Inner::Tcp(Box::new(tls.into())),
            meter: None,
            peer_id,
            peer_key,
            peer_addr: addr,
        })
    }
}

/// The peer's device ID and key, from its certificate.
fn tls_peer(certs: Option<&[CertificateDer<'_>]>) -> Result<(String, Option<[u8; 32]>)> {
    let cert = certs
        .and_then(|c| c.first())
        .ok_or_else(|| anyhow!("peer presented no certificate"))?;
    Ok((
        identity::fingerprint(cert),
        identity::cert_public_key(cert.as_ref()),
    ))
}

/// No Nagle delay, and keepalive probes: without them a TCP connection
/// whose other end vanished (sleep, Wi-Fi drop, crash) is never noticed by
/// the side that's only reading, and its transfer hangs forever.
fn tune_tcp(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    let ka = socket2::TcpKeepalive::new().with_time(Duration::from_secs(10));
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    let ka = ka.with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let ka = ka.with_retries(4);
    if let Err(e) = socket2::SockRef::from(tcp).set_tcp_keepalive(&ka) {
        log::debug!("TCP keepalive: {e}");
    }
}

/// Server side: completes an accepted TCP connection's TLS handshake.
pub async fn accept_tcp(
    acceptor: &tokio_rustls::TlsAcceptor,
    tcp: TcpStream,
    addr: SocketAddr,
) -> Result<Stream> {
    tune_tcp(&tcp);
    let tls = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await??;
    let (peer_id, peer_key) = tls_peer(tls.get_ref().1.peer_certificates())?;
    Ok(Stream {
        alpn: tls.get_ref().1.alpn_protocol().unwrap_or_default().to_vec(),
        inner: Inner::Tcp(Box::new(tls.into())),
        meter: None,
        peer_id,
        peer_key,
        peer_addr: addr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use tokio::io::AsyncReadExt;

    fn transports_with(dir: &std::path::Path, alpns: &[Vec<u8>]) -> (Identity, Transports) {
        let id = Identity::load_or_create(dir).unwrap();
        let t = Transports::new(
            id.server_config(alpns).unwrap(),
            id.client_config(alpns).unwrap(),
        )
        .unwrap();
        (id, t)
    }

    /// TCP+TLS authenticates both sides with their device certificates:
    /// each sees the other's device ID and key.
    #[test]
    fn a_tunnel_is_bulk_only_while_it_sends_a_lot() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Typing and its answers, for an hour: never.
        let mut m = Meter::new(t0);
        assert!((0..36_000).all(|i| m.sent(2_000, at(i * 100)).is_none()));
        // A screenful of 1 MB less a little: neither.
        let mut m = Meter::new(t0);
        assert_eq!(m.sent(LIGHT_BURST - 1, t0), None);
        // A copy at 5 Mbit/s: bulk within seconds, once, while it runs.
        let mut m = Meter::new(t0);
        let changes: Vec<(u64, Class)> = (0..6_000)
            .filter_map(|i| m.sent(6_250, at(i * 10)).map(|c| (i * 10, c)))
            .collect();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(changes[0].0 < 3_000 && changes[0].1 == Class::Bulk);
        // Done: typing 2 s later is still bulk, 5 s later interactive.
        assert_eq!(m.sent(100, at(62_000)), None);
        assert_eq!(m.sent(100, at(65_000)), Some(Class::Interactive));
        // Small writes in quick succession still get their allowance back.
        let mut m = Meter::new(t0);
        m.sent(LIGHT_BURST, t0);
        let back = (1..50_000)
            .find(|i| m.sent(1, t0 + Duration::from_micros(i * 100)) == Some(Class::Interactive));
        assert!(back.is_some_and(|i| i > 40_000), "{back:?}");
    }

    #[tokio::test]
    async fn tcp_authenticates_both_ways() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, ta) = transports_with(da.path(), &[b"test/1".to_vec()]);
        let (b, tb) = transports_with(db.path(), &[b"test/1".to_vec()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tb.tls_acceptor();
        let (a_id, a_key) = (a.id.clone(), a.public_key());
        let server = tokio::spawn(async move {
            let (tcp, from) = listener.accept().await.unwrap();
            let mut s = accept_tcp(&acceptor, tcp, from).await.unwrap();
            assert_eq!(s.peer_id, a_id);
            assert_eq!(s.peer_key, Some(a_key));
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(&buf).await.unwrap();
            s.finish().await;
        });
        let mut s = ta.connect(addr).await.unwrap();
        assert_eq!(s.kind(), Kind::Tcp);
        assert_eq!(s.peer_id, b.id);
        assert_eq!(s.peer_key, Some(b.public_key()));
        s.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        s.finish().await;
        server.await.unwrap();
    }

    /// Each side lists the versions it speaks, newest first; a connection
    /// uses the newest both speak, or fails plainly when there's none.
    #[tokio::test]
    async fn versions_are_agreed_in_the_handshake() {
        let v = |n: u32| format!("test/{n}").into_bytes();
        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let (_, server) = transports_with(dirs[0].path(), &[v(3), v(2)]);
        let (_, newer) = transports_with(dirs[1].path(), &[v(4), v(3), v(2)]);
        let (_, older) = transports_with(dirs[2].path(), &[v(1)]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = server.tls_acceptor();
        tokio::spawn(async move {
            while let Ok((tcp, from)) = listener.accept().await {
                if let Ok(mut s) = accept_tcp(&acceptor, tcp, from).await {
                    let mut hi = [0u8; 2];
                    if s.read_exact(&mut hi).await.is_ok() {
                        let _ = s.write_all(&s.alpn.clone()).await;
                    }
                    s.finish().await;
                }
            }
        });
        let mut s = newer.connect(addr).await.unwrap();
        assert_eq!(s.alpn, v(3), "the newest both speak");
        s.write_all(b"hi").await.unwrap();
        let mut back = vec![0u8; 6];
        s.read_exact(&mut back).await.unwrap();
        assert_eq!(back, v(3), "the server agrees");
        let Err(e) = older.connect(addr).await else {
            panic!("connected without a common version");
        };
        assert!(is_version_mismatch(&e), "{e:#}");
    }
}

#[cfg(test)]
mod reach_tests {
    use super::*;

    #[test]
    fn local_addresses() {
        for a in [
            "10.0.0.5",
            "192.168.1.5",
            "172.20.1.1",
            "100.101.102.103",
            "169.254.1.2",
            "127.0.0.1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local_ip(a.parse().unwrap()), "{a}");
        }
        for a in [
            "198.51.100.7",
            "203.0.113.7",
            "100.128.0.1",
            "2001:db8::1",
            "8.8.8.8",
        ] {
            assert!(!is_local_ip(a.parse().unwrap()), "{a}");
        }
    }
}

/// Datagrams' routes: by connection and stream, the receivers waiting for
/// them; and the connections whose datagrams are read.
#[derive(Default)]
struct Routes {
    to: std::collections::HashMap<(usize, u64), tokio::sync::mpsc::Sender<Bytes>>,
    reading: std::collections::HashSet<usize>,
}

static ROUTES: std::sync::Mutex<Option<Routes>> = std::sync::Mutex::new(None);

fn routes<T>(f: impl FnOnce(&mut Routes) -> T) -> T {
    let mut r = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
    f(r.get_or_insert_with(Routes::default))
}

/// A stream's datagrams (see [`Stream::datagrams`]): each carries the
/// stream's ID first (8 bytes, big-endian), since several streams share a
/// connection.
pub struct Datagrams {
    conn: iroh::endpoint::Connection,
    tag: u64,
    arrived: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Bytes>>,
}

impl Datagrams {
    fn open(
        conn: iroh::endpoint::Connection,
        tag: u64,
        rt: &tokio::runtime::Handle,
    ) -> Option<Datagrams> {
        let id = conn.stable_id();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let start = routes(|r| {
            r.to.insert((id, tag), tx);
            r.reading.insert(id)
        });
        if start {
            let reader = conn.clone();
            rt.spawn(async move {
                while let Ok(d) = reader.read_datagram().await {
                    let Some((head, body)) = d.split_first_chunk::<8>() else {
                        continue;
                    };
                    let tag = u64::from_be_bytes(*head);
                    let to = routes(|r| r.to.get(&(id, tag)).cloned());
                    if let Some(to) = to {
                        // Dropped when the reader is behind: a datagram.
                        let _ = to.try_send(Bytes::copy_from_slice(body));
                    }
                }
                routes(|r| {
                    r.reading.remove(&id);
                    r.to.retain(|(c, _), _| *c != id);
                });
            });
        }
        Some(Datagrams {
            conn,
            tag,
            arrived: tokio::sync::Mutex::new(rx),
        })
    }

    /// Sends one datagram (dropped, not queued, when the path is full).
    pub fn send(&self, data: &[u8]) -> Result<()> {
        let mut d = Vec::with_capacity(8 + data.len());
        d.extend_from_slice(&self.tag.to_be_bytes());
        d.extend_from_slice(data);
        self.conn
            .send_datagram(Bytes::from(d))
            .map_err(|e| anyhow!("a datagram: {e}"))
    }

    /// The next datagram for this stream; `None` once the connection ends.
    pub async fn recv(&self) -> Option<Bytes> {
        self.arrived.lock().await.recv().await
    }
}

impl Drop for Datagrams {
    fn drop(&mut self) {
        let id = self.conn.stable_id();
        routes(|r| r.to.remove(&(id, self.tag)));
    }
}
