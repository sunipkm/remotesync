//! Tests of the endpoint: its paths, and connections and streams over them.

use std::time::Instant;

use iroh::TransportAddr;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

use super::*;
use crate::Locked;
use crate::transport::Kind;
use crate::transport::{ACCEPT_WAIT, Inner, POOL_IDLE, Preference, Stream};

async fn endpoint(dir: &std::path::Path, allow: AllowFn) -> (Identity, Remote) {
    let id = Identity::load_or_create(dir).unwrap();
    let cfg = RemoteConfig {
        loopback: true,
        relay_only: false,
        alpns: vec![b"test/1".to_vec()],
        ..Default::default()
    };
    let r = Remote::bind(&id, cfg, allow).await.unwrap();
    (id, r)
}

#[tokio::test]
async fn connect_by_key_with_device_ids_and_gate() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let a_key = Arc::new(std::sync::Mutex::new([0u8; 32]));
    let gate_key = a_key.clone();
    // B admits only A.
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(move |k| *k == *gate_key.locked())).await;
    let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (_c, rc) = endpoint(dirs[2].path(), Arc::new(|_| true)).await;
    *a_key.locked() = a.public_key();
    assert_eq!(ra.key(), a.public_key());

    let server = tokio::spawn({
        let rb = rb.clone();
        let a_id = a.id.clone();
        async move {
            let mut s = rb.accept().await.unwrap().unwrap();
            assert_eq!(s.peer_id, a_id);
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(&buf).await.unwrap();
            s.finish().await;
        }
    });

    let b_addr = rb.addr();
    assert!(!b_addr.direct.is_empty());
    ra.add_peer(&b_addr).unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    assert_eq!(s.peer_id, b.id);
    assert_eq!(s.kind(), Kind::Direct);
    s.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    s.finish().await;
    server.await.unwrap();

    // C isn't on B's list: refused at the handshake, promptly.
    let acceptor = tokio::spawn(async move { while rb.accept().await.is_some() {} });
    rc.add_peer(&b_addr).unwrap();
    let t = std::time::Instant::now();
    assert!(rc.connect(&b.public_key()).await.is_err());
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    acceptor.abort();
}

/// A device listed offline after being online (it may only have lost the
/// server): a stream that runs carries on, on either side, and an idle
/// connection to it is closed.
#[tokio::test]
async fn a_device_gone_offline_loses_only_an_idle_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    let (a_addr, b_addr) = (ra.addr(), rb.addr());
    ra.add_peer(&b_addr).unwrap();
    let (a_key, b_key) = (a.public_key(), b.public_key());
    ra.set_listed(&b_key, true, Some(b_addr.clone())).unwrap();
    rb.set_listed(&a_key, true, Some(a_addr)).unwrap();
    let accepting = {
        let rb = rb.clone();
        tokio::spawn(async move { rb.accept().await.unwrap().unwrap() })
    };
    let mut s = ra.connect(&b_key).await.unwrap();
    let conn = s.iroh_connection().unwrap();
    s.write_all(b"one").await.unwrap();
    let mut theirs = accepting.await.unwrap();
    let mut buf = [0u8; 3];
    theirs.read_exact(&mut buf).await.unwrap();

    // Both listed offline to each other while the stream runs.
    ra.set_listed(&b_key, false, None).unwrap();
    rb.set_listed(&a_key, false, None).unwrap();
    s.write_all(b"two").await.unwrap();
    theirs.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"two");
    theirs.write_all(b"yes").await.unwrap();
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"yes");
    assert!(conn.close_reason().is_none());

    // Online again, and offline once the stream has ended: closed.
    ra.set_listed(&b_key, true, Some(b_addr)).unwrap();
    tokio::join!(s.finish(), theirs.finish());
    ra.set_listed(&b_key, false, None).unwrap();
    assert!(conn.close_reason().is_some());
}

