//! Remote desktop end to end: two devices of one account against an
//! in-process server; the host shows a virtual X display (Xvfb), the other
//! device speaks the session's protocol directly (the macOS viewer's
//! window isn't needed for this). Needs Xvfb and GStreamer with an H.264
//! encoder:
//!
//!     cargo test -p remotesync-desktop --test remote -- --ignored

#![cfg(target_os = "linux")]
// Test code: unwrap, expect and panic say what failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::busy::Busy;
use remotesync_core::config::Relation;
use remotesync_core::node::Node;
use remotesync_core::service::Flow;
use remotesync_desktop::remote::{SERVICE, wire};
use remotesync_input::open_x11;
use remotesync_server::{App, auth, config, db::Db};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

const HOST_DISPLAY: &str = ":95";

/// An Xvfb display, stopped when dropped.
struct Xvfb(Child);

impl Xvfb {
    fn start(display: &str, size: &str) -> Xvfb {
        let x = Xvfb(
            Command::new("Xvfb")
                .args([display, "-screen", "0", size, "-nolisten", "tcp"])
                .spawn()
                .expect("Xvfb (needed for this test)"),
        );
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

#[test]
#[ignore = "needs Xvfb and GStreamer: cargo test -p remotesync-desktop --test remote -- --ignored"]
fn another_device_sees_the_screen_and_moves_the_pointer() {
    let _x = Xvfb::start(HOST_DISPLAY, "1280x800x24");
    // The host's screen and input are $DISPLAY's. Set before any thread
    // starts.
    unsafe {
        std::env::set_var("DISPLAY", HOST_DISPLAY);
        std::env::set_var("XDG_SESSION_TYPE", "x11");
        // The lock screen of whoever runs this does not count (the clipboard
        // is not shared while it is shown).
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
    }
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
    let (dh, dv) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let host = device("host", &dh);
    let viewer = device("viewer", &dv);
    sign_in(&host, &url, "1:ann").await;
    sign_in(&viewer, &url, "1:ann").await;
    let hid = host.id().to_string();
    until("the viewer knows the host", || {
        viewer.config.locked().relation(&hid) == Some(Relation::Device)
    })
    .await;

    let stream = viewer.open_service(&hid, SERVICE, Flow::Any).await.unwrap();
    let (mut rd, mut wr) = tokio::io::split(stream);
    let hello = wire::Hello {
        codecs: vec![wire::Codec::H264],
        max_width: 0,
        max_height: 0,
        fps: 30,
        kbps: 4000,
        control: true,
        audio: vec![wire::AudioCodec::Opus],
        display: (0, 0),
        monitor: None,
        audio_kbps: 64,
        acks: false,
        clipboard: true,
    };
    wr.write_all(&wire::frame(&hello).unwrap()).await.unwrap();
    let granted: wire::ToViewer = wire::read_async(&mut rd).await.unwrap();
    let wire::ToViewer::Granted {
        width,
        height,
        input,
        platform,
        monitor,
        monitors,
        live,
        fps_most,
        clipboard,
        ..
    } = granted
    else {
        panic!("not granted: {granted:?}");
    };
    assert!(live, "the host takes the session menu's requests");
    assert_eq!(fps_most, 120, "and another frame rate");
    assert!(clipboard, "and shares its clipboard");
    assert_eq!(
        (width, height),
        (1280, 800),
        "the whole screen, at its own size"
    );
    assert!(input);
    assert_eq!(platform, "linux");
    assert_eq!(monitors.len(), 1, "Xvfb has one monitor: {monitors:?}");
    assert_eq!(monitor, 0);
    // Xvfb's monitor isn't marked primary: the first is shown.
    assert!(
        monitors
            .first()
            .is_some_and(|m| (m.width, m.height) == (1280, 800))
    );

    // A second of pictures (the first a keyframe, all Annex B), and the
    // host's sound as Opus (announced before its packets).
    let mut stream = Vec::new();
    let mut frames = 0;
    let (mut format, mut packets) = (None, 0);
    while frames < 30 {
        match wire::read_async::<wire::ToViewer>(&mut rd).await.unwrap() {
            wire::ToViewer::AudioFormat {
                codec,
                rate,
                channels,
                ..
            } => {
                format = Some((codec, rate, channels));
            }
            wire::ToViewer::Audio { data, .. } => {
                assert!(format.is_some(), "the format comes first");
                assert!(!data.is_empty());
                packets += 1;
            }
            wire::ToViewer::Frame { keyframe, data, .. } => {
                if frames == 0 {
                    assert!(keyframe, "the first frame is a keyframe");
                }
                assert!(data.starts_with(&[0, 0, 0, 1]), "Annex B");
                stream.extend_from_slice(&data);
                frames += 1;
            }
            other => panic!("not a frame: {other:?}"),
        }
    }

    assert_eq!(format, Some((wire::AudioCodec::Opus, 48_000, 2)));
    assert!(
        packets >= 25,
        "{packets} packets of 20 ms in a second of frames"
    );

    // The pointer goes where the viewer puts it: a quarter across, half
    // way down.
    let pointer = wire::ToHost::Pointer { x: 0.25, y: 0.5 };
    wr.write_all(&wire::frame(&pointer).unwrap()).await.unwrap();
    let x = open_x11(HOST_DISPLAY).unwrap();
    until("the pointer moved", || x.pointer().ok() == Some((320, 400))).await;

    // An automatic update waits for it.
    assert_eq!(host.busy(), Some(Busy::Desktop));

    session_menu(&mut rd, &mut wr).await;
    frame_rates(&mut rd, &mut wr).await;
    clipboard_text(&mut rd, &mut wr).await;

    // Ctrl+Alt+Del is three keys on Linux: down and up again.
    wr.write_all(&send(wire::ToHost::SecureAttention))
        .await
        .unwrap();

    wr.write_all(&wire::frame(&wire::ToHost::End).unwrap())
        .await
        .unwrap();

    // Switched off, a running session ends, and no other starts.
    let open = async || {
        let stream = viewer.open_service(&hid, SERVICE, Flow::Any).await.unwrap();
        let (mut rd, mut wr) = tokio::io::split(stream);
        wr.write_all(&wire::frame(&hello).unwrap()).await.unwrap();
        let first: wire::ToViewer = wire::read_async(&mut rd).await.unwrap();
        (rd, wr, first)
    };
    let (mut rd, _wr, first) = open().await;
    assert!(matches!(first, wire::ToViewer::Granted { .. }), "{first:?}");
    host.config.locked().remote_desktop.allow = false;
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match wire::read_async::<wire::ToViewer>(&mut rd).await.unwrap() {
                wire::ToViewer::Ended(why) => break why,
                _ => continue,
            }
        }
    });
    assert!(ended.await.expect("it ends").contains("disabled"));
    let (_, _, first) = open().await;
    assert!(matches!(first, wire::ToViewer::Refused(_)), "{first:?}");
    until("no session is open", || host.busy().is_none()).await;

    // What arrived decodes (where ffprobe is installed).
    let file = dv.path().join("screen.h264");
    std::fs::write(&file, &stream).unwrap();
    decodes(&file);
}

