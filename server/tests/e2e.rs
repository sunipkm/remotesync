//! The whole system in one process: server + relay, and devices that sign
//! in (which makes them the account's devices), are introduced, and
//! connect through the relay.

// Test code: unwrap, expect and panic say what failed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use remotesync_net::Locked;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_coord::client::{Client, Config as ClientConfig, Event};
use remotesync_coord::proto::{ClientMsg, DeviceInfo, DeviceStatus, Role, ServerMsg};
use remotesync_net::identity::Identity;
use remotesync_net::remote::{PeerAddr, Remote, RemoteConfig, hex};
use remotesync_net::transport::Kind;
use remotesync_server::{App, auth, config, db::Db};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The relay on the API's own listener, as deployed.
async fn server() -> (remotesync_server::Running, String) {
    server_full(Db::memory().unwrap(), None).await
}

async fn server_full(
    db: Db,
    admin_socket: Option<std::path::PathBuf>,
) -> (remotesync_server::Running, String) {
    server_with(db, admin_socket, None).await
}

async fn server_with(
    db: Db,
    admin_socket: Option<std::path::PathBuf>,
    github: Option<config::GitHub>,
) -> (remotesync_server::Running, String) {
    // Before the first client, whichever test runs first.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let api = free_port();
    let public = format!("http://127.0.0.1:{api}");
    let cfg = config::Config {
        public_url: public.clone(),
        listen: format!("127.0.0.1:{api}").parse().unwrap(),
        database: "unused".into(),
        cert: None,
        key: None,
        github,
        relay: Some(config::Relay {
            url: public.clone(),
            quic_listen: None,
            client_rate: None,
            punch_listen: Some(vec!["127.0.0.1:0".parse().unwrap(); 2]),
        }),
        limits: Default::default(),
        admin_socket,
        releases: String::new(),
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec!["mallory".into()],
        owners: vec!["ann".into()],
        ..Default::default()
    });
    let app = App::new(cfg, db, provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

struct Device {
    id: Arc<Identity>,
    client: Client,
    events: UnboundedReceiver<Event>,
    _dir: tempfile::TempDir,
}

impl Device {
    fn key(&self) -> String {
        hex(&self.id.public_key())
    }

    /// Waits for a server message matching `f`.
    async fn wait<T>(&mut self, mut f: impl FnMut(&ServerMsg) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Event::Server(m) = self.events.recv().await.expect("client stopped")
                    && let Some(t) = f(&m)
                {
                    return t;
                }
            }
        })
        .await
        .expect("timed out waiting for the server")
    }
}

fn start_device(server: &str, name: &str) -> Device {
    start_device_with_key(server, name, None)
}

fn start_device_with_key(server: &str, name: &str, enroll_key: Option<String>) -> Device {
    // A key enrolls a managed device: remotesync-cli.
    let cli = enroll_key.is_some();
    start_device_as(server, name, enroll_key, cli)
}

fn start_device_as(server: &str, name: &str, enroll_key: Option<String>, cli: bool) -> Device {
    let dir = tempfile::tempdir().unwrap();
    let id = Arc::new(Identity::load_or_create(dir.path()).unwrap());
    let (client, events) = Client::spawn(
        ClientConfig {
            server: server.into(),
            name: name.into(),
            platform: "test".into(),
            cli,
            host: false,
            asleep: Default::default(),
            away: Default::default(),
            session: None,
            enroll_key,
            login_with: None,
            server_key: None,
            tls: None,
        },
        id.clone(),
    );
    Device {
        id,
        client,
        events,
        _dir: dir,
    }
}

/// Plays the browser: opens the sign-in link and "signs in" as `who`.
async fn browser_sign_in(url: &str, who: &str) -> reqwest::StatusCode {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = http.get(url).send().await.unwrap();
    let to = r.headers()["location"].to_str().unwrap().to_string();
    http.get(format!("{to}{who}"))
        .send()
        .await
        .unwrap()
        .status()
}

/// Signs a device in as `who`; returns its session token (which also
/// admits it to the relay).
async fn sign_in(d: &mut Device, who: &str) -> String {
    let url = d
        .wait(|m| match m {
            ServerMsg::LoginRequired { url } => Some(url.clone()),
            _ => None,
        })
        .await;
    assert!(browser_sign_in(&url, who).await.is_success());
    let session = d
        .wait(|m| match m {
            ServerMsg::LoggedIn { session } => Some(session.clone()),
            _ => None,
        })
        .await;
    d.wait(|m| matches!(m, ServerMsg::Welcome { .. }).then_some(()))
        .await;
    session
}

async fn remote(
    d: &Device,
    relay: &str,
    token: &str,
    allow: Arc<Mutex<HashSet<[u8; 32]>>>,
) -> Remote {
    remote_with(d, relay, token, allow, false).await
}

