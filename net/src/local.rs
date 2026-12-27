//! The local path of an iroh connection: a custom transport of iroh on a UDP
//! socket of RemoteSync's own, with buffers of 8 MB (iroh's own sockets
//! cannot be sized, and fast local links overflow the operating systems'
//! defaults).
//!
//! The other device's local addresses come from mDNS, which announces the
//! port of this socket beside the device's addresses. Each becomes a custom
//! address of iroh ([`addr`]), which iroh opens as a path of the connection
//! to that device, and the path selector of [`crate::remote`] prefers it to
//! every other path while it answers.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::task::{Context, Poll};

use iroh::endpoint::transports::{
    CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit,
};
use iroh_base::CustomAddr;
use tokio::io::ReadBuf;

/// The custom transport's ID in iroh's addresses ("RLLA").
pub const LOCAL_ID: u64 = 0x524c_4c41;

/// The custom address of a local path to `a`: its IPv4 address and port.
pub fn addr(a: SocketAddrV4) -> CustomAddr {
    let mut data = a.ip().octets().to_vec();
    data.extend(a.port().to_be_bytes());
    CustomAddr::from_parts(LOCAL_ID, &data)
}

/// The socket address a local path's custom address stands for.
pub fn socket_addr(c: &CustomAddr) -> Option<SocketAddrV4> {
    if c.id() != LOCAL_ID {
        return None;
    }
    let [a, b, c, d, p0, p1] = <[u8; 6]>::try_from(c.data()).ok()?;
    Some(SocketAddrV4::new(
        Ipv4Addr::new(a, b, c, d),
        u16::from_be_bytes([p0, p1]),
    ))
}

/// The local transport: its socket, shared by iroh's sender and receiver.
#[derive(Debug, Clone)]
pub struct Local {
    sock: Arc<tokio::net::UdpSocket>,
    addrs: n0_watcher::Watchable<Vec<CustomAddr>>,
    /// Tests: drops everything both ways, as a path that stopped answering.
    #[cfg(test)]
    pub(crate) blocked: Arc<std::sync::atomic::AtomicBool>,
}

impl Local {
    /// Binds the socket on `port` (0: any), on loopback only for tests.
    pub fn bind(port: u16, loopback: bool) -> anyhow::Result<Local> {
        let ip = if loopback {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let std = crate::transport::udp_socket(SocketAddr::from((ip, port)))?;
        std.set_nonblocking(true)?;
        let sock = tokio::net::UdpSocket::from_std(std)?;
        let bound = match sock.local_addr()? {
            SocketAddr::V4(a) => a,
            SocketAddr::V6(_) => anyhow::bail!("the socket of the local path is not IPv4"),
        };
        log::info!("local path: UDP {}", bound.port());
        Ok(Local {
            sock: Arc::new(sock),
            addrs: n0_watcher::Watchable::new(vec![addr(bound)]),
            #[cfg(test)]
            blocked: Arc::default(),
        })
    }

    /// The UDP port the socket is bound to, which mDNS announces.
    pub fn port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    #[cfg(test)]
    fn is_blocked(&self) -> bool {
        self.blocked.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(not(test))]
    fn is_blocked(&self) -> bool {
        false
    }
}

impl CustomTransport for Local {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

#[derive(Debug)]
struct Sender(Local);

impl CustomSender for Sender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        socket_addr(addr).is_some()
    }

    fn poll_send(
        &self,
        cx: &mut Context,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let to = socket_addr(dst).ok_or_else(|| io::Error::other("not a local address"))?;
        if self.0.is_blocked() {
            return Poll::Ready(Ok(()));
        }
        let size = transmit
            .segment_size
            .unwrap_or(transmit.contents.len())
            .max(1);
        for (i, segment) in transmit.contents.chunks(size).enumerate() {
            if i == 0 {
                match self.0.sock.poll_send_to(cx, segment, to.into()) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(r) => {
                        r?;
                    }
                }
            } else if self.0.sock.try_send_to(segment, to.into()).is_err() {
                // The rest is lost, as on a full queue: QUIC sends it again.
                break;
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl CustomEndpoint for Local {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.addrs.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(Sender(self.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut n = 0;
        for ((buf, meta), info) in bufs.iter_mut().zip(metas.iter_mut()).zip(infos.iter_mut()) {
            // The first datagram is waited for; the others only taken if
            // they are there already.
            let (from, len) = if n == 0 {
                let mut rb = ReadBuf::new(buf);
                match self.sock.poll_recv_from(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(from)) => (from, rb.filled().len()),
                }
            } else {
                match self.sock.try_recv_from(buf) {
                    Ok((len, from)) => (from, len),
                    Err(_) => break,
                }
            };
            let SocketAddr::V4(v4) = from else {
                // Not ours: the socket is IPv4.
                break;
            };
            if self.is_blocked() {
                break;
            }
            let mut m = noq_udp::RecvMeta::default();
            m.addr = from;
            m.len = len;
            m.stride = len;
            *meta = m;
            *info = RecvInfo::new(addr(v4), None);
            n += 1;
        }
        if n == 0 {
            // Dropped (tests) or not IPv4: look again.
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(Ok(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_round_trip() {
        let a: SocketAddrV4 = "192.168.1.20:47001".parse().unwrap();
        assert_eq!(socket_addr(&addr(a)), Some(a));
        assert_eq!(socket_addr(&CustomAddr::from_parts(7, &[0; 6])), None);
        assert_eq!(
            socket_addr(&CustomAddr::from_parts(LOCAL_ID, &[0; 5])),
            None
        );
    }
}