/// A stream starts as bulk data, and its class sets its priority, on
/// either device.
#[tokio::test]
async fn a_streams_class_is_its_priority() {
    use crate::transport::Class;
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    let priority = |s: &Stream| match &s.inner {
        Inner::Iroh { send, .. } => send.priority().unwrap(),
        Inner::Tcp(_) => panic!("not on iroh"),
    };
    let b_addr = rb.addr();
    let server = tokio::spawn(async move {
        let mut s = rb.accept().await.unwrap().unwrap();
        let mut buf = [0u8; 1];
        s.read_exact(&mut buf).await.unwrap();
        let before = priority(&s);
        s.set_class(Class::Interactive);
        let after = priority(&s);
        s.write_all(&buf).await.unwrap();
        s.finish().await;
        (before, after)
    });
    ra.add_peer(&b_addr).unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    assert_eq!(priority(&s), Class::Bulk.priority());
    s.set_class(Class::RealTime);
    assert_eq!(priority(&s), i32::MAX);
    s.write_all(b"x").await.unwrap();
    let mut buf = [0u8; 1];
    s.read_exact(&mut buf).await.unwrap();
    s.finish().await;
    assert_eq!(
        server.await.unwrap(),
        (Class::Bulk.priority(), Class::Interactive.priority())
    );
}

/// A tunnel's stream drops to bulk as it sends a lot, by itself.
#[tokio::test]
async fn a_heavy_tunnel_yields() {
    use crate::transport::Class;
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    ra.add_peer(&rb.addr()).unwrap();
    sink(rb);
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    let priority = |s: &Stream| match &s.inner {
        Inner::Iroh { send, .. } => send.priority().unwrap(),
        Inner::Tcp(_) => panic!("not on iroh"),
    };
    s.yield_when_heavy();
    s.write_all(b"ls").await.unwrap();
    assert_eq!(priority(&s), Class::Interactive.priority());
    s.write_all(&vec![0; 3 << 20]).await.unwrap();
    assert_eq!(priority(&s), Class::Bulk.priority());
}

/// Sends `byte` on a new operation to `key` and returns the answer and
/// the ID of the connection it went on.
async fn ask(r: &Remote, key: &[u8; 32], byte: u8) -> (u8, usize) {
    let mut s = r.connect(key).await.unwrap();
    let conn = s.iroh_connection().unwrap().stable_id();
    s.write_all(&[byte]).await.unwrap();
    let mut b = [0u8; 1];
    s.read_exact(&mut b).await.unwrap();
    s.finish().await;
    (b[0], conn)
}

/// Each operation is a stream on one kept connection (as the account's
/// accept loop serves them), not a new connection each time.
#[tokio::test]
async fn operations_share_one_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    let rb2 = rb.clone();
    tokio::spawn(async move {
        while let Some(Ok(first)) = rb2.accept().await {
            tokio::spawn(async move {
                let echo = |mut s: Stream| {
                    tokio::spawn(async move {
                        let mut b = [0u8; 1];
                        if s.read_exact(&mut b).await.is_ok() {
                            let _ = s.write_all(&[b[0] + 1]).await;
                            s.finish().await;
                        }
                    });
                };
                let conn = first.iroh_connection().unwrap();
                let peer = first.peer_id.clone();
                echo(first);
                while let Ok(s) = next_stream(&conn, &peer).await {
                    echo(s);
                }
            });
        }
    });
    ra.add_peer(&rb.addr()).unwrap();
    let (r1, c1) = ask(&ra, &b.public_key(), 1).await;
    let (r2, c2) = ask(&ra, &b.public_key(), 5).await;
    let (r3, c3) = ask(&ra, &b.public_key(), 9).await;
    assert_eq!((r1, r2, r3), (2, 6, 10));
    assert_eq!((c1, c1), (c2, c3), "one connection");
}