async fn remote_with(
    d: &Device,
    relay: &str,
    token: &str,
    allow: Arc<Mutex<HashSet<[u8; 32]>>>,
    relay_only: bool,
) -> Remote {
    Remote::bind(
        &d.id,
        RemoteConfig {
            relay_url: Some(relay.into()),
            relay_token: Some(token.into()),
            relay_quic_port: None,
            port: 0,
            loopback: true,
            relay_only,
            alpns: vec![b"remotesync/1".to_vec()],
            local: None,
            punched: false,
        },
        Arc::new(move |k| allow.locked().contains(k)),
    )
    .await
    .unwrap()
}

fn devices(m: &ServerMsg) -> Option<Vec<DeviceInfo>> {
    match m {
        ServerMsg::Devices { devices } => Some(devices.clone()),
        _ => None,
    }
}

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

/// `remotesync-server revoke` goes through the running server's admin
/// socket: the account's devices are cut off the API and the relay at once.
#[tokio::test(flavor = "multi_thread")]
async fn admin_revoke_cuts_off_at_once() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("admin.sock");
    let (running, public) = server_full(
        Db::open(&dir.path().join("server.db")).unwrap(),
        Some(sock.clone()),
    )
    .await;
    let relay_url = running.app.info.relay_url.clone().unwrap();

    // X (account ann) and D (account dan), reachable only through the relay.
    let mut x = start_device(&public, "x-ray");
    let x_tok = sign_in(&mut x, "1:ann").await;
    let mut d = start_device(&public, "delta");
    let d_tok = sign_in(&mut d, "2:dan").await;
    let x_allow = Arc::new(Mutex::new(HashSet::from([d.id.public_key()])));
    let d_allow = Arc::new(Mutex::new(HashSet::from([x.id.public_key()])));
    let rx = remote_with(&x, &relay_url, &x_tok, x_allow, true).await;
    let rd = remote_with(&d, &relay_url, &d_tok, d_allow, true).await;
    assert!(rx.online(Duration::from_secs(10)).await);
    assert!(rd.online(Duration::from_secs(10)).await);
    tokio::spawn({
        let rx = rx.clone();
        async move {
            while let Some(r) = rx.accept().await {
                let Ok(mut s) = r else { continue };
                tokio::spawn(async move {
                    let mut b = [0u8; 1];
                    if s.read_exact(&mut b).await.is_ok() {
                        let _ = s.write_all(&b).await;
                        s.finish().await;
                    }
                });
            }
        }
    });
    let x_addr = PeerAddr {
        direct: vec![],
        ..rx.addr()
    };
    rd.add_peer(&x_addr).unwrap();
    let mut s = rd.connect(&x.id.public_key()).await.unwrap();
    assert_eq!(s.kind(), Kind::Relay);
    s.write_all(b"1").await.unwrap();
    let mut b = [0u8; 1];
    s.read_exact(&mut b).await.unwrap();
    s.finish().await;

    // The admin command (`remotesync-server revoke ann`), through the socket.
    let t = std::time::Instant::now();
    let ann = running.app.db.account_by_login("ann").unwrap().unwrap();
    let revoke = remotesync_server::admin::Request::RevokeAccount { account: ann.id };
    #[cfg(unix)]
    let said = remotesync_server::admin::ask(&sock, Some(revoke))
        .await
        .unwrap()
        .expect("the server answers on its admin socket")
        .1
        .unwrap();
    // No admin socket off Unix: the same action, straight to the server.
    #[cfg(not(unix))]
    let said = running.app.admin(revoke).unwrap();
    assert!(said.contains("@ann"), "{said}");

    let reason = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Server(ServerMsg::Denied { reason }) = x.events.recv().await.unwrap() {
                return reason;
            }
        }
    })
    .await
    .expect("X wasn't cut off");
    assert!(reason.contains("administrator"), "{reason}");
    eprintln!("cut off after {:?}", t.elapsed());

    // The relay dropped X and won't take it back: D can't reach it.
    let again = tokio::time::timeout(Duration::from_secs(10), async {
        let mut s = rd.connect(&x.id.public_key()).await?;
        s.write_all(b"2").await?;
        let mut b = [0u8; 1];
        s.read_exact(&mut b).await?;
        anyhow::Ok(())
    })
    .await;
    assert!(
        !matches!(again, Ok(Ok(()))),
        "X still reachable through the relay"
    );

    // D, of another account, is untouched.
    assert!(running.app.db.session(&d_tok).unwrap().is_some());
    rx.close().await;
    rd.close().await;
    drop(running);
}

