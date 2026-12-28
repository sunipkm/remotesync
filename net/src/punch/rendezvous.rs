//! Both sides at once: straight at each other, or the "birthday" way
//! behind a router that changes ports.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use super::pool::{Pool, Won};
use super::*;

/// Ports the other side tries: all a router may pick from.
const PORTS: std::ops::RangeInclusive<u16> = 1024..=65535;
/// Tries sent together, and how often: about 3000 a second, kind to the
/// routers.
const BURST: usize = 64;
const BURST_EVERY: Duration = Duration::from_millis(21);
/// The most ports one attempt tries: with [`super::POOL`] sockets open on
/// the other side, 99 of 100 attempts meet one by then. Each port tried
/// takes an entry in the router's table of connections, and a small router (a
/// phone sharing its connection) whose table is full lets nothing new through,
/// for any program.
const TRIES: usize = 4500;
/// How often each socket probes the other side's addresses.
const STRAIGHT_EVERY: Duration = Duration::from_millis(150);
/// The side that tried the ports has settled with the other once it heard
/// no probe for this long (longer than [`STRAIGHT_EVERY`]).
const SETTLED: Duration = Duration::from_millis(250);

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
    /// This side carries a punched path on its iroh connection ([`super::path`])
    /// rather than on a QUIC connection of its own. Both sides must say so;
    /// an account server older than this field drops it, and the sides use
    /// their own QUIC.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub iroh: bool,
}

/// A socket for a punch.
pub fn socket() -> Result<UdpSocket> {
    let s = std::net::UdpSocket::bind(("0.0.0.0", 0))?;
    s.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(s)?)
}

fn probe(session: u64) -> Vec<u8> {
    control(PROBE, &session.to_be_bytes())
}

/// The attempt a received packet is a probe of, if it's one.
pub(super) fn probe_session(buf: &mut [u8], n: usize) -> Option<u64> {
    let buf = buf.get_mut(..n)?;
    let len = unscramble(buf)?;
    match parse_control(buf.get(..len)?) {
        Some((PROBE, p)) => Some(u64::from_be_bytes(p.get(..8)?.try_into().ok()?)),
        _ => None,
    }
}

/// Where the next probe of `session` on `sock` comes from.
async fn next_probe(sock: &UdpSocket, session: u64) -> SocketAddr {
    let mut buf = vec![0u8; 2048];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, from)) if probe_session(&mut buf, n) == Some(session) => return from,
            Ok(_) => {}
            // An ICMP error from an earlier probe (Windows), mostly.
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}

/// Tries [`TRIES`] ports of `to`, each once and in random order; one attempt
/// of `pool` at a time.
async fn sweep(pool: &Pool, sock: &UdpSocket, to: std::net::IpAddr, probe: &[u8]) {
    use rand::seq::SliceRandom;
    // Not before their sockets have opened their side.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut ports: Vec<u16> = PORTS.collect();
    ports.shuffle(&mut rand::rng());
    ports.truncate(TRIES);
    let _one = pool.sweeps().await;
    let mut tick = tokio::time::interval(BURST_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for burst in ports.chunks(BURST) {
        tick.tick().await;
        for port in burst {
            let _ = sock.send_to(probe, SocketAddr::new(to, *port)).await;
        }
    }
}

/// Settles on a path with the side behind the hard NAT, after a probe came
/// from `first`: its sockets may all be heard at once, and one heard may
/// just have gone to another attempt. So each is answered, until the other
/// side took one and stopped probing. It answers on that one several times:
/// the address heard from most, the latest of equals.
async fn settle(
    sock: &UdpSocket,
    first: SocketAddr,
    probe: &[u8],
    deadline: Instant,
) -> SocketAddr {
    let Some(session) = probe_session(&mut probe.to_vec(), probe.len()) else {
        return first;
    };
    let mut heard: Vec<(SocketAddr, u32)> = vec![(first, 1)];
    let _ = sock.send_to(probe, first).await;
    let mut buf = vec![0u8; 2048];
    loop {
        let until = deadline.min(Instant::now() + SETTLED);
        // Looked at first: what isn't a probe is the connection's already.
        match tokio::time::timeout_at(until, sock.peek_from(&mut buf)).await {
            Err(_) => break,
            Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(5)).await,
            Ok(Ok((n, from))) => {
                let Some(of) = probe_session(&mut buf, n) else {
                    break;
                };
                let _ = sock.try_recv_from(&mut buf);
                if of != session || from.ip() != first.ip() {
                    continue;
                }
                let _ = sock.send_to(probe, from).await;
                // The latest last.
                let times = match heard.iter().position(|h| h.0 == from) {
                    Some(i) => heard.remove(i).1 + 1,
                    None => 1,
                };
                heard.push((from, times));
            }
        }
    }
    heard.into_iter().max_by_key(|h| h.1).map_or(first, |h| h.0)
}

/// Punches through to the other side: `own` is this side's socket (the one
/// `mine` gives the addresses of), `theirs` the other's offer. Behind a
/// hard NAT, with the other side's easy, the sockets of `pool` take part
/// too. The socket a probe got through on, and where it came from,
/// once one does.
pub async fn punch(
    own: UdpSocket,
    pool: &Pool,
    mine: &Offer,
    theirs: &Offer,
    within: Duration,
) -> Result<Won> {
    let session = mine.session;
    let deadline = Instant::now() + within;
    let own = Arc::new(own);
    let mut lease = if mine.hard && !theirs.hard {
        Some(pool.join(session)?)
    } else {
        None
    };
    let tries = theirs.hard && !mine.hard;
    let p = probe(session);
    // Sending: every socket at their addresses; if they're hard and this
    // side isn't, also at the ports of their public address.
    let shared = lease.is_some().then_some(pool);
    let straight = async {
        loop {
            let shared = shared.map(Pool::sockets).unwrap_or_default();
            for s in std::iter::once(&own).chain(&shared) {
                for t in &theirs.addrs {
                    let _ = s.send_to(&p, *t).await;
                }
            }
            drop(shared);
            tokio::time::sleep(STRAIGHT_EVERY).await;
        }
    };
    let sweeping = async {
        if let (true, Some(public)) = (tries, theirs.addrs.first()) {
            sweep(pool, &own, public.ip(), &p).await;
        }
        std::future::pending::<()>().await;
    };
    let from_pool = async {
        match lease.as_mut() {
            Some(l) => (&mut l.won).await.ok(),
            None => None,
        }
    };
    // Receiving: the first probe on any socket.
    let (won, mut from) = tokio::time::timeout_at(deadline, async {
        tokio::select! {
            from = next_probe(&own, session) => (own.clone(), from),
            Some(won) = from_pool => won,
            () = straight => (own.clone(), SocketAddr::from(([0, 0, 0, 0], 0))),
            () = sweeping => (own.clone(), SocketAddr::from(([0, 0, 0, 0], 0))),
        }
    })
    .await
    .map_err(|_| anyhow!("no path through (punching timed out)"))?;
    if tries {
        from = settle(&won, from, &p, deadline).await;
    }
    // Answer, so the other side finds it too (theirs may not have reached
    // this one's router yet).
    for _ in 0..3 {
        let _ = won.send_to(&p, from).await;
    }
    Ok((won, from))
}