/// A device that takes one stream per connection (an earlier build)
/// never accepts a second: the operation goes on a new connection
/// instead, within `ACCEPT_WAIT`, and works.
#[tokio::test]
async fn a_device_taking_one_stream_per_connection_still_works() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    let rb2 = rb.clone();
    tokio::spawn(async move {
        while let Some(Ok(mut s)) = rb2.accept().await {
            tokio::spawn(async move {
                // The earlier way: the first stream only, the
                // connection held open a while.
                let mut b = [0u8; 1];
                if s.read_exact(&mut b).await.is_ok() {
                    let _ = s.write_all(&[b[0] + 1]).await;
                }
                let _conn = s.iroh_connection();
                s.finish().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
        }
    });
    ra.add_peer(&rb.addr()).unwrap();
    let (r1, c1) = ask(&ra, &b.public_key(), 1).await;
    let t = Instant::now();
    let (r2, c2) = ask(&ra, &b.public_key(), 5).await;
    assert_eq!((r1, r2), (2, 6));
    assert_ne!(c1, c2, "a new connection");
    assert!(
        t.elapsed() < ACCEPT_WAIT + Duration::from_secs(3),
        "took {:?}",
        t.elapsed()
    );
}

async fn local_endpoint(dir: &std::path::Path) -> (Identity, Remote) {
    let id = Identity::load_or_create(dir).unwrap();
    let cfg = RemoteConfig {
        loopback: true,
        alpns: vec![b"test/1".to_vec()],
        local: Some(0),
        ..Default::default()
    };
    let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
    (id, r)
}

/// The other endpoint's local address, as mDNS would give it.
fn local_of(r: &Remote) -> Vec<SocketAddr> {
    vec![SocketAddr::from((
        std::net::Ipv4Addr::LOCALHOST,
        r.local_port().unwrap(),
    ))]
}

/// Reads and drops everything of every stream: a sink for transfers.
fn sink(r: Remote) {
    tokio::spawn(async move {
        while let Some(Ok(mut s)) = r.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1 << 16];
                while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
}

/// Writes to `s` until `done` says so or `limit` passes; whether `done`
/// did.
async fn write_until(s: &mut Stream, limit: Duration, done: impl Fn(&Stream) -> bool) -> bool {
    let chunk = vec![7u8; 64 << 10];
    let t = Instant::now();
    while t.elapsed() < limit {
        if done(s) {
            return true;
        }
        tokio::time::timeout(Duration::from_secs(1), s.write_all(&chunk))
            .await
            .ok();
    }
    done(s)
}

/// A connection to a device whose local address is known runs on the
/// local path. When that path stops answering, a running transfer
/// moves to the direct path, without failing, and back once it answers
/// again.
#[tokio::test]
async fn local_path_first_and_moved_off_while_it_fails() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let (b, rb) = local_endpoint(dirs[1].path()).await;
    sink(rb.clone());
    ra.add_peer(&rb.addr()).unwrap();
    ra.set_lan(&b.public_key(), local_of(&rb), Vec::new())
        .unwrap();
    assert!(ra.has_local(&b.public_key()));
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    let on_local = |s: &Stream| s.kind() == Kind::Local;
    assert!(
        write_until(&mut s, Duration::from_secs(5), on_local).await,
        "on {}",
        s.kind()
    );
    assert_eq!(s.reach(), crate::transport::Reach::Local);

    let blocked = ra.local.as_ref().unwrap().blocked.clone();
    blocked.store(true, std::sync::atomic::Ordering::Relaxed);
    let t = Instant::now();
    let direct = |s: &Stream| s.kind() == Kind::Direct;
    assert!(
        write_until(&mut s, Duration::from_secs(10), direct).await,
        "still on {}",
        s.kind()
    );
    log::info!("moved off the local path after {:?}", t.elapsed());
    blocked.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        write_until(&mut s, Duration::from_secs(10), on_local).await,
        "on {}",
        s.kind()
    );
    s.write_all(b"still the same stream").await.unwrap();
    s.finish().await;
}