/// The admin screen's socket: a live view, and actions that act at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn admin_socket_shows_and_acts() {
    use remotesync_server::admin::{Request, Response, Snapshot, encode};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncBufReadExt;

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run/admin.sock");
    let (_running, public) = server_full(Db::memory().unwrap(), Some(sock.clone())).await;
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "socket is owner-only");

    let mut x = start_device(&public, "x-ray");
    sign_in(&mut x, "1:ann").await;

    let s = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let mut lines = tokio::io::BufReader::new(r).lines();
    let mut next = async || -> Response {
        let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&l).unwrap()
    };
    w.write_all(&encode(&Request::Subscribe).unwrap())
        .await
        .unwrap();
    let snap: Snapshot = loop {
        if let Response::Snapshot(s) = next().await
            && !s.connections.is_empty()
        {
            break s;
        }
    };
    let ann = &snap.accounts[0];
    assert_eq!(ann.login, "ann");
    // Statistics: totals since start (no names), and the machine.
    let st = &snap.stats.since_start;
    assert!(st.connections >= 1 && st.sign_ins >= 1, "{st:?}");
    assert_eq!(snap.stats.devices_now, 1);
    assert!(snap.stats.system.cpus >= 1);
    assert_eq!(ann.devices[0].connections, 1);
    assert_eq!(snap.connections[0].ip, "127.0.0.1");

    // An unknown device: refused, and said so.
    w.write_all(&encode(&Request::RemoveDevice { key: "00".into() }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Done { ok, .. } = next().await {
            assert!(!ok);
            break;
        }
    }

    // Revoke: the device is told at once and its connection is gone.
    w.write_all(&encode(&Request::RevokeAccount { account: ann.id }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Done { ok, message } = next().await {
            assert!(ok, "{message}");
            break;
        }
    }
    x.wait(|m| matches!(m, ServerMsg::Denied { .. }).then_some(()))
        .await;
    loop {
        if let Response::Snapshot(s) = next().await {
            assert!(s.connections.is_empty());
            break;
        }
    }

    // Delete: the account is gone from the view.
    w.write_all(&encode(&Request::DeleteAccount { account: ann.id }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Snapshot(s) = next().await
            && s.accounts.is_empty()
        {
            break;
        }
    }
}

/// A ban removes the account and its devices at once, and keeps it out:
/// signing in again through GitHub is refused, until the ban is lifted.
#[tokio::test(flavor = "multi_thread")]
async fn banned_accounts_are_cut_off_and_stay_out() {
    use remotesync_server::admin::Request;
    let (running, public) = server().await;
    let mut d = start_device(&public, "eve-laptop");
    sign_in(&mut d, "5:eve").await;
    running.app.admin(Request::Ban { account: 5 }).unwrap();
    let reason = d
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("banned"), "{reason}");
    assert!(running.app.db.account(5).unwrap().is_none());
    assert_eq!(running.app.db.bans().unwrap()[0].login, "eve");

    // Back through the browser, even under another name: refused.
    let mut again = start_device(&public, "eve-desktop");
    let url = again
        .wait(|m| match m {
            ServerMsg::LoginRequired { url } => Some(url.clone()),
            _ => None,
        })
        .await;
    assert!(!browser_sign_in(&url, "5:eve-renamed").await.is_success());
    let reason = again
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("banned"), "{reason}");

    running.app.admin(Request::Unban { account: 5 }).unwrap();
    let mut back = start_device(&public, "eve-laptop");
    sign_in(&mut back, "5:eve").await;
}

/// A renewed GitHub token is stored and keeps access. One GitHub rejects
/// (and can't be renewed) ends access with "sign in again", and is
/// dropped; signing in again restores access. Leaving ends it too.
#[tokio::test(flavor = "multi_thread")]
async fn renewed_tokens_keep_access_and_rejected_ones_end_it() {
    use remotesync_server::auth::GhToken;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    let mut d = start_device(&public, "ann-laptop");
    let session = sign_in(&mut d, "6:ann").await;
    let ann = app.db.account(6).unwrap().unwrap();
    let now = remotesync_server::db::now_ms();
    let day = 24 * 3600 * 1000;

    // Renewable: the renewed token is stored, membership confirmed.
    app.db
        .upsert_account(&ann, Some(&GhToken::lasting("renewable")))
        .unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    let due = app.db.accounts_to_check(i64::MAX, i64::MAX).unwrap();
    assert_eq!(due[0].token, GhToken::lasting("renewed"));
    assert!(due[0].checked_ms >= now);
    assert!(app.db.session(&session).unwrap().is_some());

    // Rejected, not renewable: access ends, told to sign in again, and the
    // dead token is dropped (no more checks with it).
    app.db
        .set_gh_token(6, &GhToken::lasting("expired"))
        .unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
    let reason = d
        .wait(|m| match m {
            ServerMsg::Denied { reason } | ServerMsg::Error { message: reason } => {
                Some(reason.clone())
            }
            _ => None,
        })
        .await;
    assert!(reason.contains("Sign in again"), "{reason}");
    assert!(
        app.db
            .accounts_to_check(i64::MAX, i64::MAX)
            .unwrap()
            .is_empty()
    );

    // Signing in again restores access; actually leaving ends it at once.
    let mut again = start_device(&public, "ann-laptop-2");
    let session = sign_in(&mut again, "6:ann").await;
    app.db.set_gh_token(6, &GhToken::lasting("gone")).unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
}

