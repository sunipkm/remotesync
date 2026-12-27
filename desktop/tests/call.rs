//! A call's video and shared screen end to end: two devices of one account against an
//! in-process server, each reached by its program through its control
//! socket, as in a call. The receiver takes frames at a limited rate for a
//! while, as a slow connection would deliver them: the sender follows.
//! Needs GStreamer with an H.264 encoder:
//!
//!     cargo test -p remotesync-desktop --test call -- --ignored

#![cfg(target_os = "linux")]
// Test code: unwrap, expect and panic say what failed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::ipc::{self, Claim};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::Link;
use remotesync_desktop::call::{self, share, video};
use remotesync_desktop::remote::wire::{self, ToHost, ToViewer};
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
    remotesync_desktop::install();
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
        // Never the screen of whoever runs this test.
        cfg.remote_desktop.lock_on_disconnect = false;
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

fn serve(node: &Arc<Node>, dir: &tempfile::TempDir) {
    let Claim::Primary(l) = ipc::claim(dir.path()) else {
        panic!("no control socket");
    };
    ipc::serve(l, node.clone(), None);
}

/// One frame as it arrived: when, after how long, and its size.
type Arrived = (Instant, Duration, usize);

#[test]
#[ignore = "needs GStreamer: cargo test -p remotesync-desktop --test call -- --ignored"]
fn a_calls_video_follows_what_the_other_device_takes() {
    // Set before any thread starts.
    unsafe {
        std::env::set_var("REMOTESYNC_CAMERA_TEST", "1");
        std::env::set_var("REMOTESYNC_SHARE_TEST", "1");
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_server, a, b) = rt.block_on(async {
        let (server, url) = server().await;
        let (a, b) = (device("sender", &da), device("receiver", &db));
        sign_in(&a, &url, "1:ann").await;
        sign_in(&b, &url, "1:ann").await;
        let (ia, ib) = (a.id().to_string(), b.id().to_string());
        until("they know each other", || {
            a.config.locked().relation(&ib) == Some(Relation::Device)
                && b.config.locked().relation(&ia) == Some(Relation::Device)
        })
        .await;
        (server, a, b)
    });
    serve(&a, &da);
    serve(&b, &db);
    // The receiver calls the sender: video is taken only during a call.
    let ringing = Link::open(db.path(), a.id(), call::SERVICE).unwrap();
    // An offer of Opus, framed.
    ringing.send(&[0, 0, 0, 3, 0, 1, 0]).unwrap();

    let shared = {
        let (home, to, b) = (da.path().to_path_buf(), b.id().to_string(), b.clone());
        let viewer = db.path().to_path_buf();
        std::thread::spawn(move || a_share(&home, &to, &b, &viewer))
    };

    // When each frame left the encoder (the sender's own preview).
    let encoded: Arc<Mutex<HashMap<u64, Instant>>> = Arc::default();
    let own = encoded.clone();
    let sending = video::start(
        da.path(),
        b.id(),
        Arc::new(move |f| {
            own.lock().unwrap().insert(f.micros, Instant::now());
        }),
        Box::new(|why| println!("sending ended: {why:?}")),
    )
    .unwrap();
    let mut id = None;
    rt.block_on(until("the video is offered", || {
        id = b.ui_events.locked().iter().find_map(|e| match e {
            UiEvent::IncomingVideo { id, .. } => Some(*id),
            _ => None,
        });
        id.is_some()
    }));
    // kbit/s the receiver takes; 0: all.
    let rate = Arc::new(AtomicU64::new(0));
    let arrived: Arc<Mutex<Vec<Arrived>>> = Arc::default();
    let (slow, seen) = (rate.clone(), arrived.clone());
    let receiving = video::receive(
        db.path(),
        id.unwrap(),
        Arc::new(move |f| {
            if let Some(us) = (f.data.len() as u64 * 8000).checked_div(slow.load(Ordering::Relaxed))
            {
                std::thread::sleep(Duration::from_micros(us));
            }
            let now = Instant::now();
            let left = encoded.lock().unwrap().get(&f.micros).copied();
            let took = left.map_or(Duration::ZERO, |t| now - t);
            seen.lock().unwrap().push((now, took, f.data.len()));
        }),
        Box::new(|| {}),
    )
    .unwrap();

    // Each phase's last seconds: its bitrate, frames a second and longest delay.
    let phase = |kbps: u64, seconds: u64, settle: u64| {
        rate.store(kbps, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(settle));
        let from = Instant::now();
        std::thread::sleep(Duration::from_secs(seconds - settle));
        let all = arrived.lock().unwrap();
        let frames: Vec<&Arrived> = all.iter().filter(|(at, ..)| *at >= from).collect();
        let span = (seconds - settle) as f64;
        let got = frames.iter().map(|f| f.2).sum::<usize>() as f64 * 8.0 / 1000.0 / span;
        let longest = frames.iter().map(|f| f.1).max().unwrap_or_default();
        let fps = frames.len() as f64 / span;
        println!("{kbps} kbit/s taken: {got:.0} kbit/s, {fps:.0} fps, longest delay {longest:?}");
        (got, fps, longest)
    };
    let (full, _, delay) = phase(0, 6, 2);
    assert!(full > 600.0 && delay < Duration::from_millis(500));
    let (slowed, fps, delay) = phase(400, 20, 8);
    assert!(
        slowed < 420.0 && fps > 8.0,
        "it goes on, at a lower bitrate"
    );
    assert!(delay < Duration::from_millis(1500), "it stays live");
    let (_, fps, delay) = phase(0, 6, 3);
    assert!(
        fps > 25.0 && delay < Duration::from_millis(500),
        "smooth again"
    );
    sending.stop();
    receiving.stop();
    shared.join().unwrap();
}