/// A device whose address (from the server) says the port of its local
/// path is reached on it, without mDNS.
#[tokio::test]
async fn local_path_from_the_listed_address() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let (b, rb) = local_endpoint(dirs[1].path()).await;
    sink(rb.clone());
    let listed = rb.addr();
    assert_eq!(listed.local_port, rb.local_port());
    ra.add_peer(&listed).unwrap();
    assert!(ra.has_local(&b.public_key()));
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    let on_local = |s: &Stream| s.kind() == Kind::Local;
    assert!(
        write_until(&mut s, Duration::from_secs(5), on_local).await,
        "on {}",
        s.kind()
    );
    s.finish().await;
}

/// The path signal reports the path, and its change when the local path
/// stops answering, without anyone asking again.
#[tokio::test]
async fn the_path_signal_reports_changes() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let (b, rb) = local_endpoint(dirs[1].path()).await;
    sink(rb.clone());
    ra.add_peer(&rb.addr()).unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    let on_local = |s: &Stream| s.kind() == Kind::Local;
    assert!(write_until(&mut s, Duration::from_secs(5), on_local).await);
    let mut path = s.path();
    assert_eq!(path.kind(), Kind::Local);
    assert_eq!(path.now().reach, crate::transport::Reach::Local);
    ra.local
        .as_ref()
        .unwrap()
        .blocked
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let writer = async {
        loop {
            if tokio::time::timeout(Duration::from_millis(200), s.write_all(&[0u8; 4096]))
                .await
                .is_err()
            {
                tokio::task::yield_now().await;
            }
        }
    };
    let changed = tokio::select! {
        p = tokio::time::timeout(Duration::from_secs(10), path.changed()) => p,
        () = writer => panic!("the writer never ends"),
    };
    let p = changed
        .expect("a change within 10 s")
        .expect("still connected");
    assert_eq!(p.kind, Kind::Direct, "{p:?}");
}

/// A local address learnt while a connection runs becomes its path.
#[tokio::test]
async fn local_path_added_to_a_running_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let (b, rb) = local_endpoint(dirs[1].path()).await;
    sink(rb.clone());
    // Its address without its local path's port: no local path yet.
    ra.add_peer(&PeerAddr {
        local_port: None,
        ..rb.addr()
    })
    .unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    let direct = |s: &Stream| s.kind() == Kind::Direct;
    assert!(write_until(&mut s, Duration::from_secs(5), direct).await);
    ra.set_lan(&b.public_key(), local_of(&rb), Vec::new())
        .unwrap();
    let on_local = |s: &Stream| s.kind() == Kind::Local;
    assert!(
        write_until(&mut s, Duration::from_secs(5), on_local).await,
        "on {}",
        s.kind()
    );
    s.finish().await;
}