/// Several organizations: an account signs in as a member of any of them,
/// and keeps access while it is a member of one; leaving all of them, or
/// the removal of its last one, ends it.
#[tokio::test(flavor = "multi_thread")]
async fn several_organizations() {
    use remotesync_server::admin::Request;
    use remotesync_server::auth::GhToken;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    let added = app
        .admin_request(Request::AddOrg {
            login: "lab".into(),
        })
        .await
        .unwrap();
    assert!(added.contains("Added lab"), "{added}");
    app.admin_request(Request::AddOrg {
        login: "other".into(),
    })
    .await
    .unwrap();
    assert!(
        app.admin_request(Request::AddOrg {
            login: "lab".into()
        })
        .await
        .is_err(),
        "already there"
    );
    let ids: Vec<u64> = app.db.orgs().unwrap().iter().map(|o| o.id).collect();
    let (lab, other) = (ids[0], ids[1]);
    let orgs = remotesync_server::auth::org_names(&app.provider.orgs()).unwrap();
    assert!(orgs.contains("lab") && orgs.contains("other"), "{orgs}");

    // Signed in as a member of both: both recorded.
    let mut d = start_device(&public, "ann-laptop");
    let session = sign_in(&mut d, "6:ann").await;
    let mut m: Vec<u64> = app.db.memberships(6).unwrap().iter().map(|m| m.0).collect();
    m.sort();
    let mut both = vec![lab, other];
    both.sort();
    assert_eq!(m, both);

    // Leaving one: access stays, the record follows.
    let ann = app.db.account(6).unwrap().unwrap();
    let token = |t: String| GhToken::lasting(&t);
    app.db
        .upsert_account(&ann, Some(&token(format!("member-of:{lab}"))))
        .unwrap();
    app.db.set_checked_ms(6, 0).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_some());
    let m: Vec<u64> = app.db.memberships(6).unwrap().iter().map(|m| m.0).collect();
    assert_eq!(m, [lab]);

    // Removing an organization that isn't its last one changes nothing.
    let removed = app
        .admin_request(Request::RemoveOrg {
            login: "Other".into(),
        })
        .await
        .unwrap();
    assert!(removed.contains("signed out 0"), "{removed}");
    assert!(app.db.session(&session).unwrap().is_some());

    // Its last one removed: signed out.
    app.admin_request(Request::AddOrg {
        login: "other".into(),
    })
    .await
    .unwrap();
    let removed = app
        .admin_request(Request::RemoveOrg {
            login: "lab".into(),
        })
        .await
        .unwrap();
    assert!(removed.contains("signed out 1"), "{removed}");
    assert!(app.db.session(&session).unwrap().is_none());

    // Leaving every one: signed out at the next check.
    let mut again = start_device(&public, "ann-laptop-2");
    let session = sign_in(&mut again, "6:ann").await;
    app.db.set_gh_token(6, &GhToken::lasting("gone")).unwrap();
    app.db.set_checked_ms(6, 0).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
}

