//! Punched paths of an iroh connection: a custom transport of iroh over the
//! sockets that punches won, scrambled as on our own QUIC connections.
//!
//! The transport is registered once, when the endpoint is built, and each
//! punch that succeeds adds its socket ([`Punched::add`]), with the other
//! device's address. That address, as a custom address of iroh ([`addr`]),
//! becomes a path of the connection to the device. A socket that hears
//! nothing for [`SILENT`] is let go: its router has forgotten the mapping,
//! and a new punch makes another. One whose connection fell back to the
//! relay is lost before that ([`Punched::lose`]): it stays, in case it
//! answers again, until a new punch replaces it.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use iroh::endpoint::transports::{
    CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit,
};
use iroh_base::CustomAddr;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;

use super::wire::{decode_addr, encode_addr, parse_control};
use super::{scramble, unscramble};
use crate::Locked;

/// The custom transport's ID in iroh's addresses ("RLPU").
pub const PUNCHED_ID: u64 = 0x524c_5055;

/// A socket that hears nothing for this long is let go.
pub const SILENT: Duration = Duration::from_secs(60);

/// A socket added this recently counts as working before its first packet.
const FRESH: Duration = Duration::from_secs(10);

/// The custom address of a punched path to `a`, the other device's address.
pub fn addr(a: SocketAddr) -> CustomAddr {
    CustomAddr::from_parts(PUNCHED_ID, &encode_addr(a))
}

/// The address a punched path's custom address stands for.
pub fn socket_addr(c: &CustomAddr) -> Option<SocketAddr> {
    if c.id() != PUNCHED_ID {
        return None;
    }
    decode_addr(c.data())
}

/// A socket a punch won, and the other device's address it met.
#[derive(Debug)]
struct Entry {
    sock: Arc<UdpSocket>,
    to: SocketAddr,
    added: Instant,
    /// When something last came from the other device, if anything has.
    heard: Option<Instant>,
    /// The connection left it for the relay (see [`Punched::lose`]).
    lost: bool,
}

impl Entry {
    /// Heard from lately, or added lately (waiting for its first packet).
    fn alive(&self) -> bool {
        self.silence() < SILENT
    }

    /// How long nothing has come from it.
    fn silence(&self) -> Duration {
        self.heard.unwrap_or(self.added).elapsed()
    }

    /// Whether it was added only now, its first packet perhaps on the way.
    fn just_added(&self) -> bool {
        self.added.elapsed() < FRESH
    }

    /// Heard from lately, and not lost since.
    fn answers(&self) -> bool {
        !self.lost && self.heard.is_some_and(|t| t.elapsed() < SILENT)
    }
}

#[derive(Debug, Default)]
struct Inner {
    entries: Mutex<Vec<Entry>>,
    /// The receiver's waker, to wake when a socket is added.
    waker: Mutex<Option<Waker>>,
}

/// The punched transport, shared by iroh's sender and receiver and by
/// whoever adds sockets.
#[derive(Debug, Clone)]
pub struct Punched {
    inner: Arc<Inner>,
    addrs: n0_watcher::Watchable<Vec<CustomAddr>>,
}

impl Default for Punched {
    fn default() -> Self {
        Punched {
            inner: Arc::default(),
            addrs: n0_watcher::Watchable::new(Vec::new()),
        }
    }
}

impl Punched {
    /// Adds the socket a punch won to `to`, in place of any earlier one to
    /// the same address.
    pub fn add(&self, sock: Arc<UdpSocket>, to: SocketAddr) {
        {
            let mut entries = self.inner.entries.locked();
            entries.retain(|e| e.to != to);
            entries.push(Entry {
                sock,
                to,
                added: Instant::now(),
                heard: None,
                lost: false,
            });
            log::info!(
                "punched path to {to}: socket added ({} held)",
                entries.len()
            );
        }
        if let Some(w) = self.inner.waker.locked().take() {
            w.wake();
        }
    }

    /// Lets the socket to `to` go: a newer punch to the same device
    /// replaced it.
    pub fn remove(&self, to: SocketAddr) {
        self.inner.entries.locked().retain(|e| e.to != to);
    }

    /// The connection doesn't run over the socket to `to`, but over the
    /// relay: the path no longer counts as working once it has been silent
    /// for `silent`, less than [`SILENT`], and a new punch may replace it.
    /// (A path in use is pinged every few seconds.) One added only now
    /// is spared, as its first packet may be on the way; this also keeps a
    /// path that fails as soon as it forms from being punched over and over.
    pub fn lose(&self, to: SocketAddr, silent: Duration) {
        for e in self.inner.entries.locked().iter_mut() {
            if e.to == to && !e.just_added() && e.silence() >= silent {
                e.lost = true;
            }
        }
    }

    /// The connection runs over the socket to `to` (again).
    pub fn regain(&self, to: SocketAddr) {
        for e in self.inner.entries.locked().iter_mut() {
            if e.to == to {
                e.lost = false;
            }
        }
    }