fn send(m: wire::ToHost) -> Vec<u8> {
    wire::frame(&m).unwrap()
}

/// Text goes both ways, and none comes while sharing is off. (The host is
/// this process: its clipboard is the test display's.)
async fn clipboard_text(mut rd: impl AsyncRead + Unpin, mut wr: impl AsyncWrite + Unpin) {
    let brought = wire::ToHost::Clipboard("from the viewer\nin two lines".into());
    wr.write_all(&send(brought)).await.unwrap();
    until("the host has the text", || {
        remotesync_input::clipboard_text().as_deref() == Some("from the viewer\nin two lines")
    })
    .await;
    remotesync_input::set_clipboard_text("from the host");
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let wire::ToViewer::Clipboard(t) = wire::read_async(&mut rd).await.unwrap() {
                    break t;
                }
            }
        })
        .await
        .expect("text comes")
    };
    // (Not the viewer's own.)
    assert_eq!(next().await, "from the host");
    wr.write_all(&send(wire::ToHost::ShareClipboard(false)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    remotesync_input::set_clipboard_text("kept");
    tokio::time::sleep(Duration::from_millis(700)).await;
    wr.write_all(&send(wire::ToHost::ShareClipboard(true)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    remotesync_input::set_clipboard_text("sent again");
    assert_eq!(next().await, "sent again");
}

/// The session menu: a ping is answered, the bitrate changes while the
/// pictures go on, and with the sound off no more of it comes.
async fn session_menu(mut rd: impl AsyncRead + Unpin, mut wr: impl AsyncWrite + Unpin) {
    wr.write_all(&send(wire::ToHost::Ping(7))).await.unwrap();
    wr.write_all(&send(wire::ToHost::Bitrate(1_000)))
        .await
        .unwrap();
    wr.write_all(&send(wire::ToHost::Sound(false)))
        .await
        .unwrap();
    let (mut pong, mut frames, mut quiet_since) = (false, 0, None::<usize>);
    let mut after_quiet = 0;
    while !(pong && frames >= 60) {
        match wire::read_async::<wire::ToViewer>(&mut rd).await.unwrap() {
            wire::ToViewer::Pong(7) => pong = true,
            wire::ToViewer::Frame { .. } => {
                frames += 1;
                if quiet_since.is_some() {
                    after_quiet += 1;
                }
                // Sound already sent may still arrive at first.
                if frames == 15 {
                    quiet_since = Some(frames);
                }
            }
            wire::ToViewer::Audio { .. } => {
                assert!(
                    after_quiet < 15,
                    "sound kept coming after it was turned off"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}

/// Another frame rate, during the session: the pictures go on at it, from a
/// keyframe, and at the same size (nothing says it changed).
async fn frame_rates(mut rd: impl AsyncRead + Unpin, mut wr: impl AsyncWrite + Unpin) {
    for fps in [60, 120, 30] {
        wr.write_all(&send(wire::ToHost::FrameRate(fps)))
            .await
            .unwrap();
        let asked = tokio::time::Instant::now();
        let (mut from, mut frames, mut keyframe_after) = (None, 0u32, None);
        loop {
            let m = wire::read_async::<wire::ToViewer>(&mut rd).await.unwrap();
            let now = tokio::time::Instant::now();
            match m {
                wire::ToViewer::Frame { keyframe, .. } => {
                    if keyframe && keyframe_after.is_none() {
                        keyframe_after = Some(now - asked);
                    }
                    // The new encoder has started, and settled.
                    if now - asked < Duration::from_secs(2) {
                        continue;
                    }
                    frames += 1;
                    let from = *from.get_or_insert(now);
                    if now - from >= Duration::from_secs(3) {
                        break;
                    }
                }
                wire::ToViewer::Audio { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
        }
        let rate = f64::from(frames - 1) / 3.0;
        println!("asked for {fps} a second: {rate:.1}, a keyframe after {keyframe_after:?}");
        assert!(keyframe_after.is_some(), "a new encoder starts with one");
        assert!(rate <= f64::from(fps) * 1.1, "{rate} a second for {fps}");
        // 120 is up to the computer.
        assert!(rate >= f64::from(fps.min(60)) * 0.8, "{rate} for {fps}");
    }
}

/// Checks with ffprobe, where it is installed, the pictures in `file`.
fn decodes(file: &std::path::Path) {
    if let Ok(out) = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v"])
        .args([
            "-show_entries",
            "stream=width,height,nb_read_frames",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
    {
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.trim(), "1280,800,30", "ffprobe: {said}");
    }
}
