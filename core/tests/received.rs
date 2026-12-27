//! Files received by a host device: into the folder its unit names, handed
//! over once complete, and refused without the folder's drive.
//!
//! `cargo test -p remotesync-core --test received`
//!
//! The folder and the owner come from the environment where it has them, so
//! that this also runs as a host device's unit does, in place of its
//! program.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::node::{Node, SyncOpts, Target, TransferState};
use remotesync_core::received;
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
        cert: None,
        key: None,
        github: None,
        relay: Some(config::Relay {
            url: public.clone(),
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
        ..Default::default()
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

fn device(name: &str, dir: &tempfile::TempDir) -> Arc<Node> {
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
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

/// Pushes `folder` to `to`, and how that ended.
async fn push(from: &Arc<Node>, to: &str, folder: &std::path::Path) -> TransferState {
    let t = from.start_push(
        Target::Device(to.into()),
        vec![folder.to_path_buf()],
        None,
        SyncOpts::default(),
    );
    until("the transfer", || t.is_finished()).await;
    t.state()
}

#[test]
fn received_files_are_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    if std::env::var_os(received::FOLDER).is_none() {
        // SAFETY: the only test of this program, before it starts a thread.
        unsafe { std::env::set_var(received::FOLDER, dir.path()) };
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run(received::place().unwrap()));
}

async fn run(place: received::Place) {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop = device("laptop", &da);
    let host = device("host", &db);
    assert_eq!(host.config.locked().download_dir, place.folder);
    sign_in(&laptop, &url, "1:ann").await;
    sign_in(&host, &url, "1:ann").await;
    let (lid, hid) = (laptop.id().to_string(), host.id().to_string());
    until("the two know each other", || {
        laptop.config.locked().relation(&hid) == Some(Relation::Device)
            && host.config.locked().relation(&lid) == Some(Relation::Device)
    })
    .await;

    // A film whose files only their owner opens.
    let film = da.path().join("Film (2026)");
    std::fs::create_dir_all(film.join("subs")).unwrap();
    std::fs::write(film.join("film.mkv"), vec![7u8; 300_000]).unwrap();
    std::fs::write(film.join("subs/en.srt"), "hello").unwrap();
    for (p, mode) in [("film.mkv", 0o600), ("subs/en.srt", 0o600), ("subs", 0o700)] {
        std::fs::set_permissions(film.join(p), std::fs::Permissions::from_mode(mode)).unwrap();
    }
    // Twice: the second beside the first, under another name.
    for name in ["Film (2026)", "Film (2026) (2)"] {
        let state = push(&laptop, &hid, &film).await;
        assert!(matches!(state, TransferState::Done(_)), "{state:?}");
        let there = place.folder.join(name);
        let me = rustix::process::geteuid().as_raw();
        until("the files are handed over", || {
            // The folder itself comes last. (Its new owner may close it.)
            let Ok(m) = there.metadata() else {
                return false;
            };
            match place.owner {
                // A drive without owners of its own gives files a group.
                Some((user, group)) => {
                    m.uid() == user && user != me && (place.mount.is_some() || m.gid() == group)
                }
                None => m.mode() & 0o055 == 0o055,
            }
        })
        .await;
        println!("{} is handed over", there.display());
        if place.owner.is_none() {
            let mode = |p: &str| there.join(p).metadata().unwrap().mode() & 0o777;
            assert_eq!(mode("film.mkv"), 0o644);
            assert_eq!(mode("subs"), 0o755);
            assert_eq!(mode("subs/en.srt"), 0o644);
        }
    }

    // Its drive gone: refused, and nothing written.
    if place.mount.is_none() && place.owner.is_none() {
        let empty = db.path().join("drive");
        std::fs::create_dir(&empty).unwrap();
        // SAFETY: every reader in this process goes through the standard
        // library, whose lock this takes.
        unsafe { std::env::set_var(received::MOUNT, &empty) };
        let state = push(&laptop, &hid, &film).await;
        let TransferState::Failed(why) = state else {
            panic!("{state:?}");
        };
        assert!(why.contains("not mounted"), "{why}");
        assert!(!place.folder.join("Film (2026) (3)").exists());
    }
}