/// A connection formed on the local network before either device signed in
/// gets the relay as a path once the account server lists the other device: it
/// has something to fall back to when this device leaves the network.
#[tokio::test]
async fn a_local_connection_gets_the_relay_later() {
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    let mut cfg = ServerConfig::default();
    cfg.relay = Some(RelayConfig::new(([127, 0, 0, 1], 0)));
    let relay = Server::spawn(cfg).await.unwrap();
    let url = format!("http://{}", relay.http_addr().unwrap());

    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let (b, rb) = local_endpoint(dirs[1].path()).await;
    sink(rb.clone());
    ra.set_lan(&b.public_key(), local_of(&rb), Vec::new())
        .unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    s.write_all(b"first").await.unwrap();
    let conn = s.iroh_connection().unwrap();
    let relayed = || conn.paths().iter().any(|p| p.remote_addr().is_relay());
    assert!(!relayed(), "no relay is known yet");

    for r in [&ra, &rb] {
        r.set_relay(&url, None, None).await.unwrap();
        assert!(r.online(Duration::from_secs(5)).await);
    }
    ra.set_listed(&b.public_key(), true, None).unwrap();
    let t = Instant::now();
    while !relayed() && t.elapsed() < Duration::from_secs(5) {
        s.write_all(&[0u8; 1024]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(relayed(), "the relay is one of its paths");
    assert_eq!(s.kind(), Kind::Local, "which carries nothing meanwhile");
    s.finish().await;
}

/// Two endpoints that know each other only by a punched path (each with
/// a socket a punch would have won): the connection forms over it,
/// scrambled, and carries data.
#[tokio::test]
async fn a_connection_over_a_punched_path() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let bind = |dir: std::path::PathBuf| async move {
        let id = Identity::load_or_create(&dir).unwrap();
        let cfg = RemoteConfig {
            loopback: true,
            alpns: vec![b"test/1".to_vec()],
            punched: true,
            ..Default::default()
        };
        let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
        (id, r)
    };
    let (a, ra) = bind(dirs[0].path().to_path_buf()).await;
    let (b, rb) = bind(dirs[1].path().to_path_buf()).await;
    assert!(ra.carries_punched());
    let sa = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let sb = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (at_a, at_b) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
    ra.add_punched(&b.public_key(), sa, at_b).unwrap();
    rb.add_punched(&a.public_key(), sb, at_a).unwrap();
    sink(rb.clone());
    // No IP or relay address: the punched path is the only one.
    ra.add_peer(&PeerAddr {
        key: hex(&b.public_key()),
        relay: None,
        direct: Vec::new(),
        local_port: None,
    })
    .unwrap();
    // (iroh may add a loopback IP path afterwards, which is as good:
    // the punched socket must have carried the handshake both ways.)
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    assert!(ra.has_punched(&b.public_key()), "heard on the punched path");
    assert!(rb.has_punched(&a.public_key()));
    write_until(&mut s, Duration::from_millis(500), |_| false).await;
    s.write_all(b"done").await.unwrap();
    s.finish().await;
}

/// iroh learns the relay together with a punched path, even before the
/// account server lists the other device: a connection formed over that path
/// has the relay to fall back to.
#[tokio::test]
async fn a_punched_path_comes_with_the_relay() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::load_or_create(dir.path()).unwrap();
    let cfg = RemoteConfig {
        loopback: true,
        alpns: vec![b"test/1".to_vec()],
        punched: true,
        ..Default::default()
    };
    let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
    *r.relay.locked() = Some("https://relay.example.org".parse().unwrap());
    let other = Identity::load_or_create(tempfile::tempdir().unwrap().path()).unwrap();
    let sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let to = sock.local_addr().unwrap();
    r.add_punched(&other.public_key(), sock, to).unwrap();
    let id = super::addr::endpoint_id(&other.public_key()).unwrap();
    let t = Instant::now();
    loop {
        let info = r.ep.remote_info(id).await;
        let known: Vec<TransportAddr> = info
            .iter()
            .flat_map(|i| i.addrs().map(|a| a.addr().clone()))
            .collect();
        if known.iter().any(|a| matches!(a, TransportAddr::Custom(_))) {
            assert!(known.iter().any(TransportAddr::is_relay), "{known:?}");
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{known:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Two devices share one connection: an operation from the device that
/// accepted a connection goes on it too, and the device that opened it
/// serves it.
#[tokio::test]
async fn two_devices_share_one_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    // A serves B's first stream; B serves what A opens on B's connection.
    let ra2 = ra.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut tx = Some(tx);
        while let Some(Ok(mut s)) = ra2.accept().await {
            if let Some(tx) = tx.take() {
                let _ = tx.send(s.iroh_connection().unwrap().stable_id());
            }
            let mut byte = [0u8; 1];
            let _ = s.read_exact(&mut byte).await;
            s.finish().await;
        }
    });
    rb.on_stream(Arc::new(|mut s: Stream| {
        tokio::spawn(async move {
            let mut byte = [0u8; 1];
            if s.read_exact(&mut byte).await.is_ok() {
                let _ = s.write_all(&[byte[0] + 1]).await;
            }
            s.finish().await;
        });
    }));
    rb.add_peer(&ra.addr()).unwrap();
    let mut first = rb.connect(&a.public_key()).await.unwrap();
    first.write_all(&[0]).await.unwrap();
    first.finish().await;
    let theirs = rx.await.unwrap();
    let (answer, conn) = ask(&ra, &b.public_key(), 41).await;
    assert_eq!(answer, 42);
    assert_eq!(conn, theirs, "on the connection B opened");
}

/// A punched path added to a running connection becomes one of its
/// paths (a connection on the relay moves to it this way).
#[tokio::test]
async fn a_punched_path_joins_a_running_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let bind = |dir: std::path::PathBuf| async move {
        let id = Identity::load_or_create(&dir).unwrap();
        let cfg = RemoteConfig {
            loopback: true,
            alpns: vec![b"test/1".to_vec()],
            punched: true,
            ..Default::default()
        };
        let r = Remote::bind(&id, cfg, Arc::new(|_| true)).await.unwrap();
        (id, r)
    };
    let (a, ra) = bind(dirs[0].path().to_path_buf()).await;
    let (b, rb) = bind(dirs[1].path().to_path_buf()).await;
    sink(rb.clone());
    ra.add_peer(&rb.addr()).unwrap();
    let mut s = ra.connect(&b.public_key()).await.unwrap();
    s.write_all(b"first").await.unwrap();
    let conn = s.iroh_connection().unwrap();
    let sa = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let sb = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (at_a, at_b) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
    rb.add_punched(&a.public_key(), sb, at_a).unwrap();
    ra.add_punched(&b.public_key(), sa, at_b).unwrap();
    let has_punched_path = || {
        conn.paths().iter().any(|p| {
            matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == punched::PUNCHED_ID)
        })
    };
    let t = Instant::now();
    while !has_punched_path() && t.elapsed() < Duration::from_secs(5) {
        s.write_all(&[0u8; 1024]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        has_punched_path(),
        "paths: {:?}",
        conn.paths()
            .iter()
            .map(|p| format!("{:?}", p.remote_addr()))
            .collect::<Vec<_>>()
    );
    s.finish().await;
}

