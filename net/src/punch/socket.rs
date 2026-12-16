//! QUIC over the punched socket: quinn's UDP socket, scrambled.

use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use quinn::udp::{RecvMeta, Transmit};
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;

use super::*;

/// A UDP socket for quinn that scrambles every packet it sends and
/// unscrambles what it receives, dropping our leftover control messages
/// (late probes) on the way.
pub struct ObfsSocket {
    io: Arc<UdpSocket>,
}

impl fmt::Debug for ObfsSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObfsSocket")
            .field("local", &self.io.local_addr().ok())
            .finish()
    }
}

impl ObfsSocket {
    pub fn new(sock: UdpSocket) -> Arc<ObfsSocket> {
        // Room for fast transfers (see `transport::udp_socket`).
        let r = socket2::SockRef::from(&sock);
        for n in [8 << 20, 4 << 20, 2 << 20, 1 << 20] {
            if r.set_recv_buffer_size(n).is_ok() {
                break;
            }
        }
        for n in [8 << 20, 4 << 20, 2 << 20, 1 << 20] {
            if r.set_send_buffer_size(n).is_ok() {
                break;
            }
        }
        Arc::new(ObfsSocket { io: Arc::new(sock) })
    }
}

struct Writable {
    io: Arc<UdpSocket>,
    fut: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl fmt::Debug for Writable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Writable")
    }
}

impl quinn::UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let fut = this.fut.get_or_insert_with(|| {
            let io = this.io.clone();
            Box::pin(async move { io.writable().await })
        });
        let r = fut.as_mut().poll(cx);
        if r.is_ready() {
            this.fut = None;
        }
        r
    }
}

impl quinn::AsyncUdpSocket for ObfsSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        Box::pin(Writable {
            io: self.io.clone(),
            fut: None,
        })
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        // One datagram per transmit (no GSO: see max_transmit_segments).
        let packet = scramble(t.contents);
        self.io.try_send_to(&packet, t.destination).map(|_| ())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let (Some(buf), Some(m)) = (bufs.first_mut(), meta.first_mut()) else {
            return Poll::Ready(Ok(0));
        };
        loop {
            let mut rb = ReadBuf::new(buf);
            let from = ready!(self.io.poll_recv_from(cx, &mut rb))?;
            let n = rb.filled().len();
            let Some(len) = unscramble(&mut buf[..n]) else {
                continue;
            };
            if parse_control(&buf[..len]).is_some() {
                continue;
            }
            *m = RecvMeta {
                addr: from,
                len,
                stride: len,
                ecn: None,
                dst_ip: None,
            };
            return Poll::Ready(Ok(1));
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn may_fragment(&self) -> bool {
        // Scrambling adds 4 bytes: keep packets under the path's limit.
        true
    }
}
