//! Devices of one account: sign-in, introduction, the connection through
//! the relay, and removal.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_coord::client::Event;
use remotesync_coord::proto::{ClientMsg, DeviceStatus, Role, ServerMsg};
use remotesync_net::Locked;
use remotesync_net::remote::PeerAddr;
use remotesync_net::transport::Kind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    browser_sign_in, devices, remote, remote_with, server, sign_in, start_device, start_device_as,
    start_device_with_key,
};

/// An account server for punching that has no address responder, and
/// counts how often a punch was attempted.
struct Counting(Arc<Mutex<u32>>);

impl remotesync_net::remote::Signal for Counting {
    fn send_offer(&self, _: &[u8; 32], _: remotesync_net::punch::Offer) -> anyhow::Result<()> {
        Ok(())
    }

    fn introduce(&self, _: &[u8; 32]) {}

    fn punch_servers(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<Vec<std::net::SocketAddr>>> + Send>,
    > {
        *self.0.locked() += 1;
        Box::pin(async { None })
    }

    fn session(&self) -> Option<u64> {
        Some(1)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_introduce_relay_and_remove() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let relay_url = running.app.info.relay_url.clone().unwrap();

    // ── A: the account's first device, approved at once ──
    let mut a = start_device(&public, "alpha");
    let a_relay = sign_in(&mut a, "1:ann").await;
    let a_allow = Arc::new(Mutex::new(HashSet::new()));
    // Relay only (no direct paths): otherwise iroh upgrades the relayed
    // connection to a direct one, at once between two endpoints on one
    // machine, and this test is about the relay.
    let ra = remote_with(&a, &relay_url, &a_relay, a_allow.clone(), true).await;
    assert!(
        ra.online(Duration::from_secs(10)).await,
        "A attached to the relay"
    );
    a.client.send(ClientMsg::Presence { addr: ra.addr() });

    // ── B: same account, one of its devices as soon as it signs in ──
    let mut b = start_device(&public, "bravo");
    let b_relay = sign_in(&mut b, "1:ann").await;
    let b_key = b.key();
    a.wait(|m| {
        devices(m).filter(|d| {
            d.iter()
                .any(|x| x.key == b_key && x.status == DeviceStatus::Approved)
        })
    })
    .await;

    // ── B on the relay; A asks to be introduced ──
    let b_allow = Arc::new(Mutex::new(HashSet::from([a.id.public_key()])));
    a_allow.locked().insert(b.id.public_key());
    let rb = remote_with(&b, &relay_url, &b_relay, b_allow, true).await;
    assert!(
        rb.online(Duration::from_secs(10)).await,
        "B attached to the relay"
    );
    b.client.send(ClientMsg::Presence { addr: rb.addr() });
    b.wait(|m| devices(m).filter(|d| d.iter().any(|x| x.key == b_key && x.addr.is_some())))
        .await;

    a.client.send(ClientMsg::Connect { key: b_key.clone() });
    let intro_a = a
        .wait(|m| match m {
            ServerMsg::Introduce { addr, own } => Some((addr.clone(), *own)),
            _ => None,
        })
        .await;
    assert_eq!(intro_a.0.key, b_key);
    assert!(intro_a.1);
    // The relay path only: B's direct addresses (none anyway) dropped.
    let relay_only = PeerAddr {
        direct: vec![],
        ..intro_a.0.clone()
    };
    assert!(relay_only.relay.is_some());
    ra.add_peer(&relay_only).unwrap();

    let server_task = tokio::spawn({
        let rb = rb.clone();
        let a_id = a.id.id.clone();
        async move {
            let mut s = rb.accept().await.unwrap().unwrap();
            assert_eq!(s.peer_id, a_id);
            let mut buf = vec![0u8; 1 << 20];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(&blake3::hash(&buf).as_bytes()[..])
                .await
                .unwrap();
            s.finish().await;
        }
    });
    // Each side's account server, for punching: counts the attempts.
    let (tried_a, tried_b) = (Arc::new(Mutex::new(0u32)), Arc::new(Mutex::new(0u32)));
    for (r, tried) in [(&ra, &tried_a), (&rb, &tried_b)] {
        r.set_signal(Arc::new(Counting(tried.clone())));
    }
    rb.add_peer(&ra.addr()).unwrap();
    let mut s = ra.connect(&b.id.public_key()).await.unwrap();
    assert_eq!(s.peer_id, b.id.id);
    assert_eq!(s.kind(), Kind::Relay, "went through the relay");
    let data: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
    s.write_all(&data).await.unwrap();
    let mut digest = [0u8; 32];
    s.read_exact(&mut digest).await.unwrap();
    assert_eq!(&digest, blake3::hash(&data).as_bytes());
    s.finish().await;
    server_task.await.unwrap();
    // Still on the relay: the side that opened it tries a punched path.
    for _ in 0..100 {
        if *tried_a.locked() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(*tried_a.locked() > 0, "the opener tries a punched path");
    assert_eq!(*tried_b.locked(), 0, "only the opener");

    // ── C: another account. The server won't introduce it to A... ──
    let mut c = start_device(&public, "charlie");
    let c_relay = sign_in(&mut c, "2:cy").await;
    let rc = remote(
        &c,
        &relay_url,
        &c_relay,
        Arc::new(Mutex::new(HashSet::new())),
    )
    .await;
    c.client.send(ClientMsg::Presence { addr: rc.addr() });
    c.client.send(ClientMsg::Connect { key: a.key() });
    let err = c
        .wait(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(err.contains("Not permitted"), "{err}");
    // ...and A's endpoint refuses it even with A's address in hand.
    rc.add_peer(&ra.addr()).unwrap();
    assert!(rc.connect(&a.id.public_key()).await.is_err());

    // ── The relay refuses devices without a valid session token ──
    let stranger = start_device(&public, "stranger");
    let rs = remote(
        &stranger,
        &relay_url,
        "not-a-token",
        Arc::new(Mutex::new(HashSet::new())),
    )
    .await;
    assert!(
        !rs.online(Duration::from_secs(3)).await,
        "relay admitted a device with no session"
    );
    stranger.client.stop();

    // ── Sign-in refused (e.g. not in the organisation) ──
    let mut m = start_device(&public, "mallory");
    let url = m
        .wait(|msg| match msg {
            ServerMsg::LoginRequired { url } => Some(url.clone()),
            _ => None,
        })
        .await;
    assert!(!browser_sign_in(&url, "3:mallory").await.is_success());
    m.wait(|msg| matches!(msg, ServerMsg::Denied { .. }).then_some(()))
        .await;

    // ── Terminal client: enrollment key instead of a browser ──
    // A's device makes the key; the server gets its secret's hash only.
    let create = |id: &str, label: &str, secret: &str| ClientMsg::CreateKey {
        id: id.into(),
        label: label.into(),
        hours: 1,
        hash: remotesync_coord::keys::hash(secret),
        role: Role::Sender,
        caps: Some(remotesync_coord::caps::Caps::preset(Role::Sender)),
    };
    let refused = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };
    a.client.send(create("0a0b0c0d", "nas", "s1"));
    let why = a.wait(refused).await;
    assert!(why.contains("at least 6"), "{why}");
    a.client.send(create("0a0b0c0d", "lab-nas", "s3cret"));
    let id = a
        .wait(|m| match m {
            ServerMsg::KeyCreated { id } => Some(id.clone()),
            _ => None,
        })
        .await;
    assert_eq!(id, "0a0b0c0d");
    a.client.send(create("1a1b1c1d", "LAB-NAS", "other"));
    let why = a.wait(refused).await;
    assert!(why.contains("already have a key named"), "{why}");
    let enroll = format!("rsk_{id}_s3cret");
    // An app can't use it: apps sign in through GitHub. The key stays
    // unused.
    let mut app = start_device_as(&public, "laptop", Some(enroll.clone()), false);
    let reason = app
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("only a managed device"), "{reason}");
    let mut t = start_device_with_key(&public, "nas", Some(enroll.clone()));
    t.wait(|m| matches!(m, ServerMsg::LoggedIn { .. }).then_some(()))
        .await;
    let (me, caps_key) = t
        .wait(|m| match m {
            ServerMsg::Welcome { me, account, info } => {
                Some(((me.clone(), account.id), info.caps_key.clone()))
            }
            _ => None,
        })
        .await;
    assert_eq!(me.1, 1, "joined the key's account");
    assert_eq!(
        me.0.status,
        DeviceStatus::Approved,
        "one of the account's devices"
    );
    // Single use: a second device can't reuse it.
    let mut t2 = start_device_with_key(&public, "nas2", Some(enroll));
    let reason = t2
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("enrollment key"), "{reason}");
    assert_eq!(me.0.role, Role::Sender, "the key's role");
    // A device signed in with a key can't make keys (nor can any device
    // of a service account): only user devices.
    t.client.send(create("2a2b2c2d", "lab-nas-2", "s4"));
    let why = t.wait(refused).await;
    assert!(why.contains("user device"), "{why}");

    // ── Capabilities: the key's, signed by the server ──
    use remotesync_coord::caps::Caps;
    let server_key: [u8; 32] = remotesync_coord::ids::parse_hex(&caps_key.unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let signed = |d: &remotesync_coord::proto::DeviceInfo| {
        d.caps.as_ref().unwrap().open(&server_key).unwrap().caps
    };
    assert_eq!(signed(&me.0), Caps::preset(Role::Sender));
    // Not changed by the device itself, nor by another account...
    let more = Caps {
        send: true,
        receive: true,
        ..Caps::default()
    };
    let tk = t.key();
    let set = || ClientMsg::SetCaps {
        key: tk.clone(),
        caps: more.clone(),
    };
    t.client.send(set());
    let why = t.wait(refused).await;
    assert!(why.contains("sponsor"), "{why}");
    c.client.send(set());
    let why = c.wait(refused).await;
    assert!(why.contains("sponsor"), "{why}");
    // ...but by its sponsor: the account's full device. The device sees
    // its new capabilities, signed.
    a.client.send(set());
    let now = t
        .wait(|m| match m {
            ServerMsg::Devices { devices } => devices
                .iter()
                .find(|d| d.key == tk)
                .filter(|d| d.caps.as_ref().is_some_and(|c| c.open(&server_key).is_ok()))
                .map(signed)
                .filter(|c| *c == more),
            _ => None,
        })
        .await;
    assert_eq!(now, more);
    // Sending and receiving doesn't make it a sponsor: no keys, no
    // capabilities for itself, no approving.
    t.client.send(create("3a3b3c3d", "lab-nas-3", "s5"));
    let why = t.wait(refused).await;
    assert!(why.contains("user device"), "{why}");
    t.client.send(set());
    let why = t.wait(refused).await;
    assert!(why.contains("sponsor"), "{why}");
    // Entries name the account or its collaborators only.
    a.client.send(ClientMsg::SetCaps {
        key: tk.clone(),
        caps: Caps {
            accept: remotesync_coord::caps::Accept::Selection(vec![
                remotesync_coord::caps::Entry {
                    who: remotesync_coord::caps::Who::Person(2),
                    gets: Default::default(),
                    extra: Default::default(),
                },
            ]),
            ..more.clone()
        },
    });
    let why = a.wait(refused).await;
    assert!(why.contains("Not a collaborator"), "{why}");

    // ── An admin takes a managed device over ──
    // Charlie (account 2) enrolls one.
    c.client.send(ClientMsg::CreateKey {
        id: "4a4b4c4d".into(),
        label: "charlies-box".into(),
        hours: 1,
        hash: remotesync_coord::keys::hash("s6"),
        role: Role::Both,
        caps: Some(Caps::preset(Role::Receiver)),
    });
    c.wait(|m| matches!(m, ServerMsg::KeyCreated { .. }).then_some(()))
        .await;
    let mut boxed = start_device_with_key(&public, "charlies-box", Some("rsk_4a4b4c4d_s6".into()));
    boxed
        .wait(|m| matches!(m, ServerMsg::Welcome { .. }).then_some(()))
        .await;
    let bk = boxed.key();
    // Ann becomes an owner: her user device is sent the managed ones.
    running
        .app
        .admin(remotesync_server::admin::Request::SetOwner {
            account: 1,
            owner: true,
        })
        .unwrap();
    a.wait(|m| match m {
        ServerMsg::Managed { accounts } => accounts
            .iter()
            .any(|c| c.account.id == 2 && c.devices.iter().any(|d| d.key == bk))
            .then_some(()),
        _ => None,
    })
    .await;
    // The device itself can't take anything over; Ann can.
    t.client.send(ClientMsg::TakeOver { key: bk.clone() });
    let why = t.wait(refused).await;
    assert!(why.contains("user device"), "{why}");
    a.client.send(ClientMsg::TakeOver { key: bk.clone() });
    // It comes back on Ann's account.
    let back_on = boxed
        .wait(|m| match m {
            ServerMsg::Welcome { account, .. } => Some(account.id),
            _ => None,
        })
        .await;
    assert_eq!(back_on, 1);
    // Charlie no longer sponsors it.
    c.client.send(ClientMsg::SetCaps {
        key: bk.clone(),
        caps: Caps::preset(Role::Both),
    });
    let why = c.wait(refused).await;
    assert!(why.contains("sponsor"), "{why}");
    boxed.client.stop();

    // ── The administrator: a service account, and a key for it ──
    use remotesync_server::admin::Request;
    let made = running
        .app
        .admin(Request::CreateService {
            name: "nasd".into(),
        })
        .unwrap();
    assert!(made.contains("@nasd"), "{made}");
    let svc = running.app.db.account_by_login("nasd").unwrap().unwrap();
    let issued = running
        .app
        .admin(Request::CreateKey {
            account: svc.id,
            name: "spectrometer-1".into(),
            hours: 0,
            role: Role::Sender,
            manage: false,
        })
        .unwrap();
    let key = issued.split_whitespace().next().unwrap().to_string();
    assert!(remotesync_coord::keys::parse(&key).is_some(), "{issued}");
    let listed = running
        .app
        .admin(Request::Keys { account: svc.id })
        .unwrap();
    assert!(listed.contains("spectrometer-1") && listed.contains("sender"));
    let mut inst = start_device_with_key(&public, "spectro", Some(key));
    let (inst_me, inst_acct) = inst
        .wait(|m| match m {
            ServerMsg::Welcome { me, account, .. } => Some((me.clone(), account.clone())),
            _ => None,
        })
        .await;
    assert_eq!((inst_acct.id, inst_me.role), (svc.id, Role::Sender));
    inst.client.send(create("3a3b3c3d", "another-key", "s5"));
    let why = inst.wait(refused).await;
    assert!(why.contains("administrator"), "{why}");
    // Revoked by name, the key is gone.
    running
        .app
        .admin(Request::CreateKey {
            account: svc.id,
            name: "spare-key".into(),
            hours: 1,
            role: Role::Both,
            manage: false,
        })
        .unwrap();
    let gone = running
        .app
        .admin(Request::RevokeKey {
            account: svc.id,
            key: "SPARE-KEY".into(),
        })
        .unwrap();
    assert!(gone.contains("Revoked"), "{gone}");
    assert!(running.app.db.keys(svc.id).unwrap().is_empty());

    // ── A removes B: B is told, and dropped from the list ──
    a.client.send(ClientMsg::Remove { key: b_key.clone() });
    let reason = b
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("removed"), "{reason}");
    a.wait(|m| devices(m).filter(|d| d.iter().all(|x| x.key != b_key)))
        .await;
}

/// A TCP proxy to `upstream` that can stop forwarding on the connections it
/// carries, without closing them: what a network change does to a
/// connection, unnoticed by either end. Connections made after a freeze
/// are forwarded.
async fn freezable_proxy(
    upstream: std::net::SocketAddr,
) -> (String, Arc<Mutex<Vec<Arc<std::sync::atomic::AtomicBool>>>>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let carried: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Arc::default();
    let all = carried.clone();
    tokio::spawn(async move {
        while let Ok((down, _)) = listener.accept().await {
            let Ok(up) = tokio::net::TcpStream::connect(upstream).await else {
                continue;
            };
            let frozen = Arc::new(AtomicBool::new(false));
            all.locked().push(frozen.clone());
            let (dr, dw) = down.into_split();
            let (ur, uw) = up.into_split();
            for (mut from, mut to, frozen) in [
                (
                    Box::new(dr) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                    Box::new(uw) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
                    frozen.clone(),
                ),
                (Box::new(ur), Box::new(dw), frozen),
            ] {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    while let Ok(n) = from.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if frozen.load(Ordering::Relaxed) {
                            continue; // dropped, as on a network that is gone
                        }
                        if to.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (url, carried)
}

/// After a network change, the connection to the server may be dead with
/// neither end knowing. A check (`Client::check_connection`) finds out
/// within seconds rather than after the 75-s silence limit, and the client
/// connects again; on a live connection, a check changes nothing.
#[tokio::test]
async fn a_checked_connection_that_died_is_replaced_at_once() {
    use std::sync::atomic::Ordering;
    let (_srv, url) = server().await;
    let upstream = url.trim_start_matches("http://").parse().unwrap();
    let (proxy, carried) = freezable_proxy(upstream).await;
    let mut d = start_device(&proxy, "laptop");
    d.wait(|_| Some(())).await; // connected: the server has spoken

    // A live connection: the check passes, nothing reconnects.
    d.client.check_connection();
    let quiet = tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            if let Event::Disconnected { error } = d.events.recv().await.expect("client stopped") {
                return error;
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "a live connection was dropped: {quiet:?}");

    // The network changes: the connection carries nothing any more.
    for f in carried.locked().iter() {
        f.store(true, Ordering::Relaxed);
    }
    let t = std::time::Instant::now();
    d.client.check_connection();
    let error = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Event::Disconnected { error } = d.events.recv().await.expect("client stopped") {
                return error;
            }
        }
    })
    .await
    .expect("the dead connection was not noticed");
    assert!(error.contains("network changed"), "{error}");
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "took {:?}",
        t.elapsed()
    );
    // And it is back, on a new connection.
    d.wait(|_| Some(())).await;
}
