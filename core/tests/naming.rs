//! Device names end to end: a device's name is its own; another device
//! renames it by asking it; the account server follows.
//!
//! `cargo test -p remotesync-core --test naming`
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::node::Node;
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
            url: public.clone(),
            listen: None,
            cert: None,
            key: None,
            quic_listen: None,
            client_rate: None,
            punch_listen: Some(vec!["127.0.0.1:0".parse().unwrap(); 2]),
        }),
        limits: Default::default(),
        admin_socket: None,
        releases: String::new(),
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

fn device(name: &str, dir: &tempfile::TempDir) -> Arc<Node> {
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    node
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sign_in(node: &Arc<Node>, server: &str, who: &str) {
    node.sign_in(server).unwrap();
    let mut url = None;
    until("sign-in link", || {
        if let Status::SignIn(u) = &node.account.locked().status {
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
    until("signed in", || {
        let st = node.account.locked();
        st.status == Status::Online && st.remote().is_some()
    })
    .await;
}

#[test]
fn a_device_names_itself_and_others_ask_it() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

/// What `node` has for `id` from the account server.
fn listed(node: &Arc<Node>, id: &str) -> Option<String> {
    node.config.locked().peer(id).map(|p| p.name.clone())
}

async fn run() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop = device("laptop", &da);
    let box_ = device("box", &db);
    sign_in(&laptop, &url, "1:ann").await;
    sign_in(&box_, &url, "1:ann").await;
    let lid = laptop.id().to_string();
    let bid = box_.id().to_string();
    until("the two know each other", || {
        laptop.config.locked().relation(&bid) == Some(Relation::Device)
            && box_.config.locked().relation(&lid) == Some(Relation::Device)
    })
    .await;
    laptop.start_renames();
    box_.start_renames();
    let key_of = |n: &Arc<Node>, id: &str| {
        n.config
            .locked()
            .peer(id)
            .and_then(|p| p.key.clone())
            .unwrap()
    };
    let box_key = key_of(&laptop, &bid);
    let laptop_key = key_of(&box_, &lid);

    // Renamed from the laptop: the box renames itself, and the account (so
    // the laptop's list) follows.
    laptop.rename_device(&box_key, "box-renamed").await.unwrap();
    assert_eq!(box_.config.locked().name, "box-renamed");
    until("the laptop lists the new name", || {
        listed(&laptop, &bid).as_deref() == Some("box-renamed")
    })
    .await;

    // Renamed on itself: the other device follows.
    laptop.rename_device(&laptop_key, "laptop-2").await.unwrap();
    assert_eq!(laptop.config.locked().name, "laptop-2");
    until("the box lists the laptop's new name", || {
        listed(&box_, &lid).as_deref() == Some("laptop-2")
    })
    .await;

    // The device's own name wins: changed only here (as if while offline),
    // it's put back on the account when the account's list next comes.
    box_.config.locked().name = "box-offline-name".into();
    laptop.rename_device(&laptop_key, "laptop-3").await.unwrap();
    until("the box's own name reached the account", || {
        listed(&laptop, &bid).as_deref() == Some("box-offline-name")
    })
    .await;

    // No name: refused, nothing changes.
    let e = laptop.rename_device(&box_key, "   ").await.unwrap_err();
    assert!(e.to_string().contains("can't be empty"), "{e:#}");
    assert_eq!(box_.config.locked().name, "box-offline-name");
}
