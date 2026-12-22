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
//!   opens [`POOL`] sockets towards the other, shared by every attempt
//!   under way ([`Pool`]), and the other tries the ports of its address,
//!   each once and in random order, until one of them meets.
//! - The winning socket then carries our own QUIC ([`ObfsSocket`]), the
//!   same stack as on the LAN; or, between devices that both say so in
//!   their offers ([`Offer::iroh`]), a path of their iroh connection
//!   ([`path`]).

mod discovery;
pub mod path;
mod pool;
mod rendezvous;
mod socket;
mod wire;

pub use discovery::{NatInfo, learn, local_ip_towards, nat_info, serve_whoami, whoami};
pub use pool::{POOL, Pool, Won};
pub use rendezvous::{Offer, punch, socket};
pub use socket::ObfsSocket;
use wire::*;
pub use wire::{scramble, unscramble};

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    use std::net::SocketAddr;

    use std::time::Duration;

    use tokio::net::UdpSocket;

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

    /// A responder that never answers the first socket to ask: the second
    /// one learns the address.
    #[tokio::test]
    async fn an_unanswered_socket_is_replaced() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        let inner = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let to = inner.local_addr().unwrap();
        tokio::spawn(serve_whoami(inner));
        tokio::spawn(async move {
            let mut deaf_to = None;
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                if *deaf_to.get_or_insert(from) == from {
                    continue;
                }
                // Answered through the real responder: the address it tells
                // is this helper's.
                let ask = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                ask.send_to(&buf[..n], to).await.unwrap();
                let (n, _) = ask.recv_from(&mut buf).await.unwrap();
                server.send_to(&buf[..n], from).await.unwrap();
            }
        });
        let (_sock, nat) = learn(&[at]).await.unwrap();
        assert!(nat.public.ip().is_loopback());
    }

    /// Nobody answers: an error, soon enough for the other side's wait.
    #[tokio::test]
    async fn no_responder_is_an_error_within_four_seconds() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let started = std::time::Instant::now();
        assert!(learn(&[silent.local_addr().unwrap()]).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    /// A server listening on IPv6 and IPv4 at once tells an IPv4 client its
    /// IPv4 address, not the mapped `::ffff:a.b.c.d` its socket sees.
    #[tokio::test]
    async fn whoami_on_a_dual_stack_socket_answers_ipv4() {
        let Ok(s) = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None) else {
            return; // no IPv6 here
        };
        s.set_only_v6(false).unwrap();
        if s.bind(&SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)).into())
            .is_err()
        {
            return;
        }
        s.set_nonblocking(true).unwrap();
        let server = UdpSocket::from_std(s.into()).unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(serve_whoami(server));
        let me = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = SocketAddr::from(([127, 0, 0, 1], port));
        assert_eq!(whoami(&me, at).await.unwrap(), me.local_addr().unwrap());
    }

    #[tokio::test]
    async fn two_sides_punch_through() {
        let a = socket().unwrap();
        let b = socket().unwrap();
        let addr = |s: &UdpSocket| {
            let p = s.local_addr().unwrap().port();
            vec![SocketAddr::from(([127, 0, 0, 1], p))]
        };
        let oa = Offer {
            session: 7,
            addrs: addr(&a),
            hard: false,
            iroh: false,
        };
        let ob = Offer {
            session: 7,
            addrs: addr(&b),
            hard: false,
            iroh: false,
        };
        let pool = Pool::default();
        let (ra, rb) = tokio::join!(
            punch(a, &pool, &oa, &ob, Duration::from_secs(3)),
            punch(b, &pool, &ob, &oa, Duration::from_secs(3))
        );
        assert_eq!(pool.open(), 0, "not needed");
        let (_, a_to) = ra.unwrap();
        let (_, b_to) = rb.unwrap();
        assert_eq!(a_to, ob.addrs[0]);
        assert_eq!(b_to, oa.addrs[0]);
    }

    /// The birthday way, on one host: the "hard" side's sockets against the
    /// other's tries, until one meets (a router between: `tests/punch.rs`).
    #[tokio::test]
    async fn the_birthday_way_meets() {
        let hard = socket().unwrap();
        let easy = socket().unwrap();
        let easy_at = SocketAddr::from(([127, 0, 0, 1], easy.local_addr().unwrap().port()));
        let oh = Offer {
            session: 9,
            // Its public address (here, loopback): the easy side sprays
            // ports there, and meets one of the sockets.
            addrs: vec![SocketAddr::from(([127, 0, 0, 1], 9))],
            hard: true,
            iroh: false,
        };
        let oe = Offer {
            session: 9,
            addrs: vec![easy_at],
            hard: false,
            iroh: false,
        };
        let pool = Pool::default();
        let (rh, re) = tokio::join!(
            punch(hard, &pool, &oh, &oe, Duration::from_secs(10)),
            punch(easy, &pool, &oe, &oh, Duration::from_secs(10))
        );
        assert_eq!(pool.open(), 0, "closed with the last attempt");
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
        let server = tb.punched_endpoint(sb.into(), true).unwrap();
        let client = ta.punched_endpoint(sa.into(), false).unwrap();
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
