//! Streams end to end: a manager (a NAS) takes a camera's files, which
//! arrive in its repository, grouped by day, and leave the camera.
//!
//! `cargo test -p remotesync-core --test stream`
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

#[test]
fn a_cameras_files_reach_the_nas() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Who};
    use remotesync_coord::proto::Role;
    use remotesync_core::stream::{Every, Watch};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, url) = server().await;
    running
        .app
        .admin(Request::CreateService { name: "lab".into() })
        .unwrap();
    let svc = running.app.db.account_by_login("lab").unwrap().unwrap();
    let admin_key = |name: &str, manage| {
        let out = running
            .app
            .admin(Request::CreateKey {
                account: svc.id,
                name: name.into(),
                hours: 1,
                role: Role::Both,
                manage,
            })
            .unwrap();
        out.split_whitespace().next().unwrap().to_string()
    };
    let signed_in = |node: &Arc<Node>| {
        let st = node.account.locked();
        st.status == Status::Online && st.remote().is_some()
    };
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (nas, camera, other) = (
        device("lab-nas", &dirs[0]),
        device("camera", &dirs[1]),
        device("other-box", &dirs[2]),
    );
    nas.sign_in_with(&url, Some(admin_key("lab-nas-key", true)))
        .unwrap();
    other
        .sign_in_with(&url, Some(admin_key("other-key", false)))
        .unwrap();
    until("the NAS signed in", || signed_in(&nas)).await;
    let caps = Caps {
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(nas.id().to_string()),
            gets: Gets::default(),
        }]),
        ..Caps::preset(Role::Sender)
    };
    nas.create_enroll_key("camera-key", 1, Role::Sender, Some(caps))
        .unwrap();
    let mut key = None;
    until("the fleet key", || {
        key = nas.account.locked().new_key.take().map(|k| k.key);
        key.is_some()
    })
    .await;
    camera.sign_in_with(&url, key).unwrap();
    until("all signed in", || signed_in(&camera) && signed_in(&other)).await;
    let (cid, nid) = (camera.id().to_string(), nas.id().to_string());
    until("the NAS and the camera know each other", || {
        nas.config.locked().relation(&cid) == Some(Relation::Device)
            && camera.config.locked().relation(&nid) == Some(Relation::Device)
    })
    .await;

    // The NAS: a repository, and Stream In for the camera.
    let repo = dirs[0].path().join("inbox");
    nas.config.locked().streams.repository = Some(repo.clone());
    let nas_key = nas.account.locked().me.as_ref().unwrap().key.clone();
    nas.set_device_caps(
        &nas_key,
        Caps {
            manage: true,
            stream_in: true,
            accept: Accept::Selection(vec![Entry {
                who: Who::Device(cid.clone()),
                gets: Gets {
                    stream_in: true,
                    ..Gets::default()
                },
            }]),
            ..Caps::preset(Role::Both)
        },
    )
    .unwrap();
    until("the NAS accepts the camera's streams", || {
        nas.config.locked().my_caps().is_some_and(
            |c| matches!(&c.accept, Accept::Selection(es) if es.iter().any(|e| e.gets.stream_in)),
        )
    })
    .await;
    nas.start_streams();
    camera.start_streams();
    other.start_streams();

    // The camera's folder: two images, one of 2026-12-17.
    let out = dirs[1].path().join("out");
    std::fs::create_dir_all(out.join("night")).unwrap();
    let image = |rel: &str, bytes: &[u8], ms: u64| {
        let p = out.join(rel);
        std::fs::write(&p, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms))
            .unwrap();
    };
    let big: Vec<u8> = (0..3u32 << 20).map(|i| (i % 251) as u8).collect();
    image("a.fits", &big, 1_797_515_110_000);
    // A first attempt stopped after 1 MB: the rest is sent, not all of it.
    let staging = repo.join(".staging");
    std::fs::create_dir_all(&staging).unwrap();
    let hash = blake3::hash(&big).to_hex().to_string();
    std::fs::write(staging.join(format!(".{hash}.part")), &big[..1 << 20]).unwrap();
    image("night/b.fits", b"second", 1_797_515_111_000);
    let watch = |device: &str, folder: std::path::PathBuf| Watch {
        device: device.into(),
        name: "camera".into(),
        folder,
        every: Every::Day,
        sent: None,
        gps_clock: true,
        settle_seconds: 0,
    };
    camera
        .config
        .locked()
        .streams
        .watches
        .push(watch(&nid, out.clone()));
    let dir = repo.join(format!(
        "camera@{}",
        remotesync_net::identity::short_id(&cid)
    ));
    let a = dir.join("camera").join("20261217").join("a.fits");
    let b = dir
        .join("camera")
        .join("20261217")
        .join("night")
        .join("b.fits");
    until("both images arrived and left the camera", || {
        a.exists()
            && b.exists()
            && !out.join("a.fits").exists()
            && !out.join("night/b.fits").exists()
    })
    .await;
    assert_eq!(std::fs::read(&a).unwrap(), big);
    let m = std::fs::metadata(&b).unwrap().modified().unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
        1_797_515_111_000
    );

    // Sent again (as after a lost acknowledgement): "have it", stored once.
    image("night/b.fits", b"second", 1_797_515_111_000);
    until("the copy left the camera", || {
        !out.join("night/b.fits").exists()
    })
    .await;
    assert!(!b.with_file_name("b~1.fits").exists());

    // A device without Stream In: refused, its file stays.
    let other_out = dirs[2].path().join("out");
    std::fs::create_dir_all(&other_out).unwrap();
    std::fs::write(other_out.join("x.bin"), b"x").unwrap();
    until("the other box knows the NAS", || {
        other.config.locked().relation(&nid) == Some(Relation::Device)
    })
    .await;
    other
        .config
        .locked()
        .streams
        .watches
        .push(watch(&nid, other_out.clone()));
    until("the other box was refused", || {
        remotesync_core::stream::send::status(&other)
            .iter()
            .any(|s| {
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("Stream In"))
            })
    })
    .await;
    assert!(other_out.join("x.bin").exists());
}
