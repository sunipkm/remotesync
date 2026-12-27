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

mod class;
mod datagrams;
mod path;
mod tcp;

pub use class::Class;
pub(crate) use class::Meter;
pub use datagrams::Datagrams;
pub(crate) use path::iroh_path;
pub use path::{Kind, Path, PathWatch, Reach, is_local_ip};
pub(crate) use tcp::udp_socket;
pub use tcp::{Transports, accept_tcp};

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use path::reach_of;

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

#[cfg(test)]
mod tests;