/// The directory lists an organization's members who signed in, to its
/// members, searched page by page; an owner's settings reach the members'
/// devices and are enforced (here: the directory for owners only).
#[tokio::test(flavor = "multi_thread")]
async fn the_directory_and_an_owners_settings() {
    use remotesync_coord::proto::OrgSettings;
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;

    // "ann" is an owner (see `server`), "bob" a member.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let orgs = |owner: bool| {
        move |m: &ServerMsg| match m {
            ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.id == lab && o.admin == owner) => {
                Some(orgs.clone())
            }
            _ => None,
        }
    };
    ann.wait(orgs(true)).await;
    bob.wait(orgs(false)).await;

    let search = |id: u64, query: &str| ClientMsg::Directory {
        id,
        org: lab,
        query: query.into(),
        page: 0,
    };
    let reply = |want: u64| {
        move |m: &ServerMsg| match m {
            ServerMsg::Directory {
                id,
                members,
                more,
                error,
            } if *id == want => Some((members.clone(), *more, error.clone())),
            _ => None,
        }
    };
    bob.client.send(search(1, ""));
    let (members, more, error) = bob.wait(reply(1)).await;
    assert_eq!(error, None);
    assert!(!more);
    let listed: Vec<(&str, bool)> = members
        .iter()
        .map(|m| (m.account.login.as_str(), m.admin))
        .collect();
    assert_eq!(listed, [("ann", true), ("bob", false)]);
    bob.client.send(search(2, "AN"));
    let (members, _, _) = bob.wait(reply(2)).await;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].account.login, "ann");

    // A member doesn't change the settings.
    let owners_only = OrgSettings {
        directory_for_admins: true,
        ..OrgSettings::default()
    };
    bob.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: owners_only.clone(),
    });
    let refused = bob
        .wait(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(refused.contains("requires the Admin role"), "{refused}");

    // An owner does: the members' devices hear, and the rule holds.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: owners_only,
    });
    bob.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.settings.directory_for_admins) => {
            Some(())
        }
        _ => None,
    })
    .await;
    bob.client.send(search(3, ""));
    let (members, _, error) = bob.wait(reply(3)).await;
    assert!(members.is_empty());
    assert!(
        error
            .unwrap_or_default()
            .contains("requires the Admin role")
    );
    ann.client.send(search(4, ""));
    let (members, _, error) = ann.wait(reply(4)).await;
    assert_eq!((members.len(), error), (2, None));
}

/// The organization in `[github] org` becomes a record when the server
/// starts (looked up on GitHub), so an existing server keeps limiting
/// sign-in to its members.
#[tokio::test(flavor = "multi_thread")]
async fn the_configured_organization_is_recorded() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let github = config::GitHub {
        client_id: "id".into(),
        client_secret_file: "unused".into(),
        org: Some("lab".into()),
    };
    let (running, _) = server_with(Db::memory().unwrap(), None, Some(github)).await;
    let app = &running.app;
    for _ in 0..50 {
        if !app.db.orgs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let orgs = app.db.orgs().unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].login, "lab");
    assert_ne!(orgs[0].id, 0, "looked up");
    assert_eq!(app.provider.orgs(), orgs, "and checked by its ID");
}