/// `open` falls back to TCP, at the device's address on this network,
/// when UDP is not to be used.
#[tokio::test]
async fn open_reaches_a_device_over_tcp() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = local_endpoint(dirs[0].path()).await;
    let b = Identity::load_or_create(dirs[1].path()).unwrap();
    let alpns = [b"test/1".to_vec()];
    let tb = Transports::new(
        b.server_config(&alpns).unwrap(),
        b.client_config(&alpns).unwrap(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let acceptor = tb.tls_acceptor();
    tokio::spawn(async move {
        let (tcp, from) = listener.accept().await.unwrap();
        let mut s = crate::transport::accept_tcp(&acceptor, tcp, from)
            .await
            .unwrap();
        let mut byte = [0u8; 1];
        s.read_exact(&mut byte).await.unwrap();
        s.write_all(&[byte[0] + 1]).await.unwrap();
        s.finish().await;
    });
    ra.set_lan(&b.public_key(), vec![at], Vec::new()).unwrap();
    let mut s = ra
        .open(&b.public_key(), Preference::Tcp)
        .await
        .map_err(|e| anyhow!("{e:?}"))
        .unwrap();
    assert_eq!(s.kind(), Kind::Tcp);
    assert_eq!(s.peer_id, b.id);
    s.write_all(&[41]).await.unwrap();
    let mut byte = [0u8; 1];
    s.read_exact(&mut byte).await.unwrap();
    assert_eq!(byte[0], 42);
}

/// Answers each stream with its first byte plus one: those of
/// connections the other device opened, and those it opens on
/// connections this one opened.
fn echo(r: &Remote) {
    let answer = |mut s: Stream| {
        tokio::spawn(async move {
            let mut b = [0u8; 1];
            if s.read_exact(&mut b).await.is_ok() {
                let _ = s.write_all(&[b[0] + 1]).await;
            }
            s.finish().await;
        });
    };
    r.on_stream(Arc::new(answer));
    let r = r.clone();
    tokio::spawn(async move {
        while let Some(Ok(first)) = r.accept().await {
            tokio::spawn(async move {
                let conn = first.iroh_connection().unwrap();
                let peer = first.peer_id.clone();
                answer(first);
                while let Ok(s) = next_stream(&conn, &peer).await {
                    answer(s);
                }
            });
        }
    });
}

/// Two devices that connect to each other at the same moment end up
/// with two connections; both then use the one the device with the
/// lower key opened.
#[tokio::test]
async fn both_devices_use_the_lower_keys_connection() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    echo(&ra);
    echo(&rb);
    ra.add_peer(&rb.addr()).unwrap();
    rb.add_peer(&ra.addr()).unwrap();
    let (ak, bk) = (a.public_key(), b.public_key());
    let (sa, sb) = tokio::join!(ra.connect(&bk), rb.connect(&ak));
    for mut s in [sa.unwrap(), sb.unwrap()] {
        s.write_all(&[1]).await.unwrap();
        let mut x = [0u8; 1];
        s.read_exact(&mut x).await.unwrap();
        s.finish().await;
    }
    let (low, lk, high, hk) = if a.public_key() < b.public_key() {
        (&ra, a.public_key(), &rb, b.public_key())
    } else {
        (&rb, b.public_key(), &ra, a.public_key())
    };
    let id_of = |pool: &std::sync::Mutex<HashMap<[u8; 32], Kept>>, key: &[u8; 32]| {
        pool.locked().get(key).map(|k| k.conn.stable_id())
    };
    // The lower key's device uses the connection it opened...
    let (answer, conn) = ask(low, &hk, 1).await;
    assert_eq!(answer, 2);
    assert_eq!(Some(conn), id_of(&low.pool, &hk));
    // ...and the other device uses that one too, as one it accepted.
    let (answer, conn) = ask(high, &lk, 5).await;
    assert_eq!(answer, 6);
    assert_eq!(Some(conn), id_of(&high.accepted, &lk));
}

