//! Direct paths of our own, where iroh's can't form.
//!
//! iroh finds and holds direct paths with QUIC itself (address discovery,
//! hole punching), and some networks drop QUIC on every port (a campus
//! network, here) while letting other UDP through. Others change the
//! public port for every destination ("hard" NATs), which ordinary
//! punching can't guess. So besides iroh:
//!
//! - Every packet is **scrambled** ([`scramble`]): a random 4-byte prefix,
//!   then the first bytes masked with a keyed hash of it. Nothing on the
//!   wire looks like QUIC. (Security is QUIC's own TLS, with pinned device
//!   certificates, as on the LAN; this only hides the packets' shape.)
//! - Each device learns its public address, and whether its router keeps
//!   one public port for every destination, from the account server's
//!   small responder on two UDP ports ([`nat_info`], [`serve_whoami`]).
//! - The two devices swap offers through the account server and punch at
//!   once ([`punch`]): both straight at each other when both routers keep
//!   their ports; when one changes them, the "birthday" way: that side
//!   opens [`MANY`] sockets towards the other, and the other sends to
//!   random ports at its address until one of them meets.
//! - The winning socket then carries our own QUIC ([`ObfsSocket`]), the
//!   same stack as on the LAN.

use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use quinn::udp::{RecvMeta, Transmit};
use serde::{Deserialize, Serialize};
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// Masks the scrambled packets (not a secret: it only hides their shape).
const KEY: [u8; 32] = *b"remotesync punch scramble key v1";
/// Bytes of each packet masked (QUIC's identifying header is within).
const MASKED: usize = 32;
/// Our control messages start with this (after unscrambling).
const MAGIC: &[u8; 4] = b"RSP\x01";
const WHOAMI: u8 = 1;
const YOU_ARE: u8 = 2;
const PROBE: u8 = 3;

/// Sockets the side behind a hard NAT opens (see [`punch`]).
pub const MANY: usize = 256;
/// Random ports the other side sends to per round.
const SPRAY: usize = 2048;

/// `body` scrambled: 4 random bytes, then `body` with its first bytes
/// masked by a keyed hash of them.
pub fn scramble(body: &[u8]) -> Vec<u8> {
    let nonce: [u8; 4] = rand::random();
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(body);
    mask(&nonce, &mut out[4..]);
    out
}

/// Undoes [`scramble`] in place; the body's length (it now starts at 0).
pub fn unscramble(buf: &mut [u8]) -> Option<usize> {
    if buf.len() < 5 {
        return None;
    }
    let nonce: [u8; 4] = buf[..4].try_into().ok()?;
    buf.copy_within(4.., 0);
    let len = buf.len() - 4;
    mask(&nonce, &mut buf[..len]);
    Some(len)
}

fn mask(nonce: &[u8; 4], body: &mut [u8]) {
    let m = blake3::keyed_hash(&KEY, nonce);
    for (b, k) in body.iter_mut().zip(m.as_bytes().iter()).take(MASKED) {
        *b ^= k;
    }
}

fn control(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    scramble(&v)
}

/// A control message: its kind and payload, if `body` is one.
fn parse_control(body: &[u8]) -> Option<(u8, &[u8])> {
    let rest = body.strip_prefix(MAGIC)?;
    Some((*rest.first()?, &rest[1..]))
}

fn encode_addr(a: SocketAddr) -> Vec<u8> {
    let mut v = Vec::new();
    match a.ip() {
        IpAddr::V4(ip) => {
            v.push(4);
            v.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            v.push(6);
            v.extend_from_slice(&ip.octets());
        }
    }
    v.extend_from_slice(&a.port().to_be_bytes());
    v
}

fn decode_addr(b: &[u8]) -> Option<SocketAddr> {
    let (ip, rest): (IpAddr, &[u8]) = match *b.first()? {
        4 => (<[u8; 4]>::try_from(b.get(1..5)?).ok()?.into(), &b[5..]),
        6 => (<[u8; 16]>::try_from(b.get(1..17)?).ok()?.into(), &b[17..]),
        _ => return None,
    };
    let port = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    Some(SocketAddr::new(ip, port))
}

