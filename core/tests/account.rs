//! The app engine with an account: real `Node`s against an in-process
//! server and relay. No mDNS and no LAN addresses: everything goes through
//! the account (iroh).

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::node::{Answer, Node, SyncOpts, Target, TransferState};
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

fn device(name: &str) -> Dev {
    let dir = tempfile::tempdir().unwrap();
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.lock().unwrap();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    // Say yes to every pairing prompt (the users comparing codes).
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_devices_approval_chain_remote_push_and_removal() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;

    let a = device("alpha");
    let b = device("bravo");
    let c = device("charlie");

    sign_in(&a, &server, "1:ann").await;
    sign_in(&b, &server, "1:ann").await;
    let b_key = key(&b);
    until("A sees B pending", || {
        a.node
            .account
            .lock()
            .unwrap()
            .pending()
            .iter()
            .any(|d| d.key == b_key)
    })
    .await;

    // A approves B: pairing over iroh (codes confirmed), then endorsement.
    a.node.approve_device(&b_key).await.unwrap();
    assert_eq!(relation(&a, b.node.id()), Some(Relation::Device));
    assert_eq!(relation(&b, a.node.id()), Some(Relation::Device));
    until("B approved", || {
        b.node.account.lock().unwrap().me.as_ref().map(|m| m.status)
            == Some(remotesync_coord::proto::DeviceStatus::Approved)
    })
    .await;

    // C joins and is approved by B. A never paired with C, but trusts it
    // through the chain A → B → C.
    sign_in(&c, &server, "1:ann").await;
    let c_key = key(&c);
    until("B sees C pending", || {
        b.node
            .account
            .lock()
            .unwrap()
            .pending()
            .iter()
            .any(|d| d.key == c_key)
    })
    .await;
    b.node.approve_device(&c_key).await.unwrap();
    until("A trusts C by the chain", || {
        relation(&a, c.node.id()) == Some(Relation::Device)
    })
    .await;
    assert!(
        a.node
            .config
            .lock()
            .unwrap()
            .peer(c.node.id())
            .unwrap()
            .via_account
    );

    // A pushes a file to C, found only through the account.
    let src = a.dir.path().join("hello.txt");
    std::fs::write(&src, b"hello from alpha").unwrap();
    until("C online for A", || a.node.online_via_account(c.node.id())).await;
    let t = a.node.start_push(
        Target::Device(c.node.id().to_string()),
        vec![src],
        None,
        SyncOpts::default(),
    );
    until("push finished", || t.is_finished()).await;
    match t.state() {
        TransferState::Done(_) => {}
        other => panic!("push failed: {other:?}"),
    }
    let kind = t.path_kind().map(|k| k.to_string());
    assert!(
        matches!(kind.as_deref(), Some("direct") | Some("relay")),
        "went over iroh: {kind:?}"
    );
    let got = std::fs::read(c.dir.path().join("Downloads/hello.txt")).unwrap();
    assert_eq!(got, b"hello from alpha");

    // A removes C from the account: C is cut off, and A and B drop it.
    a.node.remove_account_device(&c_key).unwrap();
    until("C told it was removed", || {
        matches!(c.node.account.lock().unwrap().status, Status::Denied(_))
    })
    .await;
    until("A dropped C", || relation(&a, c.node.id()).is_none()).await;
    until("B dropped C", || relation(&b, c.node.id()).is_none()).await;
}
