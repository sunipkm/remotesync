//! Byte-stream transports: QUIC (UDP) preferred, TCP+TLS as the fallback.
//!
//! Both carry the same TLS 1.3 identity and the same framed protocol; an
//! operation runs over one bidirectional stream either way, so everything
//! above this module (`sync.rs`, `node/`) is transport-agnostic.
//!
//! Why QUIC rather than raw UDP: QUIC *is* the reliable, congestion-
//! controlled, encrypted protocol over UDP. It recovers from loss without
//! TCP's head-of-line stalls, survives address changes (Wi-Fi roaming),
//! and gets through more NATs. TCP remains for networks that block UDP:
//! the two race, QUIC with a head start ([`QUIC_HEAD_START`]), and the
//! first connected is used. An address where QUIC keeps losing is given
//! TCP alone for a while, from 30 s doubling to [`UDP_HOLD_MAX`], and
//! QUIC again at once when it works: UDP fails now and then (a restart, a
//! Wi-Fi change) and comes back.

use crate::Locked;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::identity;

/// How long a QUIC handshake may take, at most.
pub const QUIC_ATTEMPT: Duration = Duration::from_millis(2500);
/// QUIC alone this long, then TCP races it.
pub const QUIC_HEAD_START: Duration = Duration::from_millis(300);

/// A QUIC connection to another device on the local network is kept for
/// its next operations, each a new stream on it, rather than a handshake
/// (with certificates) each: periodic exchanges (the desk's state, the
/// screen layout, the sync) would otherwise make a new connection every few
/// seconds. One unused this long leaves the pool; it closes once no stream
/// holds it either.
pub(crate) const POOL_IDLE: Duration = Duration::from_secs(90);

/// On a kept connection, the receiving side answers each stream after the
/// first with this byte as it accepts it: a device that takes one stream
/// per connection (an earlier build) never does, and the stream is opened
/// on a new connection instead.
pub(crate) const STREAM_ACCEPTED: u8 = 0x01;

/// How long to wait for [`STREAM_ACCEPTED`] on a kept connection (on the
/// local network, a device that does answers within milliseconds).
pub(crate) const ACCEPT_WAIT: Duration = Duration::from_millis(1500);
/// After QUIC lost to an address: TCP alone for this long, doubling with
/// each loss in a row up to [`UDP_HOLD_MAX`].
const UDP_HOLD: Duration = Duration::from_secs(30);
const UDP_HOLD_MAX: Duration = Duration::from_secs(300);

/// QUIC losses in a row to an address, and until when it's left out.
#[derive(Clone, Copy)]
struct UdpHold {
    losses: u32,
    until: Instant,
}

/// Whether a connection failed because the two sides share no protocol
/// version (TLS ALPN): neither offered one the other speaks.
pub fn is_version_mismatch(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_ascii_lowercase();
    // TLS alert 120 (no_application_protocol), as rustls, quinn and iroh
    // word it.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preference {
    /// QUIC first, TCP if UDP doesn't get through.
    #[default]
    Auto,
    Quic,
    Tcp,
}

/// The path a stream runs over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Our own QUIC, to an address found by mDNS or typed in.
    Quic,
    /// TCP+TLS, where UDP doesn't get through (or by choice).
    Tcp,
    /// iroh, on a direct (hole-punched) path.
    Direct,
    /// iroh, on its local path (see `local.rs`).
    Local,
    /// iroh, through the relay.
    Relay,
    /// A direct path of our own (see `punch.rs`): scrambled UDP, on a
    /// QUIC connection of its own or as a path of an iroh connection.
    Punched,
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

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Kind::Quic => "QUIC",
            Kind::Tcp => "TCP",
            Kind::Direct => "direct",
            Kind::Local => "local",
            Kind::Relay => "relay",
            Kind::Punched => "punched",
        })
    }
}

pub(crate) enum Inner {
    Tcp(Box<tokio_rustls::TlsStream<TcpStream>>),
    Quic {
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        conn: quinn::Connection,
    },
    Iroh {
        send: iroh::endpoint::SendStream,
        recv: iroh::endpoint::RecvStream,
        conn: iroh::endpoint::Connection,
    },
    /// A stream on a punched connection (see `punch.rs`), which outlives
    /// it: the connection is kept for the device's next operations.
    Shared {
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
}

/// Reports the path a stream runs over, for as long as anyone asks: an
/// iroh connection can move from the relay to a direct path (or back)
/// while a transfer runs. Doesn't keep the connection alive.
#[derive(Clone)]
pub struct PathProbe(Probe);

#[derive(Clone)]
enum Probe {
    Fixed(Kind, Reach),
    Iroh {
        conn: iroh::endpoint::WeakConnectionHandle,
        last: Arc<Mutex<(Kind, Reach)>>,
    },
}

impl PathProbe {
    /// The current path, or the last one seen once the connection closed.
    pub fn kind(&self) -> Kind {
        self.now().0
    }