// ───────────────────────────── address discovery ─────────────────────────────

/// The account server's side: answers each "who am I" with the address it
/// came from. The answer is smaller than the question (padded), so the
/// responder can't be used to amplify traffic.
pub async fn serve_whoami(sock: UdpSocket) -> Result<()> {
    let mut buf = vec![0u8; 2048];
    loop {
        let (n, from) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                // ICMP errors from earlier answers surface here (Windows).
                log::debug!("whoami: {e}");
                continue;
            }
        };
        if n < 64 {
            continue;
        }
        let Some(len) = unscramble(&mut buf[..n]) else {
            continue;
        };
        if let Some((WHOAMI, payload)) = parse_control(&buf[..len])
            && let Some(txid) = payload.get(..8)
        {
            let mut p = txid.to_vec();
            p.extend(encode_addr(from));
            let _ = sock.send_to(&control(YOU_ARE, &p), from).await;
        }
    }
}

/// This socket's public address as `server` sees it.
pub async fn whoami(sock: &UdpSocket, server: SocketAddr) -> Result<SocketAddr> {
    let txid: [u8; 8] = rand::random();
    let mut q = txid.to_vec();
    q.resize(56, 0);
    let q = control(WHOAMI, &q);
    let mut buf = vec![0u8; 2048];
    for _ in 0..3 {
        sock.send_to(&q, server).await?;
        let deadline = Instant::now() + Duration::from_millis(400);
        while let Ok(r) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            let Ok((n, from)) = r else { continue };
            if from != server {
                continue;
            }
            let Some(len) = unscramble(&mut buf[..n]) else {
                continue;
            };
            if let Some((YOU_ARE, p)) = parse_control(&buf[..len])
                && p.get(..8) == Some(&txid[..])
                && let Some(a) = decode_addr(&p[8..])
            {
                return Ok(a);
            }
        }
    }
    bail!("no answer from {server}")
}

/// What a device's router does with its UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatInfo {
    /// This socket's public address (as the first server port saw it).
    pub public: SocketAddr,
    /// The router uses another public port for each destination (a
    /// "hard" NAT): punching needs the birthday way.
    pub hard: bool,
}

/// Asks the server's responders (two ports, ideally) from `sock`.
pub async fn nat_info(sock: &UdpSocket, servers: &[SocketAddr]) -> Result<NatInfo> {
    let first = *servers
        .first()
        .ok_or_else(|| anyhow!("no address responder"))?;
    let public = whoami(sock, first).await?;
    let hard = match servers.get(1) {
        Some(&second) => whoami(sock, second).await.is_ok_and(|a| a != public),
        None => false,
    };
    Ok(NatInfo { public, hard })
}

/// The address this host would use towards `to` (no packet is sent).
pub fn local_ip_towards(to: SocketAddr) -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(to).ok()?;
    Some(s.local_addr().ok()?.ip())
}

// ─────────────────────────────────── punching ───────────────────────────────────

/// One side's half of a punch, swapped through the account server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Names this attempt (the asker picks it; the answer repeats it).
    pub session: u64,
    /// Where to send to: the public address first, then local ones.
    pub addrs: Vec<SocketAddr>,
    /// Behind a hard NAT (see [`NatInfo::hard`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hard: bool,
}

/// Binds the sockets for a punch: one, or [`MANY`] behind a hard NAT.
pub fn sockets(hard: bool) -> Result<Vec<UdpSocket>> {
    let n = if hard { MANY } else { 1 };
    (0..n)
        .map(|_| {
            let s = std::net::UdpSocket::bind(("0.0.0.0", 0))?;
            s.set_nonblocking(true)?;
            Ok(UdpSocket::from_std(s)?)
        })
        .collect()
}

fn probe(session: u64) -> Vec<u8> {
    control(PROBE, &session.to_be_bytes())
}

