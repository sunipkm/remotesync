//! Keyboard and mouse sharing end to end: two devices of one account, each
//! on its own virtual X display (Xvfb), against an in-process server. The
//! "physical" mouse is XTest on the sharing device's display. Needs Xvfb:
//!
//!     cargo test -p remotesync-core --test kvm -- --ignored

#![cfg(target_os = "linux")]
// Test code: unwrap, expect and panic say what failed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::kvm::LinkStatus;
use remotesync_core::node::Node;
use remotesync_input::{Event, open_x11};
use remotesync_server::{App, auth, config, db::Db};

const SHARER: &str = ":97";
const RECEIVER: &str = ":98";

/// An Xvfb display, stopped when dropped.
struct Xvfb(Child);

impl Xvfb {
    fn start(display: &str, size: &str) -> Xvfb {
        // Wrapped at once, so it's stopped (and waited for) on every path.
        let x = Xvfb(
            Command::new("Xvfb")
                .args([display, "-screen", "0", size, "-nolisten", "tcp"])
                .spawn()
                .expect("Xvfb (needed for this test)"),
        );
        // Ready once it takes connections (a socket left by an earlier run
        // doesn't count).
        for _ in 0..100 {
            if open_x11(display).is_ok() {
                return x;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("Xvfb {display} didn't start");
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        // SIGTERM, so it removes its socket and lock file (SIGKILL leaves
        // them for the next run to trip on).
        let _ = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status();
        let _ = self.0.wait();
    }
}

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
#[ignore = "needs Xvfb: cargo test -p remotesync-core --test kvm -- --ignored"]
fn pointer_crosses_to_the_other_device_and_back() {
    let _sharer_x = Xvfb::start(SHARER, "1280x800x24");
    let _receiver_x = Xvfb::start(RECEIVER, "1024x768x24");
    // The clipboard follows $DISPLAY: keep it off the user's own desktop.
    // Set before any thread starts.
    unsafe { std::env::set_var("DISPLAY", SHARER) };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sharer = device("sharer", &da);
    let receiver = device("receiver", &db);
    assert!(sharer.use_input_desktop(Arc::from(open_x11(SHARER).unwrap())));
    assert!(receiver.use_input_desktop(Arc::from(open_x11(RECEIVER).unwrap())));
    sign_in(&sharer, &url, "1:ann").await;
    sign_in(&receiver, &url, "1:ann").await;
    let rid = receiver.id().to_string();
    let sid = sharer.id().to_string();
    until("the two know each other", || {
        sharer.config.locked().relation(&rid) == Some(Relation::Device)
            && receiver.config.locked().relation(&sid) == Some(Relation::Device)
    })
    .await;

    receiver.set_keyboard_mouse_options(true, false).unwrap();
    // Flush against the sharer's right edge (its screen is 1280 wide), its
    // top 100 below the sharer's.
    sharer.place_screen(&rid, Some((1280, 100))).unwrap();
    sharer.start_keyboard_mouse();
    receiver.start_keyboard_mouse();
    until("a direct link to the receiver", || {
        matches!(
            sharer.keyboard_mouse_status().links.get(&rid),
            Some(LinkStatus::Connected { .. })
        )
    })
    .await;

    // The user pushes the mouse into the right edge at y 300: input moves
    // to the receiver, entering its left edge at the same height (200
    // down its screen).
    let mouse = open_x11(SHARER).unwrap();
    let receiver_screen = open_x11(RECEIVER).unwrap();
    mouse.warp(600, 300).unwrap();
    mouse.inject(&Event::Motion { dx: 5000, dy: 0 }).unwrap();
    until("input on the receiver", || {
        sharer.keyboard_mouse_status().controlling.as_deref() == Some(rid.as_str())
            && receiver.keyboard_mouse_status().controlled_by.as_deref() == Some(sid.as_str())
    })
    .await;
    let (x, y) = receiver_screen.pointer().unwrap();
    assert!(x <= 2, "entered at x {x}");
    assert!((y - 200).abs() <= 1, "entered at y {y}");
    // The receiver's size was learned from it.
    let s = sharer.config.locked().keyboard_mouse.screens[0].clone();
    assert_eq!((s.width, s.height), (1024, 768));

    // Pushing into the receiver's top edge: nothing is above it, so input
    // stays there.
    mouse.inject(&Event::Motion { dx: 0, dy: -5000 }).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        sharer.keyboard_mouse_status().controlling.as_deref(),
        Some(rid.as_str())
    );
    mouse.inject(&Event::Motion { dx: 0, dy: 200 }).unwrap();
    // The simulated mouse moves from where the pointer is: let the capture
    // put it back in the middle first (a real mouse sends only movement).
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Moving the mouse now moves the receiver's pointer.
    mouse.inject(&Event::Motion { dx: 300, dy: 40 }).unwrap();
    until("the receiver's pointer moved", || {
        receiver_screen.pointer().is_ok_and(|(x, _)| x > 100)
    })
    .await;

    // Back out through the receiver's left edge, 240 down it (200, then
    // 40 more): input returns at the sharer's right edge, 340 down (the
    // receiver's top is 100 below the sharer's).
    mouse.inject(&Event::Motion { dx: -5000, dy: 0 }).unwrap();
    until("input back on the sharer", || {
        sharer.keyboard_mouse_status().controlling.is_none()
            && receiver.keyboard_mouse_status().controlled_by.is_none()
    })
    .await;
    let (x, y) = mouse.pointer().unwrap();
    assert!(x >= 1270, "returned at x {x}");
    assert!((y - 340).abs() <= 2, "returned at y {y}");

    // Turned off on the receiver: the link is refused.
    receiver.set_keyboard_mouse_options(false, false).unwrap();
}