    /// Where the other device is (see [`Reach`]), now or as last seen.
    pub fn reach(&self) -> Reach {
        self.now().1
    }

    fn now(&self) -> (Kind, Reach) {
        match &self.0 {
            Probe::Fixed(k, r) => (*k, *r),
            Probe::Iroh { conn, last } => {
                let mut last = last.locked();
                // A moment with no path selected leaves the last one.
                if let Some(c) = conn.upgrade()
                    && crate::remote::has_selected(&c)
                {
                    *last = iroh_path(&c);
                }
                *last
            }
        }
    }
}

fn iroh_path(c: &iroh::endpoint::Connection) -> (Kind, Reach) {
    if crate::remote::is_relayed(c) {
        (Kind::Relay, Reach::Relay)
    } else if crate::remote::is_local(c) {
        (Kind::Local, Reach::Local)
    } else if crate::remote::is_punched(c) {
        (Kind::Punched, reach_of(crate::remote::selected_addr(c)))
    } else {
        (Kind::Direct, reach_of(crate::remote::selected_addr(c)))
    }
}

/// One authenticated, bidirectional byte stream to a peer.
pub struct Stream {
    pub(crate) inner: Inner,
    pub peer_id: String,
    pub peer_addr: SocketAddr,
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
    /// The path in use now. An iroh connection can move from the relay
    /// to a direct path while it runs.
    pub fn kind(&self) -> Kind {
        match &self.inner {
            Inner::Tcp(_) => Kind::Tcp,
            Inner::Quic { .. } => Kind::Quic,
            Inner::Iroh { conn, .. } => iroh_path(conn).0,
            Inner::Shared { .. } => Kind::Punched,
        }
    }

    /// A new stream on a punched connection (the side that opens it).
    pub async fn shared(conn: &quinn::Connection, peer_addr: SocketAddr) -> Result<Stream> {
        let (send, recv) = conn.open_bi().await?;
        Ok(Stream {
            alpn: quic_alpn(conn),
            inner: Inner::Shared { send, recv },
            peer_id: quic_peer_id(conn)?,
            peer_addr,
        })
    }

    /// The other device's next stream on a punched connection.
    pub async fn accept_shared(conn: &quinn::Connection) -> Result<Stream> {
        let (send, recv) = conn.accept_bi().await?;
        Ok(Stream {
            alpn: quic_alpn(conn),
            inner: Inner::Shared { send, recv },
            peer_id: quic_peer_id(conn)?,
            peer_addr: conn.remote_address(),
        })
    }

    /// The QUIC connection a local-network stream runs on, which carries
    /// the other device's next operations too (see `POOL_IDLE`).
    pub fn quic_connection(&self) -> Option<quinn::Connection> {
        match &self.inner {
            Inner::Quic { conn, .. } => Some(conn.clone()),
            _ => None,
        }
    }

    /// The iroh connection a stream from another network runs on, which
    /// carries the other device's next operations too (see
    /// [`crate::remote::next_stream`]).
    pub fn iroh_connection(&self) -> Option<iroh::endpoint::Connection> {
        match &self.inner {
            Inner::Iroh { conn, .. } => Some(conn.clone()),
            _ => None,
        }
    }

    pub fn probe(&self) -> PathProbe {
        PathProbe(match &self.inner {
            Inner::Iroh { conn, .. } => Probe::Iroh {
                conn: conn.weak_handle(),
                last: Arc::new(Mutex::new(iroh_path(conn))),
            },
            _ => Probe::Fixed(self.kind(), self.reach()),
        })
    }

    /// The state of the QUIC connection a local-network stream runs on, for
    /// the log (None for the other kinds). Keeps the connection: only for
    /// as long as the stream is used.
    pub fn path_report(&self) -> Option<impl Fn() -> String + Send + Sync + 'static> {
        let conn = self.quic_connection()?;
        Some(move || {
            let p = conn.stats().path;
            format!(
                "window {} KB, round trip {} ms, {} of {} packets lost",
                p.cwnd / 1000,
                p.rtt.as_millis(),
                p.lost_packets,
                p.sent_packets
            )
        })
    }

    /// Where the other device is (see [`Reach`]).
    pub fn reach(&self) -> Reach {
        match &self.inner {
            Inner::Iroh { conn, .. } => iroh_path(conn).1,
            _ => reach_of(Some(self.peer_addr)),
        }
    }