fn is_probe(buf: &mut [u8], n: usize, session: u64) -> bool {
    let Some(len) = unscramble(&mut buf[..n]) else {
        return false;
    };
    matches!(parse_control(&buf[..len]), Some((PROBE, p)) if p.get(..8) == Some(&session.to_be_bytes()[..]))
}

/// Punches through to the other side: `socks` are this side's (one, or
/// [`MANY`] if `mine.hard`), `theirs` the other's offer. The socket a
/// probe got through on, and where it came from, once one does.
pub async fn punch(
    socks: Vec<UdpSocket>,
    mine: &Offer,
    theirs: &Offer,
    within: Duration,
) -> Result<(UdpSocket, SocketAddr)> {
    let session = mine.session;
    let deadline = Instant::now() + within;
    let socks: Vec<Arc<UdpSocket>> = socks.into_iter().map(Arc::new).collect();
    // Sending: every socket at their addresses; if they're hard and this
    // side isn't, also at random ports of their public address.
    let spray = theirs.hard && !mine.hard;
    let sender = {
        let socks = socks.clone();
        let targets = theirs.addrs.clone();
        tokio::spawn(async move {
            let p = probe(session);
            let mut round = 0u32;
            loop {
                for s in &socks {
                    for t in &targets {
                        let _ = s.send_to(&p, *t).await;
                    }
                }
                if spray
                    && round.is_multiple_of(4)
                    && let Some(public) = targets.first()
                {
                    // Not before their sockets have opened their side.
                    if round == 0 {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    let s = &socks[0];
                    let ports: Vec<usize> =
                        rand::seq::index::sample(&mut rand::rng(), 64511, SPRAY).into_vec();
                    for (i, port) in ports.into_iter().enumerate() {
                        let to = SocketAddr::new(public.ip(), 1024 + port as u16);
                        let _ = s.send_to(&p, to).await;
                        // About 3000 a second: kind to the routers.
                        if i % 64 == 63 {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
                round += 1;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
    };
    // Receiving: the first probe on any socket.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(usize, SocketAddr)>(4);
    let mut readers = Vec::new();
    for (i, s) in socks.iter().enumerate() {
        let s = s.clone();
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let Ok((n, from)) = s.recv_from(&mut buf).await else {
                    continue;
                };
                if is_probe(&mut buf, n, session) {
                    let _ = tx.send((i, from)).await;
                    return;
                }
            }
        }));
    }
    drop(tx);
    let got = tokio::time::timeout_at(deadline, rx.recv()).await;
    sender.abort();
    let _ = sender.await;
    for r in &readers {
        r.abort();
    }
    let Ok(Some((i, from))) = got else {
        bail!("no path through (punching timed out)");
    };
    for r in readers {
        let _ = r.await;
    }
    let mut socks = socks;
    let won = socks.swap_remove(i);
    drop(socks);
    let won = Arc::try_unwrap(won).map_err(|_| anyhow!("socket still in use"))?;
    // Answer, so the other side finds it too (theirs may not have reached
    // this one's router yet).
    let p = probe(session);
    for _ in 0..3 {
        let _ = won.send_to(&p, from).await;
    }
    Ok((won, from))
}

// ─────────────────────────────── QUIC over it ───────────────────────────────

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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn scrambling_round_trips_and_hides_quic() {
        let initial: Vec<u8> = [0xC3, 0, 0, 0, 1, 8]
            .iter()
            .copied()
            .chain(std::iter::repeat_n(7, 1194))
            .collect();
        let s = scramble(&initial);
        assert_eq!(s.len(), initial.len() + 4);
        assert_ne!(&s[4..10], &initial[..6], "the header is masked");
        let mut back = s.clone();
        let n = unscramble(&mut back).unwrap();
        assert_eq!(&back[..n], &initial[..]);
        // Two scramblings of the same packet differ.
        assert_ne!(scramble(&initial)[..10], s[..10]);
    }

    #[tokio::test]
    async fn whoami_answers_with_the_source() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        tokio::spawn(serve_whoami(server));
        let me = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(whoami(&me, at).await.unwrap(), me.local_addr().unwrap());
        let info = nat_info(&me, &[at, at]).await.unwrap();
        assert!(!info.hard);
    }

    #[tokio::test]
    async fn two_sides_punch_through() {
        let a = sockets(false).unwrap();
        let b = sockets(false).unwrap();
        let addr = |s: &[UdpSocket]| {
            let p = s[0].local_addr().unwrap().port();
            vec![SocketAddr::from(([127, 0, 0, 1], p))]
        };
        let oa = Offer {
            session: 7,
            addrs: addr(&a),
            hard: false,
        };
        let ob = Offer {
            session: 7,
            addrs: addr(&b),
            hard: false,
        };
        let (ra, rb) = tokio::join!(
            punch(a, &oa, &ob, Duration::from_secs(3)),
            punch(b, &ob, &oa, Duration::from_secs(3))
        );
        let (_, a_to) = ra.unwrap();
        let (_, b_to) = rb.unwrap();
        assert_eq!(a_to, ob.addrs[0]);
        assert_eq!(b_to, oa.addrs[0]);
    }

    /// The birthday way, on one host: the "hard" side's many sockets
    /// against the other's random ports, until one meets.
    #[tokio::test]
    async fn the_birthday_way_meets() {
        let hard = sockets(true).unwrap();
        let easy = sockets(false).unwrap();
        let easy_at = SocketAddr::from(([127, 0, 0, 1], easy[0].local_addr().unwrap().port()));
        let oh = Offer {
            session: 9,
            // Its public address (here, loopback): the easy side sprays
            // random ports there, and meets one of the many sockets.
            addrs: vec![SocketAddr::from(([127, 0, 0, 1], 9))],
            hard: true,
        };
        let oe = Offer {
            session: 9,
            addrs: vec![easy_at],
            hard: false,
        };
        let (rh, re) = tokio::join!(
            punch(hard, &oh, &oe, Duration::from_secs(10)),
            punch(easy, &oe, &oh, Duration::from_secs(10))
        );
        let (_, h_to) = rh.unwrap();
        assert_eq!(h_to, easy_at);
        re.unwrap();
    }

    /// QUIC runs over the scrambled sockets.
    #[tokio::test]
    async fn quic_over_scrambled_sockets() {
        use crate::identity::Identity;
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = Identity::load_or_create(da.path()).unwrap();
        let b = Identity::load_or_create(db.path()).unwrap();
        let alpns = [b"test/1".to_vec()];
        let ta = crate::transport::Transports::new(
            a.server_config(&alpns).unwrap(),
            a.client_config(&alpns).unwrap(),
        )
        .unwrap();
        let tb = crate::transport::Transports::new(
            b.server_config(&alpns).unwrap(),
            b.client_config(&alpns).unwrap(),
        )
        .unwrap();
        let sa = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sb = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_at = sb.local_addr().unwrap();
        let server = tb.punched_endpoint(sb, true).unwrap();
        let client = ta.punched_endpoint(sa, false).unwrap();
        let b_id = b.id.clone();
        let accept = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mut buf = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut send, &buf)
                .await
                .unwrap();
            send.finish().unwrap();
            conn.closed().await;
        });
        let conn = client
            .connect(b_at, crate::identity::SERVER_NAME)
            .unwrap()
            .await
            .unwrap();
        let mut s = crate::transport::Stream::shared(&conn, b_at).await.unwrap();
        assert_eq!(s.peer_id, b_id);
        tokio::io::AsyncWriteExt::write_all(&mut s, b"ping")
            .await
            .unwrap();
        let mut buf = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut s, &mut buf)
            .await
            .unwrap();
        assert_eq!(&buf, b"ping");
        conn.close(0u32.into(), b"done");
        accept.await.unwrap();
    }
}