/// A connection this device opened closes once it has been unused for
/// `POOL_IDLE`, but not while a stream on it is still open.
#[tokio::test]
async fn an_unused_connection_closes_but_not_under_a_stream() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, ra) = endpoint(dirs[0].path(), Arc::new(|_| true)).await;
    let (b, rb) = endpoint(dirs[1].path(), Arc::new(|_| true)).await;
    echo(&rb);
    ra.add_peer(&rb.addr()).unwrap();
    let held = ra.connect(&b.public_key()).await.unwrap();
    let conn = held.iroh_connection().unwrap();
    let backdate = || {
        if let Some(k) = ra.pool.locked().get_mut(&b.public_key()) {
            k.used = Instant::now() - POOL_IDLE - Duration::from_secs(1);
        }
    };
    backdate();
    ra.close_unused();
    assert!(conn.close_reason().is_none(), "a stream is still open");
    drop(held);
    backdate();
    ra.close_unused();
    assert!(conn.close_reason().is_some(), "unused: closed");
}

#[test]
fn peer_addr_round_trips() {
    let a = PeerAddr {
        key: "ab".repeat(32),
        relay: Some("https://relay.example.org./".into()),
        direct: vec!["192.0.2.1:5000".parse().unwrap()],
        local_port: None,
    };
    let k = a.key_bytes().unwrap();
    assert_eq!(hex(&k), a.key);
    assert!(parse_key("zz").is_err());
}
