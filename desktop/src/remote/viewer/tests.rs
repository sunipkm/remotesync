use super::*;
#[cfg(target_os = "linux")]
use crate::remote::wire::{self, ToHost, ToViewer};
#[cfg(target_os = "linux")]
use std::time::Duration;

#[test]
fn the_picture_fits_the_window_in_its_own_shape() {
    assert_eq!(
        picture_rect((200, 100), (400, 400)),
        (0.0, 100.0, 400.0, 200.0),
        "bars above and below"
    );
    assert_eq!(
        picture_rect((200, 100), (400, 100)),
        (100.0, 0.0, 200.0, 100.0),
        "bars at the sides"
    );
}

/// Gives the window under the pointer the keyboard, as a window
/// manager would.
#[cfg(target_os = "linux")]
fn focus_under_pointer() {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let at = conn.query_pointer(root).unwrap().reply().unwrap();
    conn.set_input_focus(InputFocus::PARENT, at.child, 0u32)
        .unwrap()
        .check()
        .unwrap();
}

/// Whether the pointer on the display shows nothing.
#[cfg(target_os = "linux")]
fn pointer_is_hidden() -> bool {
    use x11rb::protocol::xfixes::ConnectionExt as _;
    let (conn, _) = x11rb::connect(None).unwrap();
    conn.xfixes_query_version(5, 0).unwrap().reply().unwrap();
    let image = conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
    image.cursor_image.iter().all(|px| px >> 24 == 0)
}

/// An Xvfb, until this is dropped.
#[cfg(target_os = "linux")]
struct Xvfb(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts an Xvfb as `display`, for this process: its input. (Only for a
/// test that runs alone.)
#[cfg(target_os = "linux")]
fn display(display: &str) -> (Xvfb, Box<dyn remotesync_input::Desktop>) {
    let x = Xvfb(
        std::process::Command::new("Xvfb")
            .args([display, "-screen", "0", "1000x800x24", "-nolisten", "tcp"])
            .spawn()
            .unwrap(),
    );
    // SAFETY: the test runs alone, before its threads start.
    unsafe {
        std::env::set_var("DISPLAY", display);
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
    }
    let desk = (0..100)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            remotesync_input::open_x11(display).ok()
        })
        .expect("Xvfb");
    (x, desk)
}

/// A connection to a pretended host: what it writes to, and what it hears.
#[cfg(target_os = "linux")]
fn connection() -> (
    Connection,
    std::io::PipeWriter,
    Arc<std::sync::Mutex<Vec<u8>>>,
) {
    let (reader, writer) = std::io::pipe().unwrap();
    let heard: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
    let sent = heard.clone();
    let conn = Connection {
        reader: Box::new(reader),
        send: Arc::new(move |b: &[u8]| {
            sent.lock().unwrap().extend_from_slice(b);
            Ok(())
        }),
    };
    (conn, writer, heard)
}

