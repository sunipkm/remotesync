//! The server proves it holds the key devices pinned: a device refuses an
//! impostor with a valid certificate but another key.

// Test code: unwrap, expect and panic say what failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::sync::Arc;
use std::time::Duration;

use remotesync_coord::client::{Client, Config as ClientConfig, Event, UNVERIFIED};
use remotesync_coord::proto::ServerMsg;
use remotesync_net::identity::Identity;
use remotesync_server::{App, auth, config, db::Db};

/// A server on `port` with TLS from `cert`, its database `db`.
async fn server(port: u16, cert: &rcgen::CertifiedKey<rcgen::KeyPair>, db: Db) -> impl Sized {
    let dir = tempfile::tempdir().unwrap();
    let (c, k) = (
        dir.path().join("fullchain.pem"),
        dir.path().join("privkey.pem"),
    );
    std::fs::write(&c, cert.cert.pem()).unwrap();
    std::fs::write(&k, cert.signing_key.serialize_pem()).unwrap();
    let public = format!("https://localhost:{port}");
    let cfg = config::Config {
        public_url: public,
        listen: format!("127.0.0.1:{port}").parse().unwrap(),
        database: "unused".into(),
        cert: Some(c),
        key: Some(k),
        github: None,
        // No relay: the API alone on the listener.
        relay: None,
        limits: Default::default(),
        admin_socket: None,
        releases: "someone/remotesync".into(),
    };
    cfg.check().unwrap();
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
        ..Default::default()
    });
    let running = remotesync_server::start(App::new(cfg, db, provider))
        .await
        .unwrap();
    (running, dir)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A device that trusts `cert` and pinned `key`; its first event after
/// connecting: the server's first message, or why it gave up.
async fn first_answer(
    port: u16,
    cert: &rcgen::CertifiedKey<rcgen::KeyPair>,
    key: Option<[u8; 32]>,
) -> Event {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector =
        tokio_websockets::Connector::Rustls(tokio_rustls::TlsConnector::from(Arc::new(tls)));
    let dir = tempfile::tempdir().unwrap();
    let id = Arc::new(Identity::load_or_create(dir.path()).unwrap());
    let (client, mut events) = Client::spawn(
        ClientConfig {
            server: format!("https://localhost:{port}"),
            name: "laptop".into(),
            platform: "test".into(),
            cli: false,
            host: false,
            asleep: Default::default(),
            away: Default::default(),
            session: None,
            enroll_key: None,
            login_with: None,
            server_key: key,
            tls: Some(Arc::new(connector)),
        },
        id,
    );
    let answer = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                Event::Connecting => continue,
                e => return e,
            }
        }
    })
    .await
    .expect("no answer");
    client.stop();
    answer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_refuses_a_server_without_its_pinned_key() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();

    let genuine = Db::memory().unwrap();
    let pinned = genuine.caps_key();
    let port = free_port();
    let _genuine = server(port, &cert, genuine).await;

    // The server it pinned proves itself: the device signs in as usual.
    match first_answer(port, &cert, Some(pinned)).await {
        Event::Server(ServerMsg::LoginRequired { .. }) => {}
        other => panic!("genuine server refused: {other:?}"),
    }
    // A device that pinned nothing yet takes the server on its word.
    match first_answer(port, &cert, None).await {
        Event::Server(ServerMsg::LoginRequired { .. }) => {}
        other => panic!("first sign-in refused: {other:?}"),
    }

    // Another server with the same name and a valid certificate, but
    // another key: refused before anything it says is believed.
    let port = free_port();
    let _impostor = server(port, &cert, Db::memory().unwrap()).await;
    match first_answer(port, &cert, Some(pinned)).await {
        Event::Disconnected { error } => assert!(error.contains(UNVERIFIED), "{error}"),
        other => panic!("impostor accepted: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_follows_the_servers_new_keys() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.redb");

    // Pinned, then the key changed twice while the device was away.
    let pinned = Db::open(&path).unwrap().caps_key();
    Db::open(&path).unwrap().rotate_caps_key().unwrap();
    Db::open(&path).unwrap().rotate_caps_key().unwrap();
    let db = Db::open(&path).unwrap();
    assert_ne!(db.caps_key(), pinned);
    assert_eq!(db.caps_handovers().len(), 2);
    let port = free_port();
    let _server = server(port, &cert, db).await;
    match first_answer(port, &cert, Some(pinned)).await {
        Event::Server(ServerMsg::LoginRequired { .. }) => {}
        other => panic!("new key not followed: {other:?}"),
    }
}
