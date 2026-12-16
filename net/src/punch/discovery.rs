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
        let Some(len) = unscramble(&mut buf[..n]) else {
            continue;
        };
        if let Some((WHOAMI, payload)) = parse_control(&buf[..len])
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