    /// Whether a socket to `to` is held, and has heard from it lately (not
    /// only been added), without being lost since.
    pub fn has(&self, to: SocketAddr) -> bool {
        self.inner
            .entries
            .locked()
            .iter()
            .any(|e| e.to == to && e.answers())
    }

    /// Whether a socket to `to` has heard from it lately, or was added only
    /// now (its first packet on the way): no new punch is needed.
    pub fn fresh(&self, to: SocketAddr) -> bool {
        self.inner
            .entries
            .locked()
            .iter()
            .any(|e| e.to == to && (e.answers() || e.just_added()))
    }

    /// The socket to `to`, if one is held.
    fn socket_to(&self, to: SocketAddr) -> Option<Arc<UdpSocket>> {
        self.inner
            .entries
            .locked()
            .iter()
            .find(|e| e.to == to)
            .map(|e| e.sock.clone())
    }
}

impl CustomTransport for Punched {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

#[derive(Debug)]
struct Sender(Punched);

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
        let to = socket_addr(dst).ok_or_else(|| io::Error::other("not a punched address"))?;
        let Some(sock) = self.0.socket_to(to) else {
            // Let go (silent too long): lost, as on a path that is gone.
            return Poll::Ready(Ok(()));
        };
        let size = transmit
            .segment_size
            .unwrap_or(transmit.contents.len())
            .max(1);
        for (i, segment) in transmit.contents.chunks(size).enumerate() {
            let packet = scramble(segment);
            if i == 0 {
                match sock.poll_send_to(cx, &packet, to) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(r) => {
                        r?;
                    }
                }
            } else if sock.try_send_to(&packet, to).is_err() {
                // The rest is lost, as on a full queue: QUIC sends it again.
                break;
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl CustomEndpoint for Punched {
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
        *self.inner.waker.locked() = Some(cx.waker().clone());
        let mut slots = bufs
            .iter_mut()
            .zip(metas.iter_mut())
            .zip(infos.iter_mut())
            .peekable();
        let mut n = 0;
        let mut entries = self.inner.entries.locked();
        entries.retain(|e| {
            let alive = e.alive();
            if !alive {
                log::info!(
                    "punched path to {}: nothing heard for {} s, let go",
                    e.to,
                    SILENT.as_secs()
                );
            }
            alive
        });
        for entry in entries.iter_mut() {
            // This socket's datagrams while there is room; each socket that
            // has none waits for its next (its waker is the task's).
            while let Some(((buf, meta), info)) = slots.peek_mut() {
                let b: &mut [u8] = &mut buf[..];
                let got = {
                    let mut rb = ReadBuf::new(&mut *b);
                    match entry.sock.poll_recv_from(cx, &mut rb) {
                        Poll::Ready(Ok(from)) => Some((from, rb.filled().len())),
                        Poll::Pending | Poll::Ready(Err(_)) => None,
                    }
                };
                let Some((from, filled)) = got else { break };
                let Some(body) = b.get_mut(..filled) else {
                    continue;
                };
                let Some(len) = unscramble(body) else {
                    continue;
                };
                // Late probes of the punch itself.
                if body.get(..len).and_then(parse_control).is_some() {
                    continue;
                }
                if entry.heard.is_none() {
                    log::info!("punched path to {}: first packet, from {from}", entry.to);
                }
                entry.heard = Some(Instant::now());
                let mut m = noq_udp::RecvMeta::default();
                m.addr = from;
                m.len = len;
                m.stride = len;
                **meta = m;
                **info = RecvInfo::new(addr(from), None);
                n += 1;
                slots.next();
            }
        }
        if n == 0 {
            return Poll::Pending;
        }
        Poll::Ready(Ok(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path whose connection fell back to the relay makes room for a new
    /// punch at once, though it was heard from only now, and is kept until
    /// the new one replaces it; one added only now is spared.
    #[tokio::test]
    async fn a_lost_path_needs_a_new_punch() {
        let p = Punched::default();
        let sock = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let to: SocketAddr = "192.0.2.1:4000".parse().unwrap();
        p.add(sock().await, to);
        let heard = |ago: Duration| {
            let mut entries = p.inner.entries.locked();
            entries[0].added = Instant::now().checked_sub(ago).unwrap();
            entries[0].heard = Some(Instant::now());
        };
        heard(Duration::ZERO);
        p.lose(to, Duration::ZERO);
        assert!(p.has(to), "added only now");

        heard(FRESH);
        assert!(p.has(to) && p.fresh(to));
        p.lose(to, Duration::from_secs(6));
        assert!(p.has(to), "heard from only now: another connection's");
        p.lose(to, Duration::ZERO);
        assert!(!p.has(to) && !p.fresh(to), "lost");
        assert!(p.socket_to(to).is_some(), "kept meanwhile");
        p.regain(to);
        assert!(p.has(to), "in use again");

        p.lose(to, Duration::ZERO);
        p.add(sock().await, to);
        assert!(p.fresh(to), "replaced by a new punch");
    }
}