/// A shared screen's bitrate follows its viewer in the same way, and a
/// keyframe comes when the viewer asks.
fn a_share(home: &Path, to: &str, viewer: &Arc<Node>, viewer_home: &Path) {
    let sharing = share::start(
        home,
        to,
        Arc::new(|_| {}),
        Box::new(|why| println!("share: {why:?}")),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let id = loop {
        let id = viewer.ui_events.locked().iter().find_map(|e| match e {
            UiEvent::IncomingShare { id, .. } => Some(*id),
            _ => None,
        });
        if let Some(id) = id {
            break id;
        }
        assert!(Instant::now() < deadline, "the share is offered");
        std::thread::sleep(Duration::from_millis(50));
    };
    let link = Link::take(viewer_home, id).unwrap();
    let say = |m: &[u8]| link.send(m).unwrap();
    say(&wire::frame(&share::viewer_hello()).unwrap());
    let mut reader = link.reader();
    let granted = wire::read_viewer(&mut reader).unwrap();
    assert!(
        matches!(granted, ToViewer::Granted { acks: true, .. }),
        "{granted:?}"
    );
    let (started, mut asked) = (Instant::now(), false);
    // Bytes and frames in the last 5 s of 12 s at 800 kbit/s.
    let (mut bytes, mut frames, mut keyframe) = (0, 0, false);
    while started.elapsed() < Duration::from_secs(14) {
        let ToViewer::Frame {
            micros,
            keyframe: key,
            data,
        } = wire::read_viewer(&mut reader).unwrap()
        else {
            continue;
        };
        if started.elapsed() < Duration::from_secs(12) {
            std::thread::sleep(Duration::from_micros(data.len() as u64 * 8000 / 800));
            if started.elapsed() > Duration::from_secs(7) {
                bytes += data.len();
                frames += 1;
            }
        } else if !asked {
            asked = true;
            say(&wire::frame(&ToHost::Keyframe).unwrap());
        } else {
            keyframe |= key;
        }
        say(&wire::frame(&ToHost::Received(micros)).unwrap());
    }
    println!("shared: {} kbit/s, {} fps", bytes * 8 / 5000, frames / 5);
    assert!(frames >= 75, "it goes on, at a lower bitrate");
    assert!(keyframe, "the keyframe asked for");
    sharing.stop();
}
