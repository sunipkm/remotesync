//! Address discovery: the server's responder, and a device learning its
//! public address and whether its router keeps one port per socket.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use super::*;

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
        let Some(len) = buf.get_mut(..n).and_then(unscramble) else {
            continue;
        };
        if let Some((WHOAMI, payload)) = parse_control(buf.get(..len).unwrap_or_default())
            && let Some(txid) = payload.get(..8)
        {
            let mut p = txid.to_vec();
            // On a dual-stack socket an IPv4 client shows as ::ffff:a.b.c.d;
            // it's told its IPv4 address.
            p.extend(encode_addr(SocketAddr::new(
                from.ip().to_canonical(),
                from.port(),
            )));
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
            let Some(len) = buf.get_mut(..n).and_then(unscramble) else {
                continue;
            };
            if let Some((YOU_ARE, p)) = parse_control(buf.get(..len).unwrap_or_default())
                && let Some((id, addr)) = p.split_at_checked(8)
                && id == txid.as_slice()
                && let Some(a) = decode_addr(addr)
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

/// How long one socket asks before another is tried.
const LEARN: Duration = Duration::from_millis(2500);

/// A new socket for punching, and what [`nat_info`] says of it. Without an
/// answer, once more at once, from another socket and asking the server's
/// ports the other way round: packets lost on one socket's way are often
/// all lost.
pub async fn learn(servers: &[SocketAddr]) -> Result<(UdpSocket, NatInfo)> {
    let ask = async |servers: &[SocketAddr]| {
        let sock = socket()?;
        let nat = tokio::time::timeout(LEARN, nat_info(&sock, servers))
            .await
            .map_err(|_| anyhow!("no answer from the address responder"))??;
        anyhow::Ok((sock, nat))
    };
    match ask(servers).await {
        Ok(r) => Ok(r),
        Err(e) => {
            log::debug!("punch: {e:#}; asking from another socket");
            let turned: Vec<SocketAddr> = servers.iter().rev().copied().collect();
            ask(&turned).await
        }
    }
}

/// The address this host would use towards `to` (no packet is sent).
pub fn local_ip_towards(to: SocketAddr) -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(to).ok()?;
    Some(s.local_addr().ok()?.ip())
}