    /// Writes all of `data`. On QUIC, the connection keeps a reference to
    /// the memory until the peer has it, instead of copying it.
    pub async fn write_bytes(&mut self, data: Bytes) -> io::Result<()> {
        match &mut self.inner {
            Inner::Tcp(s) => s.write_all(&data).await,
            Inner::Quic { send, .. } | Inner::Shared { send, .. } => {
                send.write_chunk(data).await.map_err(io::Error::other)
            }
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
            // The connection stays for the device's next operations (see
            // `POOL_IDLE`); it closes once nothing holds it.
            Inner::Quic { mut send, recv, .. } => {
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(10), send.stopped()).await;
                drop(recv);
            }
            // The connection stays open for the next operations (the side
            // that connected keeps it for `POOL_IDLE`); it closes once
            // nothing holds it.
            Inner::Iroh { mut send, recv, .. } => {
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(10), send.stopped()).await;
                drop(recv);
            }
            Inner::Shared { mut send, recv } => {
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
            Inner::Quic { recv, .. } => Pin::new(recv).poll_read(cx, buf),
            Inner::Iroh { recv, .. } => Pin::new(recv).poll_read(cx, buf),
            Inner::Shared { recv, .. } => Pin::new(recv).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Inner::Quic { send, .. } => {
                Pin::new(send).poll_write(cx, buf).map_err(io::Error::other)
            }
            Inner::Iroh { send, .. } => {
                Pin::new(send).poll_write(cx, buf).map_err(io::Error::other)
            }
            Inner::Shared { send, .. } => {
                Pin::new(send).poll_write(cx, buf).map_err(io::Error::other)
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Inner::Quic { send, .. } => Pin::new(send).poll_flush(cx),
            Inner::Iroh { send, .. } => Pin::new(send).poll_flush(cx),
            Inner::Shared { send, .. } => Pin::new(send).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Tcp(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Inner::Quic { send, .. } => Pin::new(send).poll_shutdown(cx),
            Inner::Iroh { send, .. } => Pin::new(send).poll_shutdown(cx),
            Inner::Shared { send, .. } => Pin::new(send).poll_shutdown(cx),
        }
    }
}

fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut tc = quinn::TransportConfig::default();
    // UDP has no FIN/RST, so a peer that vanishes (crash, sleep, cable
    // pulled) is only noticed when the idle timeout fires: keep it short.
    // Keep-alives hold healthy-but-quiet connections open meanwhile, e.g.
    // while a user decides on an offer or a pairing.
    tc.keep_alive_interval(Some(Duration::from_secs(4)));
    tc.max_idle_timeout(Some(
        // 12 s, in milliseconds.
        quinn::IdleTimeout::from(quinn::VarInt::from_u32(12_000)),
    ));
    // Large windows so a single stream can fill fast LAN links (the
    // defaults are sized for the internet).
    tc.stream_receive_window(quinn::VarInt::from_u32(32 << 20));
    tc.receive_window(quinn::VarInt::from_u32(64 << 20));
    tc.send_window(64 << 20);
    // Congestion control (the sender's is what counts). See `congestion`.
    match congestion() {
        "cubic" => {}
        "newreno" => {
            tc.congestion_controller_factory(Arc::new(quinn::congestion::NewRenoConfig::default()));
        }
        _ => {
            tc.congestion_controller_factory(Arc::new(crate::congestion::SteadyConfig::default()));
        }
    }
    // Tuning override for testing: initial packet size (default 1200,
    // raised by path MTU discovery).
    if let Some(mtu) = std::env::var("REMOTESYNC_MTU")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        tc.initial_mtu(mtu);
    }
    Arc::new(tc)
}

/// BBR by default. Cubic and NewReno read every lost packet as congestion
/// and back off, but on Wi-Fi most losses are interference, so they never
/// reach the link's speed; BBR paces by measured bandwidth and RTT
/// instead (with a floor under its window, for traffic in bursts: see
/// `congestion.rs`). quinn marks its BBR experimental: `REMOTESYNC_CC=cubic` (or
/// `newreno`) switches back, for comparison.
fn congestion() -> &'static str {
    match std::env::var("REMOTESYNC_CC").as_deref() {
        Ok("cubic") => "cubic",
        Ok("newreno") => "newreno",
        _ => "bbr",
    }
}

/// Requested UDP socket buffer size. OS defaults are far too small for a
/// fast QUIC link (macOS: 768 KB receive / 9 KB send; Windows: 64 KB):
/// bursts overflow them and the drops look like congestion. The OS may
/// grant less (Linux caps at `net.core.rmem_max` unless raised).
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
    // every CLI command's outgoing one.
    let level = if addr.port() == 0 {
        log::Level::Debug
    } else {
        log::Level::Info
    };
    log::log!(
        level,
        "QUIC: UDP buffers recv {} KB, send {} KB; congestion control {}",
        sock.recv_buffer_size().unwrap_or(0) / 1024,
        sock.send_buffer_size().unwrap_or(0) / 1024,
        congestion()
    );
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

/// The server turned QUIC away on purpose (it's set to TCP only), as
/// opposed to UDP being blocked: switch to TCP at once, and don't
/// remember the address as UDP-blocked.
fn is_refusal(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<quinn::ConnectionError>(),
            Some(quinn::ConnectionError::ConnectionClosed(close))
                if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
        )
    })
}

fn endpoint(addr: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    Ok(quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        server,
        udp_socket(addr)?,
        Arc::new(quinn::TokioRuntime),
    )?)
}