/// On an Xvfb of its own: a key combination that the window manager takes
/// goes to the host in immersive mode, both Shift keys end the mode, and
/// the window keeps the focus throughout.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Xvfb; run it alone (it sets DISPLAY)"]
fn immersive_mode_passes_the_systems_shortcuts_on() {
    use std::io::Write as _;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
    let (_x, desk) = display(":95");
    let (conn, mut writer, heard) = connection();
    let first = std::sync::Mutex::new(Some(conn));
    let connect: Connect = Arc::new(move || {
        let conn = first.lock().unwrap().take();
        conn.ok_or_else(|| anyhow::anyhow!("only one"))
    });
    let hello = Hello {
        codecs: vec![wire::Codec::H264],
        max_width: 0,
        max_height: 0,
        fps: 30,
        kbps: 2000,
        control: true,
        audio: vec![],
        display: (0, 0),
        monitor: None,
        audio_kbps: 0,
        acks: false,
        clipboard: false,
    };
    let host = std::thread::spawn(move || {
        let mut write = |m: &ToViewer| writer.write_all(&wire::frame(m).unwrap()).unwrap();
        let pause = || std::thread::sleep(Duration::from_millis(400));
        write(&ToViewer::Granted {
            codec: wire::Codec::H264,
            width: 1280,
            height: 720,
            input: true,
            platform: "linux".into(),
            monitor: 0,
            monitors: vec![],
            live: true,
            acks: false,
            fps_most: 0,
            clipboard: false,
        });
        // The window manager's Super+Tab (Tab's keycode is 23).
        let (manager, screen) = x11rb::connect(None).unwrap();
        let root = manager.setup().roots[screen].root;
        let grab = GrabMode::ASYNC;
        manager
            .grab_key(false, root, ModMask::M4, 23u8, grab, grab)
            .unwrap()
            .check()
            .unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        desk.warp(400, 300).unwrap();
        focus_under_pointer();
        pause();
        let press = |keys: &[u16]| {
            for (down, usage) in keys
                .iter()
                .map(|k| (true, *k))
                .chain(keys.iter().rev().map(|k| (false, *k)))
            {
                let key = remotesync_input::Event::Key { usage, down };
                desk.inject(&key).unwrap();
            }
            pause();
            // What the window manager got, and the keys pressed on the host.
            let mut managers = 0;
            while manager.poll_for_event().unwrap().is_some() {
                managers += 1;
            }
            let bytes = std::mem::take(&mut *heard.lock().unwrap());
            let (mut r, mut pressed, mut released) = (bytes.as_slice(), Vec::new(), false);
            while let Ok(m) = wire::read::<ToHost>(&mut r) {
                match m {
                    ToHost::Input(remotesync_input::Event::Key { usage, down: true }) => {
                        pressed.push(usage);
                    }
                    ToHost::ReleaseAll => released = true,
                    _ => {}
                }
            }
            (managers > 0, pressed, released)
        };
        let _hello = std::mem::take(&mut *heard.lock().unwrap());
        let (managers, pressed, _) = press(&[0xE3, 0x2B]);
        assert!(managers, "the window manager's, as ever");
        assert!(!pressed.contains(&0x2B));

        immersive::START.store(true, std::sync::atomic::Ordering::Relaxed);
        write(&ToViewer::Pong(0)); // wakes the window
        pause();
        assert_eq!(press(&[0xE3, 0x2B]), (false, vec![0xE3, 0x2B], false));
        // Twice the same one, and the menu's shortcut, are the host's too.
        assert_eq!(press(&[0xE1]).1, [0xE1]);
        assert_eq!(press(&[0xE1]).1, [0xE1]);
        assert_eq!(press(&[0xE0, 0xE1, 0x10]).1, [0xE0, 0xE1, 0x10]);
        // Both: over, and the host lets go of the first.
        assert_eq!(press(&[0xE5, 0xE1]), (false, vec![0xE5], true));
        let (managers, pressed, _) = press(&[0xE3, 0x2B]);
        assert!(managers, "the window manager's again");
        assert!(!pressed.contains(&0x2B));
        assert_eq!(press(&[0x04]).1, [0x04], "the window has the focus");
        write(&ToViewer::Ended("done here".into()));
    });
    let ended = run("RemoteSync: host@ann", hello, connect);
    host.join().unwrap();
    assert_eq!(format!("{:#}", ended.unwrap_err()), "done here");
}

