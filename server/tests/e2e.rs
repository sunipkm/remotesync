//! The whole system in one process: server + relay, and devices that sign
//! in, get approved, are introduced, and connect through the relay.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_coord::client::{Client, Config as ClientConfig, Event};
use remotesync_coord::endorse::{Endorsement, trusted};
use remotesync_coord::proto::{ClientMsg, DeviceInfo, DeviceStatus, ServerMsg};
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

async fn server() -> (remotesync_server::Running, String) {
    let api = free_port();
    let relay = free_port();
    let public = format!("http://127.0.0.1:{api}");
    let cfg = config::Config {
        public_url: public.clone(),
        listen: format!("127.0.0.1:{api}").parse().unwrap(),
        database: "unused".into(),
        behind_cloudflare: false,
        github: None,
        relay: Some(config::Relay {
            url: format!("http://127.0.0.1:{relay}"),
            listen: format!("127.0.0.1:{relay}").parse().unwrap(),
            cert: None,
            key: None,
            quic_listen: None,
            client_rate: None,
        }),
        limits: Default::default(),
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec!["mallory".into()],
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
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
    let dir = tempfile::tempdir().unwrap();
    let id = Arc::new(Identity::load_or_create(dir.path()).unwrap());
    let (client, events) = Client::spawn(
        ClientConfig {
            server: server.into(),
            name: name.into(),
            platform: "test".into(),
            session: None,
            enroll_key,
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
    Remote::bind(
        &d.id,
        RemoteConfig {
            relay_url: Some(relay.into()),
            relay_token: Some(token.into()),
            relay_quic_port: None,
            port: 0,
            loopback: true,
            relay_only: false,
        },
        Arc::new(move |k| allow.lock().unwrap().contains(k)),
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

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_approve_introduce_relay_and_remove() {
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
    let ra = remote(&a, &relay_url, &a_relay, a_allow.clone()).await;
    assert!(
        ra.online(Duration::from_secs(10)).await,
        "A attached to the relay"
    );
    a.client.send(ClientMsg::Presence { addr: ra.addr() });

    // ── B: same account, starts pending ──
    let mut b = start_device(&public, "bravo");
    let b_relay = sign_in(&mut b, "1:ann").await;
    let b_key = b.key();
    let pending = a
        .wait(|m| {
            devices(m).filter(|d| {
                d.iter()
                    .any(|x| x.key == b_key && x.status == DeviceStatus::Pending)
            })
        })
        .await;
    // A trusts only itself so far: B isn't trusted until endorsed.
    let anchors: HashSet<String> = [a.key()].into();
    assert!(!trusted(1, &pending, &anchors).contains(&b_key));

    // (In the app, A and B compare a pairing code here.) A endorses B.
    let e = Endorsement::sign(1, &b.id.public_key(), &a.id.public_key(), 1, |m| {
        a.id.sign(m)
    })
    .unwrap();
    a.client.send(ClientMsg::Approve { endorsement: e });
    let listed = b
        .wait(|m| {
            devices(m).filter(|d| {
                d.iter()
                    .any(|x| x.key == b_key && x.status == DeviceStatus::Approved)
            })
        })
        .await;
    // Any device trusting A now trusts B, by the chain alone.
    assert!(trusted(1, &listed, &anchors).contains(&b_key));

    // ── B on the relay; A asks to be introduced ──
    let b_allow = Arc::new(Mutex::new(HashSet::from([a.id.public_key()])));
    a_allow.lock().unwrap().insert(b.id.public_key());
    let rb = remote(&b, &relay_url, &b_relay, b_allow).await;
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
    // Force the relay path: drop B's direct addresses.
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
    assert!(err.contains("not allowed"), "{err}");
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
    a.client.send(ClientMsg::CreateKey {
        label: "nas".into(),
        uses: 1,
        hours: 1,
    });
    let enroll = a
        .wait(|m| match m {
            ServerMsg::KeyCreated { key, .. } => Some(key.clone()),
            _ => None,
        })
        .await;
    let mut t = start_device_with_key(&public, "nas", Some(enroll.clone()));
    t.wait(|m| matches!(m, ServerMsg::LoggedIn { .. }).then_some(()))
        .await;
    let me = t
        .wait(|m| match m {
            ServerMsg::Welcome { me, account, .. } => Some((me.clone(), account.id)),
            _ => None,
        })
        .await;
    assert_eq!(me.1, 1, "joined the key's account");
    assert_eq!(me.0.status, DeviceStatus::Pending, "still needs approval");
    // Single use: a second device can't reuse it.
    let mut t2 = start_device_with_key(&public, "nas2", Some(enroll));
    let reason = t2
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("enrollment key"), "{reason}");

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