/// QUIC endpoint state plus the TLS configs for both transports.
pub struct Transports {
    server_tls: Arc<rustls::ServerConfig>,
    client_tls: Arc<rustls::ClientConfig>,
    quic_client: quinn::ClientConfig,
    quic_server: quinn::ServerConfig,
    endpoint: Mutex<Option<quinn::Endpoint>>,
    udp_held: Mutex<HashMap<SocketAddr, UdpHold>>,
    /// Kept QUIC connections, by address, with when each was last used.
    pool: Mutex<HashMap<SocketAddr, (quinn::Connection, std::time::Instant)>>,
}

impl Transports {
    pub fn new(
        server_tls: Arc<rustls::ServerConfig>,
        client_tls: Arc<rustls::ClientConfig>,
    ) -> Result<Self> {
        let tc = transport_config();
        let mut quic_server = quinn::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_tls.clone())
                .map_err(|e| anyhow!("QUIC server config: {e}"))?,
        ));
        quic_server.transport_config(tc.clone());
        let mut quic_client = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(client_tls.clone())
                .map_err(|e| anyhow!("QUIC client config: {e}"))?,
        ));
        quic_client.transport_config(tc);
        Ok(Transports {
            server_tls,
            client_tls,
            quic_client,
            quic_server,
            endpoint: Mutex::new(None),
            udp_held: Mutex::new(HashMap::new()),
            pool: Mutex::new(HashMap::new()),
        })
    }

    pub fn tls_acceptor(&self) -> tokio_rustls::TlsAcceptor {
        tokio_rustls::TlsAcceptor::from(self.server_tls.clone())
    }

    /// Binds the QUIC server on `port` (UDP). The same endpoint is then
    /// used for outgoing QUIC connections too.
    pub fn bind_server(&self, port: u16) -> Result<quinn::Endpoint> {
        let mut ep = endpoint(
            SocketAddr::from(([0, 0, 0, 0], port)),
            Some(self.quic_server.clone()),
        )?;
        // The default client config lives on this handle, not the shared
        // endpoint state, so it must be set before handing out clones.
        ep.set_default_client_config(self.quic_client.clone());
        *self.endpoint.locked() = Some(ep.clone());
        Ok(ep)
    }

    /// Closes the QUIC server endpoint (its connections end), for
    /// [`Transports::bind_server`] to open a fresh one on the same port:
    /// after the system slept, a Mac's went on carrying its own
    /// connections' traffic but answered no new ones. Its port, if open.
    pub fn close_server(&self) -> Option<u16> {
        let ep = self.endpoint.locked().take()?;
        let port = ep.local_addr().ok().map(|a| a.port());
        self.forget_connections();
        ep.close(0u32.into(), b"reopening");
        port
    }

    /// An endpoint on a punched socket (see `punch.rs`): scrambled, and a
    /// server too if `server` (the side that was asked).
    pub fn punched_endpoint(
        &self,
        sock: Arc<tokio::net::UdpSocket>,
        server: bool,
    ) -> Result<quinn::Endpoint> {
        let mut ep = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            server.then(|| self.quic_server.clone()),
            crate::punch::ObfsSocket::new(sock),
            Arc::new(quinn::TokioRuntime),
        )?;
        ep.set_default_client_config(self.quic_client.clone());
        Ok(ep)
    }

    fn client_endpoint(&self) -> Result<quinn::Endpoint> {
        let mut guard = self.endpoint.locked();
        if let Some(ep) = guard.as_ref() {
            return Ok(ep.clone());
        }
        let mut ep = endpoint(SocketAddr::from(([0, 0, 0, 0], 0)), None)?;
        ep.set_default_client_config(self.quic_client.clone());
        *guard = Some(ep.clone());
        Ok(ep)
    }

    /// QUIC is left out for `addr` now (it lost lately).
    pub fn udp_held(&self, addr: SocketAddr) -> bool {
        self.udp_held
            .locked()
            .get(&addr)
            .is_some_and(|h| Instant::now() < h.until)
    }

    fn udp_lost(&self, addr: SocketAddr, why: &str) {
        let mut map = self.udp_held.locked();
        map.retain(|_, h| h.until.elapsed() < UDP_HOLD_MAX);
        let losses = map.get(&addr).map_or(0, |h| h.losses) + 1;
        let hold = (UDP_HOLD * 2u32.saturating_pow(losses - 1)).min(UDP_HOLD_MAX);
        log::info!("QUIC to {addr} {why}: TCP alone for {} s", hold.as_secs());
        map.insert(
            addr,
            UdpHold {
                losses,
                until: Instant::now() + hold,
            },
        );
    }

    fn udp_won(&self, addr: SocketAddr) {
        self.udp_held.locked().remove(&addr);
    }

    /// Connects to `addr`: per `pref`; by default QUIC and TCP race (see
    /// the module's notes).
    pub async fn connect(&self, addr: SocketAddr, pref: Preference) -> Result<Stream> {
        // A kept QUIC connection first, apart from the race below: a device
        // that doesn't take another stream on it is then connected afresh,
        // without counting against QUIC.
        if pref != Preference::Tcp
            && let Some(s) = self.kept_stream(addr).await
        {
            return Ok(s);
        }
        let quic = async {
            match tokio::time::timeout(QUIC_ATTEMPT, self.connect_quic(addr)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow!("QUIC handshake timed out")),
            }
        };
        match pref {
            Preference::Tcp => return self.connect_tcp(addr).await,
            Preference::Quic => return quic.await,
            // The QUIC endpoint is bound to IPv4 only.
            Preference::Auto if !addr.is_ipv4() || self.udp_held(addr) => {
                return self.connect_tcp(addr).await;
            }
            Preference::Auto => {}
        }
        tokio::pin!(quic);
        // QUIC alone first: on a working network it's there by then.
        let mut quic_err = tokio::select! {
            r = &mut quic => match r {
                Ok(s) => {
                    self.udp_won(addr);
                    return Ok(s);
                }
                Err(e) => Some(e),
            },
            _ = tokio::time::sleep(QUIC_HEAD_START) => None,
        };
        let tcp = self.connect_tcp(addr);
        tokio::pin!(tcp);
        let mut tcp_err = None;
        loop {
            tokio::select! {
                r = &mut quic, if quic_err.is_none() => match r {
                    Ok(s) => {
                        self.udp_won(addr);
                        return Ok(s);
                    }
                    Err(e) => quic_err = Some(e),
                },
                r = &mut tcp, if tcp_err.is_none() => match r {
                    Ok(s) => {
                        match &quic_err {
                            Some(e) if is_refusal(e) => log::info!("{addr} only accepts TCP; using TCP"),
                            Some(e) => self.udp_lost(addr, &format!("failed ({e})")),
                            None => self.udp_lost(addr, "lost to TCP"),
                        }
                        return Ok(s);
                    }
                    Err(e) => tcp_err = Some(e),
                },
            }
            if let (Some(q), Some(_)) = (&quic_err, &tcp_err) {
                // Keep the TCP error as the source (callers classify it);
                // the QUIC outcome is context, for the debug log.
                let t = tcp_err.take().unwrap_or_else(|| anyhow!("TCP failed"));
                return Err(t.context(format!("QUIC: {q}; TCP")));
            }
        }
    }

    /// A new stream on the kept QUIC connection to `addr`, if there is one
    /// that takes it.
    async fn kept_stream(&self, addr: SocketAddr) -> Option<Stream> {
        let kept = {
            let mut pool = self.pool.locked();
            let now = std::time::Instant::now();
            pool.retain(|_, (c, used)| {
                c.close_reason().is_none() && now.duration_since(*used) < POOL_IDLE
            });
            pool.get_mut(&addr).map(|(c, used)| {
                *used = now;
                c.clone()
            })
        };
        let conn = kept?;
        match quic_stream(conn.clone(), addr).await {
            Ok(s) => Some(s),
            Err(e) => {
                log::debug!("kept QUIC connection to {addr}: {e:#}; connecting again");
                let mut pool = self.pool.locked();
                if pool
                    .get(&addr)
                    .is_some_and(|(c, _)| c.stable_id() == conn.stable_id())
                {
                    pool.remove(&addr);
                }
                None
            }
        }
    }

    /// A new QUIC connection to `addr`, kept for the next operations, and
    /// its first stream.
    async fn connect_quic(&self, addr: SocketAddr) -> Result<Stream> {
        let ep = self.client_endpoint()?;
        let conn = ep.connect(addr, identity::SERVER_NAME)?.await?;
        self.pool
            .locked()
            .insert(addr, (conn.clone(), std::time::Instant::now()));
        quic_stream(conn, addr).await
    }

    /// Closes the kept QUIC connections (an endpoint reopened, a network
    /// change): the next operations connect afresh.
    pub fn forget_connections(&self) {
        for (_, (c, _)) in self.pool.locked().drain() {
            c.close(0u32.into(), b"forgotten");
        }
    }

    async fn connect_tcp(&self, addr: SocketAddr) -> Result<Stream> {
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
        let peer_id = tls_peer_id(tls.get_ref().1.peer_certificates())?;
        Ok(Stream {
            alpn: tls.get_ref().1.alpn_protocol().unwrap_or_default().to_vec(),
            inner: Inner::Tcp(Box::new(tls.into())),
            peer_id,
            peer_addr: addr,
        })
    }
}

