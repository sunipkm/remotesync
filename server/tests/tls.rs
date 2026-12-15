//! The API over its own TLS (no proxy in front).

// Test code: unwrap, expect and panic say what failed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use remotesync_server::{App, auth, config, db::Db};

#[tokio::test(flavor = "multi_thread")]
async fn api_serves_https_and_slow_clients_dont_block() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (
        dir.path().join("fullchain.pem"),
        dir.path().join("privkey.pem"),
    );
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let public = format!("https://localhost:{port}");
    let cfg = config::Config {
        public_url: public.clone(),
        listen: format!("127.0.0.1:{port}").parse().unwrap(),
        database: "unused".into(),
        behind_cloudflare: false,
        cert: Some(cert),
        key: Some(key),
        github: None,
        // The relay on the same HTTPS listener.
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
        releases: "someone/remotesync".into(),
    };
    cfg.check().unwrap();
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
    });
    let _running = remotesync_server::start(App::new(cfg, Db::memory().unwrap(), provider))
        .await
        .unwrap();

    // A client that connects and never says anything.
    let _silent = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();

    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(ck.cert.pem().as_bytes()).unwrap())
        .resolve("localhost", format!("127.0.0.1:{port}").parse().unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let r = http.get(format!("{public}/healthz")).send().await.unwrap();
    assert!(r.status().is_success());
    assert_eq!(r.text().await.unwrap(), "ok");

    // The relay's latency probe and captive-portal check, on the same port.
    let r = http.get(format!("{public}/ping")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .get(format!("{public}/generate_204"))
        .header("X-Iroh-Challenge", "abc-123")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(r.headers()["x-iroh-response"], "response abc-123");
    // The pages for people: the landing page and the installer script.
    let r = http.get(format!("{public}/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    let page = r.text().await.unwrap();
    assert!(
        page.contains(&format!("curl -fsSL {public}/install | sh")),
        "{page}"
    );
    let r = http.get(format!("{public}/install")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().starts_with("#!/bin/sh"));
    let r = http
        .get(format!("{public}/download/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // `/relay` is the relay's (a plain GET isn't a valid upgrade).
    let r = http.get(format!("{public}/relay")).send().await.unwrap();
    assert!(r.status().is_client_error(), "{}", r.status());

    // Plain HTTP on the TLS port gets nowhere.
    let plain = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    assert!(
        plain
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await
            .is_err()
    );
}