/// On an Xvfb of its own: a host's pictures appear in the window, in
/// their colour and shape, the window goes on with a new connection
/// when one is lost, the pointer and keys go back, this device's pointer
/// is hidden while pictures arrive, and the reason the host gives for
/// ending is returned.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Xvfb and GStreamer; run it alone (it sets DISPLAY)"]
fn a_session_is_shown_and_controlled() {
    use crate::remote::{capture::Capture, encode::Encoder};
    use std::sync::Mutex;
    const DISPLAY: &str = ":96";
    let (_x, desk) = display(DISPLAY);

    // Two connections: the first is lost partway (the host restarted),
    // the window goes on with the second.
    let (conn, first_writer, first_heard) = connection();
    let (second, mut writer, heard) = connection();
    let (first, second) = (Mutex::new(Some(conn)), Mutex::new(Some(second)));
    let tries = std::sync::atomic::AtomicU32::new(0);
    // The first session; then, lost, refused once (RemoteSync starting
    // again), then the second.
    let connect: Connect = Arc::new(move || {
        let held = match tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 => &first,
            1 => bail!("not yet"),
            _ => &second,
        };
        held.lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("only two"))
    });
    let hello = Hello {
        codecs: vec![wire::Codec::H264],
        max_width: 0,
        max_height: 0,
        fps: 30,
        kbps: 2000,
        control: true,
        audio: vec![],
        display: (0, 0),
        monitor: None,
        audio_kbps: 0,
        acks: false,
        clipboard: true,
    };
    // (This process's clipboard is the test display's.)
    remotesync_input::set_clipboard_text("copied here");
    let host = std::thread::spawn(move || {
        use std::io::Write;
        let granted = ToViewer::Granted {
            codec: wire::Codec::H264,
            width: 1280,
            height: 720,
            input: true,
            platform: "linux".into(),
            monitor: 0,
            monitors: vec![],
            live: true,
            acks: false,
            fps_most: 0,
            clipboard: true,
        };
        let mut first = Some(first_writer);
        let write = |w: &mut std::io::PipeWriter, m: &ToViewer| {
            w.write_all(&wire::frame(m).unwrap()).unwrap()
        };
        write(first.as_mut().unwrap(), &granted);
        let enc = Encoder::start((1280, 720), (1280, 720), 30, 4000).unwrap();
        let mut seen = None;
        for i in 0..90 {
            if i == 30 {
                // Lost: the second connection's session starts afresh.
                first = None;
                write(&mut writer, &granted);
                enc.keyframe();
            }
            enc.push([20u8, 100, 200, 0].repeat(1280 * 720)).unwrap();
            std::thread::sleep(Duration::from_millis(33));
            while let Some(f) = enc.next(Duration::ZERO).unwrap() {
                let frame = ToViewer::Frame {
                    micros: f.micros,
                    keyframe: f.keyframe,
                    data: f.data,
                };
                match &mut first {
                    Some(w) => write(w, &frame),
                    None => write(&mut writer, &frame),
                }
            }
            match i {
                60 => {
                    let px = Capture::open(None, 30).unwrap().grab().unwrap();
                    // The middle of the window (900×506 at 60, 60: 90% of
                    // the screen's width).
                    let at = (313 * 1000 + 510) * 4;
                    seen = Some([px[at], px[at + 1], px[at + 2]]);
                    desk.warp(60 + 225, 60 + 253).unwrap();
                    focus_under_pointer();
                }
                65 => assert!(pointer_is_hidden(), "the picture has the host's"),
                75 => {
                    // The frames sent so far are shown first.
                    std::thread::sleep(Duration::from_millis(200));
                    desk.warp(60 + 325, 60 + 253).unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    assert!(pointer_is_hidden(), "a picture may still come");
                    std::thread::sleep(Duration::from_millis(600));
                    assert!(!pointer_is_hidden(), "the picture stands still");
                }
                80 => {
                    assert!(pointer_is_hidden(), "pictures come again");
                    let text = ToViewer::Clipboard("copied there".into());
                    write(&mut writer, &text);
                }
                89 => {
                    let sent = std::time::Instant::now();
                    let text = || remotesync_input::clipboard_text().unwrap_or_default();
                    while text() != "copied there" {
                        assert!(sent.elapsed() < Duration::from_secs(5), "{}", text());
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    println!("on the clipboard after {:?} more", sent.elapsed());
                }
                70 => {
                    for down in [true, false] {
                        let button = remotesync_input::Button::Left;
                        desk.inject(&remotesync_input::Event::Button { button, down })
                            .unwrap();
                        let key = remotesync_input::Event::Key { usage: 0x04, down };
                        desk.inject(&key).unwrap();
                    }
                }
                _ => {}
            }
        }
        write(&mut writer, &ToViewer::Ended("done here".into()));
        seen.unwrap()
    });
    let ended = run("RemoteSync: host@ann", hello, connect);
    assert_eq!(format!("{:#}", ended.unwrap_err()), "done here");
    let px = host.join().unwrap();
    for (got, want) in px.iter().zip([20i32, 100, 200]) {
        assert!((i32::from(*got) - want).abs() <= 12, "the picture: {px:?}");
    }
    let first: Hello = wire::read(&mut first_heard.lock().unwrap().as_slice()).unwrap();
    assert_eq!(first.monitor, None);
    let heard = heard.lock().unwrap().clone();
    let mut r = heard.as_slice();
    let again: Hello = wire::read(&mut r).unwrap();
    assert_eq!(again.monitor, Some(0), "the same monitor again");
    let mut said = Vec::new();
    while let Ok(m) = wire::read::<ToHost>(&mut r) {
        said.push(m);
    }
    println!("{said:?}");
    assert!(said.iter().any(|m| matches!(m, ToHost::Pointer { x, y }
        if (x - 0.25).abs() < 0.01 && (y - 0.5).abs() < 0.01)));
    let copied: Vec<_> = said
        .iter()
        .filter(|m| matches!(m, ToHost::Clipboard(_)))
        .collect();
    assert_eq!(copied, [&ToHost::Clipboard("copied here".into())], "once");
    for down in [true, false] {
        let button = remotesync_input::Button::Left;
        assert!(
            said.contains(&ToHost::Input(remotesync_input::Event::Button {
                button,
                down
            }))
        );
        assert!(said.contains(&ToHost::Input(remotesync_input::Event::Key {
            usage: 0x04,
            down
        })));
    }
}