fn tls_peer_id(certs: Option<&[CertificateDer<'_>]>) -> Result<String> {
    let cert = certs
        .and_then(|c| c.first())
        .ok_or_else(|| anyhow!("peer presented no certificate"))?;
    Ok(identity::fingerprint(cert))
}

fn quic_alpn(conn: &quinn::Connection) -> Vec<u8> {
    conn.handshake_data()
        .and_then(|h| h.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|h| h.protocol)
        .unwrap_or_default()
}

/// The device ID a QUIC connection's peer authenticated as.
pub fn quic_peer_id(conn: &quinn::Connection) -> Result<String> {
    let certs = conn
        .peer_identity()
        .and_then(|any| any.downcast::<Vec<CertificateDer<'static>>>().ok())
        .ok_or_else(|| anyhow!("peer presented no certificate"))?;
    tls_peer_id(Some(&certs))
}

/// No Nagle delay, and keepalive probes: without them a TCP connection
/// whose other end vanished (sleep, Wi-Fi drop, crash) is never noticed by
/// the side that's only reading, and its transfer hangs forever. QUIC has
/// its own keep-alive and idle timeout.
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
    let peer_id = tls_peer_id(tls.get_ref().1.peer_certificates())?;
    Ok(Stream {
        alpn: tls.get_ref().1.alpn_protocol().unwrap_or_default().to_vec(),
        inner: Inner::Tcp(Box::new(tls.into())),
        peer_id,
        peer_addr: addr,
    })
}

/// Server side: completes an incoming QUIC connection and accepts its
/// first operation stream; [`next_quic_stream`] takes the next ones, on
/// [`Stream::quic_connection`].
pub async fn accept_quic(incoming: quinn::Incoming) -> Result<Stream> {
    let conn = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
    tokio::time::timeout(Duration::from_secs(30), next_quic_stream(&conn)).await?
}

/// Server side: the next operation stream on a QUIC connection the other
/// device keeps (see `POOL_IDLE`); an error once it closed. On each stream
/// after the first, the other device first sends [`STREAM_ACCEPTED`], and
/// gets it back.
pub async fn next_quic_stream(conn: &quinn::Connection) -> Result<Stream> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    if send.id().index() > 0 {
        let mut byte = [0u8; 1];
        tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte)).await??;
        if byte[0] != STREAM_ACCEPTED {
            return Err(anyhow!(
                "unexpected first byte {} on a kept connection",
                byte[0]
            ));
        }
        send.write_all(&[STREAM_ACCEPTED]).await?;
    }
    Ok(Stream {
        alpn: quic_alpn(conn),
        inner: Inner::Quic {
            send,
            recv,
            conn: conn.clone(),
        },
        peer_id: quic_peer_id(conn)?,
        peer_addr: conn.remote_address(),
    })
}

