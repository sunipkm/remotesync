//! The whole system in one process: server + relay, and devices that sign
//! in (which makes them the account's devices), are introduced, and
//! connect through the relay.

// Test code: unwrap, expect and panic say what failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

mod admin;
mod collaborators;
mod connections;
mod managers;
mod orgs;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_coord::client::{Client, Config as ClientConfig, Event};
use remotesync_coord::proto::{DeviceInfo, ServerMsg};
use remotesync_net::Locked;
use remotesync_net::identity::Identity;
use remotesync_net::remote::{Remote, RemoteConfig, hex};
use remotesync_server::db::Db;
use remotesync_server::{App, auth, config};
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
