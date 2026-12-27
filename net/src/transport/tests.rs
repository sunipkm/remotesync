//! Tests of the streams, their classes and TCP+TLS.

use tokio::io::AsyncReadExt;

use super::class::LIGHT_BURST;
use super::*;
use crate::identity::Identity;

fn transports_with(dir: &std::path::Path, alpns: &[Vec<u8>]) -> (Identity, Transports) {
    let id = Identity::load_or_create(dir).unwrap();
    let t = Transports::new(
        id.server_config(alpns).unwrap(),
        id.client_config(alpns).unwrap(),
    )
    .unwrap();
    (id, t)
}

/// TCP+TLS authenticates both sides with their device certificates:
/// each sees the other's device ID and key.
#[test]
fn a_tunnel_is_bulk_only_while_it_sends_a_lot() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    // Typing and its answers, for an hour: never.
    let mut m = Meter::new(t0);
    assert!((0..36_000).all(|i| m.sent(2_000, at(i * 100)).is_none()));
    // A screenful of 1 MB less a little: neither.
    let mut m = Meter::new(t0);
    assert_eq!(m.sent(LIGHT_BURST - 1, t0), None);
    // A copy at 5 Mbit/s: bulk within seconds, once, while it runs.
    let mut m = Meter::new(t0);
    let changes: Vec<(u64, Class)> = (0..6_000)
        .filter_map(|i| m.sent(6_250, at(i * 10)).map(|c| (i * 10, c)))
        .collect();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(changes[0].0 < 3_000 && changes[0].1 == Class::Bulk);
    // Done: typing 2 s later is still bulk, 5 s later interactive.
    assert_eq!(m.sent(100, at(62_000)), None);
    assert_eq!(m.sent(100, at(65_000)), Some(Class::Interactive));
    // Small writes in quick succession still get their allowance back.
    let mut m = Meter::new(t0);
    m.sent(LIGHT_BURST, t0);
    let back = (1..50_000)
        .find(|i| m.sent(1, t0 + Duration::from_micros(i * 100)) == Some(Class::Interactive));
    assert!(back.is_some_and(|i| i > 40_000), "{back:?}");
}

#[tokio::test]
async fn tcp_authenticates_both_ways() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, ta) = transports_with(da.path(), &[b"test/1".to_vec()]);
    let (b, tb) = transports_with(db.path(), &[b"test/1".to_vec()]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tb.tls_acceptor();
    let (a_id, a_key) = (a.id.clone(), a.public_key());
    let server = tokio::spawn(async move {
        let (tcp, from) = listener.accept().await.unwrap();
        let mut s = accept_tcp(&acceptor, tcp, from).await.unwrap();
        assert_eq!(s.peer_id, a_id);
        assert_eq!(s.peer_key, Some(a_key));
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(&buf).await.unwrap();
        s.finish().await;
    });
    let mut s = ta.connect(addr).await.unwrap();
    assert_eq!(s.kind(), Kind::Tcp);
    assert_eq!(s.peer_id, b.id);
    assert_eq!(s.peer_key, Some(b.public_key()));
    s.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    s.finish().await;
    server.await.unwrap();
}

/// Each side lists the versions it speaks, newest first; a connection
/// uses the newest both speak, or fails plainly when there's none.
#[tokio::test]
async fn versions_are_agreed_in_the_handshake() {
    let v = |n: u32| format!("test/{n}").into_bytes();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, server) = transports_with(dirs[0].path(), &[v(3), v(2)]);
    let (_, newer) = transports_with(dirs[1].path(), &[v(4), v(3), v(2)]);
    let (_, older) = transports_with(dirs[2].path(), &[v(1)]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = server.tls_acceptor();
    tokio::spawn(async move {
        while let Ok((tcp, from)) = listener.accept().await {
            if let Ok(mut s) = accept_tcp(&acceptor, tcp, from).await {
                let mut hi = [0u8; 2];
                if s.read_exact(&mut hi).await.is_ok() {
                    let _ = s.write_all(&s.alpn.clone()).await;
                }
                s.finish().await;
            }
        }
    });
    let mut s = newer.connect(addr).await.unwrap();
    assert_eq!(s.alpn, v(3), "the newest both speak");
    s.write_all(b"hi").await.unwrap();
    let mut back = vec![0u8; 6];
    s.read_exact(&mut back).await.unwrap();
    assert_eq!(back, v(3), "the server agrees");
    let Err(e) = older.connect(addr).await else {
        panic!("connected without a common version");
    };
    assert!(is_version_mismatch(&e), "{e:#}");
}