/// Client side: a new operation stream on `conn`. On a kept connection
/// (not its first stream), the two devices exchange [`STREAM_ACCEPTED`]
/// first: a device that takes a single stream per connection (an earlier
/// build) never accepts this one, and this fails within [`ACCEPT_WAIT`] for
/// the caller to connect afresh, before anything of the operation is sent.
async fn quic_stream(conn: quinn::Connection, addr: SocketAddr) -> Result<Stream> {
    let peer_id = quic_peer_id(&conn)?;
    let (mut send, mut recv) = conn.open_bi().await?;
    if send.id().index() > 0 {
        send.write_all(&[STREAM_ACCEPTED]).await?;
        let mut byte = [0u8; 1];
        tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte))
            .await
            .map_err(|_| anyhow!("the other device didn't take a second stream"))??;
        if byte[0] != STREAM_ACCEPTED {
            return Err(anyhow!(
                "unexpected answer {} on a kept connection",
                byte[0]
            ));
        }
    }
    Ok(Stream {
        alpn: quic_alpn(&conn),
        inner: Inner::Quic { send, recv, conn },
        peer_id,
        peer_addr: addr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use tokio::io::AsyncReadExt;

    fn transports(dir: &std::path::Path) -> (Identity, Transports) {
        transports_with(dir, &[b"test/1".to_vec()])
    }

    fn transports_with(dir: &std::path::Path, alpns: &[Vec<u8>]) -> (Identity, Transports) {
        let id = Identity::load_or_create(dir).unwrap();
        let t = Transports::new(
            id.server_config(alpns).unwrap(),
            id.client_config(alpns).unwrap(),
        )
        .unwrap();
        (id, t)
    }

    /// A QUIC endpoint and a TCP listener on one port, free for both: tests
    /// run in parallel, and another may hold the TCP port matching a new
    /// QUIC endpoint's (or the system may hand out such a port, as macOS
    /// does).
    async fn quic_and_tcp_server(
        t: &Transports,
    ) -> (quinn::Endpoint, u16, tokio::net::TcpListener) {
        for _ in 0..100 {
            let ep = t.bind_server(0).unwrap();
            let port = ep.local_addr().unwrap().port();
            if let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                return (ep, port, listener);
            }
        }
        panic!("no port free for both QUIC and TCP");
    }

    /// A server that answers each stream with its first byte plus one, on
    /// every stream of every connection (as `serve.rs` serves them).
    fn echo_server(t: &Transports) -> SocketAddr {
        let ep = t.bind_server(0).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], ep.local_addr().unwrap().port()));
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                tokio::spawn(async move {
                    let Ok(first) = accept_quic(inc).await else {
                        return;
                    };
                    let conn = first.quic_connection().unwrap();
                    let answer = |mut s: Stream| {
                        tokio::spawn(async move {
                            let mut b = [0u8; 1];
                            if s.read_exact(&mut b).await.is_ok() {
                                let _ = s.write_all(&[b[0] + 1]).await;
                                s.finish().await;
                            }
                        });
                    };
                    answer(first);
                    loop {
                        match next_quic_stream(&conn).await {
                            Ok(s) => answer(s),
                            Err(_) if conn.close_reason().is_none() => {}
                            Err(_) => break,
                        }
                    }
                });
            }
        });
        addr
    }

    async fn ask(t: &Transports, addr: SocketAddr, n: u8) -> (u8, usize) {
        let mut s = t.connect(addr, Preference::Quic).await.unwrap();
        let id = s.quic_connection().unwrap().stable_id();
        s.write_all(&[n]).await.unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).await.unwrap();
        s.finish().await;
        (b[0], id)
    }

    /// Operations to a device on the local network share one QUIC
    /// connection, each a stream: no handshake each time.
    #[tokio::test]
    async fn operations_share_a_kept_connection() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (_, ta) = transports(da.path());
        let (_, tb) = transports(db.path());
        let addr = echo_server(&tb);
        let (r1, c1) = ask(&ta, addr, 1).await;
        let (r2, c2) = ask(&ta, addr, 10).await;
        let (r3, c3) = ask(&ta, addr, 20).await;
        assert_eq!((r1, r2, r3), (2, 11, 21));
        assert!(c1 == c2 && c2 == c3, "one connection: {c1} {c2} {c3}");
        // Two at once on it.
        let (a, b) = tokio::join!(ask(&ta, addr, 30), ask(&ta, addr, 40));
        assert_eq!((a.0, b.0), (31, 41));
        assert_eq!((a.1, b.1), (c1, c1));
        // Forgotten (an endpoint reopened): a new one.
        ta.forget_connections();
        let (r, c) = ask(&ta, addr, 50).await;
        assert_eq!(r, 51);
        assert_ne!(c, c1);
    }

    /// A device that takes one stream per connection (an earlier build)
    /// never accepts a second: the operation goes on a new connection
    /// instead, within `ACCEPT_WAIT`, and works.
    #[tokio::test]
    async fn a_device_taking_one_stream_per_connection_still_works() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (_, ta) = transports(da.path());
        let (_, tb) = transports(db.path());
        let ep = tb.bind_server(0).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], ep.local_addr().unwrap().port()));
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                tokio::spawn(async move {
                    // The earlier way: the first stream, held open a while.
                    let Ok(conn) = inc.await else { return };
                    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                        return;
                    };
                    let mut b = [0u8; 1];
                    if recv.read_exact(&mut b).await.is_ok() {
                        let _ = send.write_all(&[b[0] + 1]).await;
                        let _ = send.finish();
                    }
                    tokio::time::sleep(Duration::from_secs(10)).await;
                });
            }
        });
        let (r1, c1) = ask(&ta, addr, 1).await;
        let t = Instant::now();
        let (r2, c2) = ask(&ta, addr, 5).await;
        assert_eq!((r1, r2), (2, 6));
        assert_ne!(c1, c2, "a new connection");
        assert!(
            t.elapsed() < ACCEPT_WAIT + Duration::from_secs(2),
            "took {:?}",
            t.elapsed()
        );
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
        let (ep, port, listener) = quic_and_tcp_server(&server).await;
        let acceptor = server.tls_acceptor();
        tokio::spawn(async move {
            loop {
                let s = tokio::select! {
                    Some(inc) = ep.accept() => accept_quic(inc).await,
                    Ok((tcp, addr)) = listener.accept() => accept_tcp(&acceptor, tcp, addr).await,
                };
                if let Ok(mut s) = s {
                    let mut hi = [0u8; 2];
                    if s.read_exact(&mut hi).await.is_ok() {
                        let _ = s.write_all(&s.alpn.clone()).await;
                    }
                    s.finish().await;
                }
            }
        });
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for pref in [Preference::Quic, Preference::Tcp] {
            let mut s = newer.connect(addr, pref).await.unwrap();
            assert_eq!(s.alpn, v(3), "the newest both speak");
            s.write_all(b"hi").await.unwrap();
            let mut back = vec![0u8; 6];
            s.read_exact(&mut back).await.unwrap();
            assert_eq!(back, v(3), "the server agrees");
            let Err(e) = older.connect(addr, pref).await else {
                panic!("{pref:?}: connected without a common version");
            };
            assert!(is_version_mismatch(&e), "{pref:?}: {e:#}");
        }
    }

    /// UDP silently dropped (a firewall): TCP takes over after QUIC's head
    /// start, not after its whole timeout, and QUIC sits out a while for
    /// that address. Where QUIC answers, it wins and the hold ends.
    #[tokio::test]
    async fn quic_and_tcp_race() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (_, ta) = transports(da.path());
        let (_, tb) = transports(db.path());
        // TCP on a port whose UDP goes nowhere (bound, never read). The port
        // must be free for both: a system may give the TCP listener a port
        // number that a UDP socket of this process already holds (macOS).
        let mut bound = None;
        for _ in 0..100 {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            if let Ok(udp) = std::net::UdpSocket::bind(("127.0.0.1", port)) {
                bound = Some((listener, port, udp));
                break;
            }
        }
        let (listener, port, _udp_hole) = bound.expect("a port free for both TCP and UDP");
        let acceptor = tb.tls_acceptor();
        tokio::spawn(async move {
            while let Ok((tcp, addr)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut s) = accept_tcp(&acceptor, tcp, addr).await {
                        let mut b = [0u8; 1];
                        let _ = s.read_exact(&mut b).await;
                    }
                });
            }
        });
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let t = Instant::now();
        let s = ta.connect(addr, Preference::Auto).await.unwrap();
        assert_eq!(s.kind(), Kind::Tcp);
        assert!(t.elapsed() < QUIC_ATTEMPT, "took {:?}", t.elapsed());
        assert!(ta.udp_held(addr), "QUIC sits out a while");
        let t = Instant::now();
        assert_eq!(
            ta.connect(addr, Preference::Auto).await.unwrap().kind(),
            Kind::Tcp
        );
        assert!(t.elapsed() < QUIC_HEAD_START, "no head start while held");

        // A server with both: QUIC wins.
        let ep = tb.bind_server(0).unwrap();
        let both = SocketAddr::from(([127, 0, 0, 1], ep.local_addr().unwrap().port()));
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut s) = accept_quic(inc).await {
                        let mut b = [0u8; 1];
                        let _ = s.read_exact(&mut b).await;
                    }
                });
            }
        });
        let mut s = ta.connect(both, Preference::Auto).await.unwrap();
        assert_eq!(s.kind(), Kind::Quic);
        assert!(!ta.udp_held(both));
        s.write_all(b"x").await.unwrap();
    }

    /// The server's endpoint closed and opened again on the same port
    /// (after sleep): new connections reach it.
    #[tokio::test]
    async fn the_server_opens_again_on_its_port() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (_, ta) = transports(da.path());
        let (_, tb) = transports(db.path());
        let serve = |ep: quinn::Endpoint| {
            tokio::spawn(async move {
                while let Some(inc) = ep.accept().await {
                    tokio::spawn(async move {
                        let mut s = accept_quic(inc).await.unwrap();
                        let mut buf = [0u8; 4];
                        while s.read_exact(&mut buf).await.is_ok() {
                            let _ = s.write_all(&buf).await;
                        }
                    });
                }
            })
        };
        let ep = tb.bind_server(0).unwrap();
        let port = ep.local_addr().unwrap().port();
        serve(ep);
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let echo = async |s: &mut Stream| {
            s.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
        };
        let mut before = ta.connect(addr, Preference::Quic).await.unwrap();
        echo(&mut before).await;

        assert_eq!(tb.close_server(), Some(port));
        let mut again = None;
        for _ in 0..50 {
            match tb.bind_server(port) {
                Ok(ep) => {
                    again = Some(ep);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        serve(again.expect("the port free again"));
        let mut after = ta.connect(addr, Preference::Quic).await.unwrap();
        assert_eq!(after.kind(), Kind::Quic);
        echo(&mut after).await;
    }

    /// Both transports complete a mutually authenticated TLS 1.3
    /// handshake with Ed25519 device keys, and each side sees the other's
    /// device ID.
    #[tokio::test]
    async fn quic_and_tcp_authenticate_both_ways() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, ta) = transports(da.path());
        let (b, tb) = transports(db.path());

        let (ep, port, listener) = quic_and_tcp_server(&tb).await;
        let acceptor = tb.tls_acceptor();
        let a_id = a.id.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let mut s = tokio::select! {
                    Some(inc) = ep.accept() => accept_quic(inc).await.unwrap(),
                    Ok((tcp, addr)) = listener.accept() => accept_tcp(&acceptor, tcp, addr).await.unwrap(),
                };
                assert_eq!(s.peer_id, a_id);
                let mut buf = [0u8; 4];
                s.read_exact(&mut buf).await.unwrap();
                s.write_all(&buf).await.unwrap();
                s.finish().await;
            }
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for (pref, kind) in [(Preference::Quic, Kind::Quic), (Preference::Tcp, Kind::Tcp)] {
            let mut s = ta.connect(addr, pref).await.unwrap();
            assert_eq!(s.kind(), kind);
            assert_eq!(s.peer_id, b.id);
            s.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            s.finish().await;
        }
        server.await.unwrap();
    }
}

#[cfg(test)]
mod reach_tests {
    use super::*;

    #[test]
    fn local_addresses() {
        for a in [
            "10.157.36.238",
            "192.168.40.52",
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
            "70.8.127.76",
            "129.63.7.3",
            "100.128.0.1",
            "2001:db8::1",
            "8.8.8.8",
        ] {
            assert!(!is_local_ip(a.parse().unwrap()), "{a}");
        }
    }
}
