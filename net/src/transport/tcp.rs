//! TCP+TLS connections, and the sockets' settings.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use rustls::pki_types::CertificateDer;
use tokio::net::TcpStream;

use super::{Inner, Stream};
use crate::identity;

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