/// A manager (Manage, protocol 1.4), here a NAS in a service
/// account: it enrolls its fleet with its own keys and configures it,
/// within the fleet only.
#[tokio::test(flavor = "multi_thread")]
async fn a_managing_device_runs_its_fleet_and_nothing_else() {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Who};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let welcome = |m: &ServerMsg| match m {
        ServerMsg::Welcome { me, .. } => Some(me.clone()),
        _ => None,
    };
    let refused = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };
    running
        .app
        .admin(Request::CreateService { name: "lab".into() })
        .unwrap();
    let svc = running.app.db.account_by_login("lab").unwrap().unwrap();
    let key_of = |issued: String| issued.split_whitespace().next().unwrap().to_string();
    let mut nas = start_device_with_key(
        &public,
        "lab-nas",
        Some(key_of(
            running
                .app
                .admin(Request::CreateKey {
                    account: svc.id,
                    name: "lab-nas-key".into(),
                    hours: 1,
                    role: Role::Receiver,
                    manage: true,
                })
                .unwrap(),
        )),
    );
    let nas_me = nas.wait(welcome).await;
    let nas_id = remotesync_coord::ids::device_id(&nas_me).unwrap();
    // A plain managed device beside it, not in its fleet.
    let mut other = start_device_with_key(
        &public,
        "other-box",
        Some(key_of(
            running
                .app
                .admin(Request::CreateKey {
                    account: svc.id,
                    name: "other-key".into(),
                    hours: 1,
                    role: Role::Sender,
                    manage: false,
                })
                .unwrap(),
        )),
    );
    let other_me = other.wait(welcome).await;

    // The NAS creates a key for an instrument: entries name only the fleet.
    let fleet_caps = |gets: Gets| Caps {
        send: true,
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(nas_id.clone()),
            gets,
            extra: Default::default(),
        }]),
        ..Caps::default()
    };
    let create = |id: &str, caps: Caps| ClientMsg::CreateKey {
        id: id.into(),
        label: format!("key-{id}"),
        hours: 1,
        hash: remotesync_coord::keys::hash("s3cret"),
        role: Role::Sender,
        caps: Some(caps),
    };
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            manage: true,
            ..fleet_caps(Gets::default())
        },
    ));
    assert!(nas.wait(refused).await.contains("Manage"));
    // Remote Desktop is the sponsor's to give, as SSH In.
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            desktop: remotesync_coord::caps::Desktop::View,
            ..fleet_caps(Gets::default())
        },
    ));
    assert!(nas.wait(refused).await.contains("Remote Desktop"));
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            accept: Accept::Selection(vec![Entry {
                who: Who::Person(svc.id),
                gets: Gets::default(),
                extra: Default::default(),
            }]),
            send: true,
            ..Caps::default()
        },
    ));
    assert!(nas.wait(refused).await.contains("people"));
    // A capability this server doesn't know (from a newer app): refused,
    // not signed.
    let mut newer = fleet_caps(Gets::default());
    newer.extra.insert("radio".into(), serde_json::json!(true));
    nas.client.send(create("0d0d0d0d", newer));
    assert!(nas.wait(refused).await.contains("radio"));
    nas.client
        .send(create("0f0f0f0f", fleet_caps(Gets::default())));
    nas.wait(|m| matches!(m, ServerMsg::KeyCreated { .. }).then_some(()))
        .await;
    let mut inst = start_device_with_key(&public, "camera-1", Some("rsk_0f0f0f0f_s3cret".into()));
    let inst_me = inst.wait(welcome).await;
    assert_eq!(inst_me.manager.as_deref(), Some(nas_me.key.as_str()));

    // Its fleet: capabilities set; outside it: refused.
    nas.client.send(ClientMsg::SetCaps {
        key: inst_me.key.clone(),
        caps: fleet_caps(Gets {
            stream_in: true,
            ..Gets::default()
        }),
    });
    nas.wait(|m| {
        devices(m).and_then(|ds| {
            ds.iter()
                .find(|d| d.key == inst_me.key)
                .and_then(|d| d.caps.as_ref()?.peek())
                .filter(|b| matches!(&b.caps.accept, Accept::Selection(es) if es[0].gets.stream_in))
        })
    })
    .await;
    nas.client.send(ClientMsg::SetCaps {
        key: other_me.key.clone(),
        caps: fleet_caps(Gets::default()),
    });
    assert!(nas.wait(refused).await.contains("fleet"));
    // Its own: only Accept entries for its fleet.
    let inst_id = remotesync_coord::ids::device_id(&inst_me).unwrap();
    let own = Caps {
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(inst_id),
            gets: Gets {
                stream_in: true,
                ..Gets::default()
            },
            extra: Default::default(),
        }]),
        stream_in: true,
        ..Caps::preset(Role::Receiver)
    };
    nas.client.send(ClientMsg::SetCaps {
        key: nas_me.key.clone(),
        caps: Caps {
            manage: true,
            ..own.clone()
        },
    });
    nas.wait(|m| {
        devices(m).and_then(|ds| {
            ds.iter()
                .find(|d| d.key == nas_me.key)
                .and_then(|d| d.caps.as_ref()?.peek())
                .filter(|b| matches!(&b.caps.accept, Accept::Selection(es) if es.len() == 1))
        })
    })
    .await;
    nas.client.send(ClientMsg::SetCaps {
        key: nas_me.key.clone(),
        caps: Caps {
            manage: true,
            browse: true,
            ..own
        },
    });
    assert!(nas.wait(refused).await.contains("sponsor"));
    // Removing: its fleet only.
    nas.client.send(ClientMsg::Remove {
        key: other_me.key.clone(),
    });
    assert!(nas.wait(refused).await.contains("user device"));
    nas.client.send(ClientMsg::Remove {
        key: inst_me.key.clone(),
    });
    inst.wait(|m| matches!(m, ServerMsg::Denied { .. }).then_some(()))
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

