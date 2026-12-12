//! The app engine with an account: real `Node`s against an in-process
//! server and relay. No mDNS and no LAN addresses: everything goes through
//! the account (iroh).

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::account::Status;
use remotesync_core::chat;
use remotesync_core::config::Relation;
use remotesync_core::node::{Answer, Node, SyncOpts, Target, TransferState, UiEvent};
use remotesync_server::{App, auth, config, db::Db};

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
        cert: None,
        key: None,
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
        admin_socket: None,
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

struct Dev {
    node: Arc<Node>,
    dir: tempfile::TempDir,
}

/// A device; with `accept`, it says yes to every file offer (its user).
fn device(name: &str, accept: bool) -> Dev {
    let dir = tempfile::tempdir().unwrap();
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.lock().unwrap();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    if accept {
        let n = Arc::downgrade(&node);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let Some(node) = n.upgrade() else { return };
                let ids: Vec<u64> = node.prompts.lock().unwrap().iter().map(|p| p.id).collect();
                for id in ids {
                    node.answer(id, Answer::Accept(None));
                }
            }
        });
    }
    Dev { node, dir }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sign_in(d: &Dev, server: &str, who: &str) {
    d.node.sign_in(server).unwrap();
    let mut url = None;
    until("sign-in link", || {
        if let Status::SignIn(u) = &d.node.account.lock().unwrap().status {
            url = Some(u.clone());
        }
        url.is_some()
    })
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = http.get(url.unwrap()).send().await.unwrap();
    let to = r.headers()["location"].to_str().unwrap().to_string();
    assert!(
        http.get(format!("{to}{who}"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    until("signed in with a remote endpoint", || {
        let st = d.node.account.lock().unwrap();
        st.status == Status::Online && st.remote().is_some()
    })
    .await;
}

fn key(d: &Dev) -> String {
    d.node
        .identity
        .public_key()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn relation(d: &Dev, id: &str) -> Option<Relation> {
    d.node.config.lock().unwrap().relation(id)
}

fn account_id(d: &Dev) -> u64 {
    d.node.account.lock().unwrap().account.as_ref().unwrap().id
}

/// The whole Parsec-style flow, through the account only (iroh): devices
/// join by signing in, collaborators accept each other, a file offered to
/// a person is taken by the first of their devices to accept, chat is
/// copied to the sender's other devices, and a removed device is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_collaborators_offers_chat_copies_and_removal() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;

    // Ann's laptop and desktop; Dan's laptop and phone (Dan answers by
    // hand below).
    let a = device("ann-laptop", true);
    let b = device("ann-desktop", true);
    let d1 = device("dan-laptop", false);
    let d2 = device("dan-phone", false);

    // ── Signing in is enough: A and B are each other's devices ──
    sign_in(&a, &server, "1:ann").await;
    sign_in(&b, &server, "1:ann").await;
    until("A has B as its device", || {
        relation(&a, b.node.id()) == Some(Relation::Device)
    })
    .await;
    until("B has A as its device", || {
        relation(&b, a.node.id()) == Some(Relation::Device)
    })
    .await;
    // A was already signed in, so B joining is announced there.
    until("A told about B", || {
        a.node
            .ui_events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, UiEvent::NewDevice { name, .. } if name == "ann-desktop"))
    })
    .await;

    // ── Collaborators: Ann adds Dan, Dan accepts ──
    sign_in(&d1, &server, "2:dan").await;
    sign_in(&d2, &server, "2:dan").await;
    a.node.invite_contact("dan").unwrap();
    until("Dan sees the request", || {
        !d1.node
            .account
            .lock()
            .unwrap()
            .contacts
            .invites_in
            .is_empty()
    })
    .await;
    d1.node.answer_invite(account_id(&a), true).unwrap();
    for (who, dev) in [("A", &d1), ("A", &d2)] {
        until(
            &format!("{who} has {} as a collaborator's device", dev.node.name()),
            || relation(&a, dev.node.id()) == Some(Relation::Contact),
        )
        .await;
    }
    until("B has Dan's devices too", || {
        relation(&b, d1.node.id()) == Some(Relation::Contact)
    })
    .await;
    until("Dan has Ann's devices", || {
        relation(&d1, a.node.id()) == Some(Relation::Contact)
    })
    .await;
    until("Dan's devices online for A", || {
        a.node.online_via_account(d1.node.id()) && a.node.online_via_account(d2.node.id())
    })
    .await;

    // ── A file offered to Dan: both his devices ask, the laptop takes it ──
    let dan = account_id(&d1).to_string();
    let src = a.dir.path().join("plan.txt");
    std::fs::write(&src, b"the plan").unwrap();
    let t = a.node.start_push(
        Target::Person(dan.clone()),
        vec![src],
        None,
        SyncOpts::default(),
    );
    until("both of Dan's devices ask", || {
        !d1.node.prompts.lock().unwrap().is_empty() && !d2.node.prompts.lock().unwrap().is_empty()
    })
    .await;
    let on_laptop = d1.node.prompts.lock().unwrap()[0].id;
    d1.node.answer(on_laptop, Answer::Accept(None));
    until("offer finished", || t.is_finished()).await;
    match t.state() {
        TransferState::Done(_) => {}
        other => panic!("offer failed: {other:?}"),
    }
    assert_eq!(
        std::fs::read(d1.dir.path().join("Downloads/plan.txt")).unwrap(),
        b"the plan"
    );
    until("withdrawn from the phone", || {
        d2.node.prompts.lock().unwrap().is_empty()
    })
    .await;
    assert!(!d2.dir.path().join("Downloads/plan.txt").exists());

    // ── Chat: Ann writes to Dan from A; B gets a copy ──
    let dan_devices: Vec<String> = vec![d1.node.id().to_string(), d2.node.id().to_string()];
    a.node.chat_send_text(&dan_devices, "see you at 3".into());
    until("Dan's laptop got it", || {
        d1.node
            .chat
            .lock()
            .unwrap()
            .messages(a.node.id())
            .iter()
            .any(|m| matches!(&m.body, chat::Body::Text(t) if t == "see you at 3"))
    })
    .await;
    until("B has a copy of what A sent", || {
        let mut store = b.node.chat.lock().unwrap();
        dan_devices.iter().any(|d| {
            store.messages(d).iter().any(|m| {
                m.outgoing
                    && m.status == chat::Status::Sent
                    && matches!(&m.body, chat::Body::Text(t) if t == "see you at 3")
            })
        })
    })
    .await;

    // ── A small attachment travels with the copy ──
    let pic = a.dir.path().join("map.png");
    std::fs::write(&pic, vec![7u8; 300_000]).unwrap();
    a.node.chat_send_files(&dan_devices, vec![pic]);
    until("B has the picture itself", || {
        let mut store = b.node.chat.lock().unwrap();
        dan_devices.iter().any(|d| {
            store.messages(d).iter().any(|m| {
                matches!(&m.body, chat::Body::File { name, .. } if name == "map.png")
                    && m.path
                        .as_ref()
                        .is_some_and(|p| std::fs::metadata(p).is_ok_and(|md| md.len() == 300_000))
            })
        })
    })
    .await;

    // ── A device signed in later catches up on the history ──
    let e = device("ann-tablet", true);
    sign_in(&e, &server, "1:ann").await;
    until("E knows A", || {
        relation(&e, a.node.id()) == Some(Relation::Device)
    })
    .await;
    until("A online for E", || e.node.online_via_account(a.node.id())).await;
    e.node.sync_with(a.node.id()).await.unwrap();
    {
        let mut store = e.node.chat.lock().unwrap();
        let texts: Vec<String> = dan_devices
            .iter()
            .flat_map(|d| store.messages(d).clone())
            .filter_map(|m| match m.body {
                chat::Body::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "see you at 3"),
            "caught up: {texts:?}"
        );
    }

    // ── A removes B from the account: B is cut off, A drops it ──
    a.node.remove_account_device(&key(&b)).unwrap();
    until("B told it was removed", || {
        matches!(b.node.account.lock().unwrap().status, Status::Denied(_))
    })
    .await;
    until("A dropped B", || relation(&a, b.node.id()).is_none()).await;
    assert!(
        b.node.config.lock().unwrap().peers.is_empty(),
        "B forgot everyone"
    );
}
