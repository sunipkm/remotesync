//! Both sides at once: straight at each other, or the "birthday" way
//! behind a router that changes ports.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use super::*;

/// Sockets the side behind a hard NAT opens (see [`punch`]).
pub const MANY: usize = 256;
/// Random ports the other side sends to per round.
const SPRAY: usize = 2048;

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