#[tokio::test(flavor = "multi_thread")]
async fn collaborators_see_only_the_devices_that_let_them_in() {
    use remotesync_coord::proto::{Access, Contacts, Guest};
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, public) = server().await;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let mut a = start_device(&public, "alice-laptop");
    sign_in(&mut a, "11:alice").await;
    let mut b = start_device(&public, "bob-desktop");
    sign_in(&mut b, "12:bob").await;

    a.client.send(ClientMsg::Invite {
        login: "bob".into(),
    });
    let alice = b
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_in.first().cloned()))
        .await;
    b.client.send(ClientMsg::Answer {
        account: alice.id,
        accept: true,
    });
    // Bob sees Alice, and her laptop only as chat and offers need it.
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
        })
        .await;
    assert_eq!(seen.name, "");
    assert_eq!(seen.platform, "");
    assert_eq!(seen.last_seen_ms, 0);
    assert!(seen.access.is_none());
    assert!(!seen.cert.is_empty() && seen.user);
    let bob = a
        .wait(|m| contacts(m).and_then(|c| c.accepted.first().map(|x| x.account.clone())))
        .await;

    // Her laptop lets Bob in over SSH: he sees it by name, with that. A
    // person who is not her collaborator is left out.
    a.client.send(ClientMsg::Guests {
        guests: vec![
            Guest {
                account: bob.id,
                access: Access {
                    ssh: true,
                    ports: "5432".into(),
                },
            },
            Guest {
                account: 424242,
                access: Access {
                    ssh: true,
                    ports: String::new(),
                },
            },
        ],
    });
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
                .filter(|d| d.access.is_some())
        })
        .await;
    assert_eq!(seen.name, "alice-laptop");
    assert_eq!(
        seen.access,
        Some(Access {
            ssh: true,
            ports: "5432".into(),
        })
    );

    // Taken back: unnamed again.
    a.client.send(ClientMsg::Guests { guests: vec![] });
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
                .filter(|d| d.access.is_none())
        })
        .await;
    assert_eq!(seen.name, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invitation_waits_for_someone_who_has_not_signed_in() {
    use remotesync_coord::proto::Contacts;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, public) = server().await;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let mut a = start_device(&public, "alice-laptop");
    sign_in(&mut a, "11:alice").await;

    // Carol hasn't signed in: Alice sees the invitation as any other.
    a.client.send(ClientMsg::Invite {
        login: "@carol".into(),
    });
    let carol = a
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_out.first().cloned()))
        .await;
    assert_eq!(carol.login, "carol");
    let id = 1_000_000 + "carol".bytes().map(u64::from).sum::<u64>();
    assert_eq!(carol.id, id);

    // A login GitHub doesn't have is refused.
    a.client.send(ClientMsg::Invite {
        login: "nobody-here".into(),
    });
    let refused = a
        .wait(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(refused.contains("GitHub has no user"), "{refused}");

    // Carol signs in: the invitation is there.
    let mut c = start_device(&public, "carol-desktop");
    sign_in(&mut c, &format!("{id}:carol")).await;
    let from = c
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_in.first().cloned()))
        .await;
    assert_eq!(from.login, "alice");
    c.client.send(ClientMsg::Answer {
        account: from.id,
        accept: true,
    });
    let accepted = a
        .wait(|m| contacts(m).and_then(|c| c.accepted.first().map(|x| x.account.clone())))
        .await;
    assert_eq!(accepted.id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn members_converse_while_they_share_an_organization() {
    use remotesync_coord::proto::{Contacts, OrgSettings};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let error = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };

    // "ann" is an owner (see `server`); "bob" and "cy" are members.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let mut cy = start_device(&public, "cy-laptop");
    sign_in(&mut cy, "8:cy").await;

    // Ann writes to Bob, without an invitation: both see the other.
    ann.client.send(ClientMsg::Converse {
        account: 7,
        org: lab,
    });
    bob.wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.iter().any(|x| x.account.id == 6)))
        .await;
    ann.wait(|m| {
        contacts(m).filter(|c: &Contacts| {
            c.accepted
                .iter()
                .any(|x| x.account.id == 7 && x.org == Some(lab))
        })
    })
    .await;
    // Ann writes to Cy, who keeps her as a collaborator (an invitation):
    // no longer through the organization.
    ann.client.send(ClientMsg::Converse {
        account: 8,
        org: lab,
    });
    cy.wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.iter().any(|x| x.account.id == 6)))
        .await;
    cy.client.send(ClientMsg::Invite {
        login: "ann".into(),
    });
    ann.wait(|m| {
        contacts(m).filter(|c: &Contacts| {
            c.accepted
                .iter()
                .any(|x| x.account.id == 8 && x.org.is_none())
        })
    })
    .await;
    // Not with someone outside the organization.
    ann.client.send(ClientMsg::Converse {
        account: 99,
        org: lab,
    });
    assert!(ann.wait(error).await.contains("is not a member"));

    // By invitation only: refused.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: OrgSettings {
            direct_messages: false,
            ..OrgSettings::default()
        },
    });
    cy.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| !o.settings.direct_messages) => Some(()),
        _ => None,
    })
    .await;
    cy.client.send(ClientMsg::Converse {
        account: 7,
        org: lab,
    });
    assert!(cy.wait(error).await.contains("by invitation only"));

    // The organization goes: so does the conversation with Bob, not the
    // one Cy kept.
    app.admin_request(Request::RemoveOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let left = ann
        .wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.len() == 1))
        .await;
    assert_eq!(left.accepted[0].account.id, 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn members_invite_with_vetting_and_the_first_decision_holds() {
    use remotesync_coord::proto::{Contacts, InviteRequest, OrgRole, OrgSettings, RequestState};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;
    let error = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };
    let invited = |want: u64| {
        move |m: &ServerMsg| match m {
            ServerMsg::Invited { id, pending, error } if *id == want => {
                Some((*pending, error.clone()))
            }
            _ => None,
        }
    };
    let to_decide = |m: &ServerMsg| match m {
        ServerMsg::Requests { to_decide, .. } => Some(to_decide.clone()),
        _ => None,
    };
    let mine = |m: &ServerMsg| match m {
        ServerMsg::Requests { mine, .. } => Some(mine.clone()),
        _ => None,
    };
    let invite = |id: u64, invitee: &str| ClientMsg::InviteMember {
        id,
        org: lab,
        invitee: invitee.into(),
    };

    // "ann" owns the organization on GitHub (see `server`): an Admin.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let mut cy = start_device(&public, "cy-laptop");
    sign_in(&mut cy, "8:cy").await;

    // Without a token, the organization takes no invitations.
    bob.client.send(invite(1, "newbie"));
    let (_, refused) = bob.wait(invited(1)).await;
    assert!(refused.unwrap_or_default().contains("no token"));
    // Only an owner's token is kept.
    assert!(
        app.admin_request(Request::OrgToken {
            login: "lab".into(),
            token: Some("someone".into()),
        })
        .await
        .is_err()
    );
    app.admin_request(Request::OrgToken {
        login: "lab".into(),
        token: Some("owner:ann".into()),
    })
    .await
    .unwrap();

    // Vetted (the default): Bob's invitation waits, and Ann sees it.
    bob.client.send(invite(2, "newbie"));
    assert_eq!(bob.wait(invited(2)).await, (true, None));
    let waiting: Vec<InviteRequest> = ann
        .wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| !r.is_empty()))
        .await;
    assert_eq!(waiting[0].invitee, "newbie");
    assert_eq!(waiting[0].from.login, "bob");
    let request = waiting[0].id;

    // Ann makes Cy an Inviter: Cy sees it too.
    ann.client.send(ClientMsg::SetRole {
        org: lab,
        account: 8,
        role: Some(OrgRole::Inviter),
    });
    cy.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.inviter) => Some(()),
        _ => None,
    })
    .await;
    cy.wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| r.iter().any(|x| x.id == request)))
        .await;
    // A member doesn't change roles.
    bob.client.send(ClientMsg::SetRole {
        org: lab,
        account: 7,
        role: Some(OrgRole::Admin),
    });
    assert!(bob.wait(error).await.contains("requires the Admin role"));

    // Ann approves; Cy, deciding after her, is told so.
    ann.client.send(ClientMsg::Decide {
        request,
        approve: true,
    });
    let sent = bob
        .wait(|m| {
            mine(m).and_then(|r: Vec<InviteRequest>| {
                r.into_iter()
                    .find(|x| matches!(x.state, RequestState::Sent { .. }))
            })
        })
        .await;
    assert!(matches!(sent.state, RequestState::Sent { by } if by.login == "ann"));
    cy.client.send(ClientMsg::Decide {
        request,
        approve: false,
    });
    assert_eq!(cy.wait(error).await, "Already approved by @ann");
    // And it's gone from her list.
    cy.wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| r.is_empty()))
        .await;

    // An Inviter's own invitation needs no vetting.
    cy.client.send(invite(3, "friend@example.org"));
    assert_eq!(cy.wait(invited(3)).await, (false, None));

    // An approved invitation GitHub refuses: the member who asked sees why.
    bob.client.send(invite(4, "refused-one"));
    assert_eq!(bob.wait(invited(4)).await, (true, None));
    let r = ann
        .wait(|m| {
            to_decide(m).and_then(|r: Vec<InviteRequest>| {
                r.into_iter().find(|x| x.invitee == "refused-one")
            })
        })
        .await;
    ann.client.send(ClientMsg::Decide {
        request: r.id,
        approve: true,
    });
    assert!(ann.wait(error).await.contains("GitHub rejected"));
    bob.wait(|m| {
        mine(m).and_then(|r: Vec<InviteRequest>| {
            r.into_iter()
                .find(|x| matches!(x.state, RequestState::Failed { .. }))
        })
    })
    .await;

    // Open: a member's invitation is sent at once.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: OrgSettings {
            vetted: false,
            ..OrgSettings::default()
        },
    });
    bob.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| !o.settings.vetted) => Some(()),
        _ => None,
    })
    .await;
    bob.client.send(invite(5, "another"));
    assert_eq!(bob.wait(invited(5)).await, (false, None));

    // Collaborators only within an organization; an Admin is marked.
    bob.client.send(ClientMsg::Invite {
        login: "stranger".into(),
    });
    assert!(
        bob.wait(error)
            .await
            .contains("is not a member of your organizations")
    );
    bob.client.send(ClientMsg::Converse {
        account: 6,
        org: lab,
    });
    bob.wait(|m| match m {
        ServerMsg::Contacts { contacts } => {
            let c: &Contacts = contacts;
            c.accepted
                .iter()
                .find(|x| x.account.id == 6 && x.admin)
                .map(|_| ())
        }
        _ => None,
    })
    .await;
}
