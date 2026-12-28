//! X11: XTest injects; capturing grabs the pointer and keyboard on the root
//! window (with an invisible cursor) and measures motion by putting the
//! pointer back in the middle after each move.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ButtonPressEvent, ConnectionExt as _, Cursor,
    EventMask, GrabMode, GrabStatus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyPressEvent,
    MOTION_NOTIFY_EVENT, Pixmap, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::{CURRENT_TIME, NONE};

use crate::keys::KeySink;
use crate::{Access, Bounds, Button, Capture, Desktop, Event, Measured, confine, keymap};

/// X11 keycodes are evdev codes plus 8.
const KEYCODE_OFFSET: u16 = 8;
/// One wheel notch.
const NOTCH: i32 = 120;

pub struct X11Desktop {
    /// The display (`$DISPLAY` when None).
    display: Option<String>,
    conn: RustConnection,
    root: Window,
    held: Mutex<Held>,
    /// When the X server was last asked whether it is there, and whether
    /// it was (see [`Desktop::alive`]).
    liveness: Mutex<(Instant, bool)>,
}

/// How often [`Desktop::alive`] asks the X server.
const ALIVE_EVERY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Held {
    keys: HashSet<u8>,
    buttons: HashSet<u8>,
    /// Scrolling not yet a whole notch (x, y).
    wheel: (i32, i32),
}

impl X11Desktop {
    pub fn open(display: Option<&str>) -> Result<X11Desktop> {
        let (conn, screen) = x11rb::connect(display).context("connecting to the X server")?;
        let screens = &conn.setup().roots;
        let root = screens.get(screen).context("no such X screen")?.root;
        conn.xtest_get_version(2, 2)?
            .reply()
            .context("the X server has no XTEST extension")?;
        Ok(X11Desktop {
            display: display.map(str::to_string),
            conn,
            root,
            held: Mutex::new(Held::default()),
            liveness: Mutex::new((Instant::now(), true)),
        })
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn
            .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x, y, NONE as u8)?;
        Ok(())
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn button_code(b: Button) -> u8 {
    match b {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
        Button::Back => 8,
        Button::Forward => 9,
    }
}

fn to_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

impl Desktop for X11Desktop {
    fn bounds(&self) -> Result<Bounds> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        Ok(Bounds {
            x: 0,
            y: 0,
            width: g.width as i32,
            height: g.height as i32,
        })
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        Ok(self.measured()?.iter().map(|m| m.bounds).collect())
    }

    fn measured(&self) -> Result<Vec<Measured>> {
        // RandR's monitors; the whole root window without them.
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.monitors)
            .unwrap_or_default();
        if monitors.is_empty() {
            return Ok(vec![Measured::unknown(self.bounds()?)]);
        }
        Ok(monitors
            .iter()
            .map(|m| Measured {
                bounds: Bounds {
                    x: m.x as i32,
                    y: m.y as i32,
                    width: m.width as i32,
                    height: m.height as i32,
                },
                mm: Some((m.width_in_millimeters, m.height_in_millimeters)),
                scale: 1.0,
            })
            .collect())
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok((p.root_x as i32, p.root_y as i32))
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        self.conn
            .warp_pointer(NONE, self.root, 0, 0, 0, 0, to_i16(x), to_i16(y))?;
        self.conn.flush()?;
        Ok(())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        match *event {
            Event::Motion { dx, dy } => {
                let (x, y) = self.pointer()?;
                let (x, y) = confine(&self.displays()?, (x, y), (x + dx, y + dy));
                self.fake(MOTION_NOTIFY_EVENT, 0, to_i16(x), to_i16(y))?;
                self.conn.flush()?;
                return Ok((x, y));
            }
            Event::Button { button, down } => {
                let code = button_code(button);
                let mut held = self.held();
                let kind = if down {
                    held.buttons.insert(code);
                    BUTTON_PRESS_EVENT
                } else {
                    held.buttons.remove(&code);
                    BUTTON_RELEASE_EVENT
                };
                drop(held);
                self.fake(kind, code, 0, 0)?;
            }
            Event::Wheel { dx, dy, .. } => {
                let clicks = {
                    let mut held = self.held();
                    held.wheel.0 += dx;
                    held.wheel.1 += dy;
                    let (cx, cy) = (held.wheel.0 / NOTCH, held.wheel.1 / NOTCH);
                    held.wheel.0 -= cx * NOTCH;
                    held.wheel.1 -= cy * NOTCH;
                    (cx, cy)
                };
                // 4/5: up/down, 6/7: left/right.
                let (vertical, horizontal) = (
                    if clicks.1 > 0 { 4 } else { 5 },
                    if clicks.0 > 0 { 7 } else { 6 },
                );
                for (code, n) in [(vertical, clicks.1.abs()), (horizontal, clicks.0.abs())] {
                    for _ in 0..n {
                        self.fake(BUTTON_PRESS_EVENT, code, 0, 0)?;
                        self.fake(BUTTON_RELEASE_EVENT, code, 0, 0)?;
                    }
                }
            }
            Event::Key { usage, down } => {
                let Some(evdev) = keymap::to_evdev(usage) else {
                    return self.pointer();
                };
                let code = (evdev + KEYCODE_OFFSET).min(255) as u8;
                let mut held = self.held();
                let kind = if down {
                    held.keys.insert(code);
                    KEY_PRESS_EVENT
                } else {
                    held.keys.remove(&code);
                    KEY_RELEASE_EVENT
                };
                drop(held);
                self.fake(kind, code, 0, 0)?;
            }
        }
        self.conn.flush()?;
        self.pointer()
    }

    /// Whether the X server is still there: a round trip, at most once a
    /// second. A server that went away (the session ended, or the display
    /// server restarted, even at the same `DISPLAY`) stays gone for this
    /// connection, so a daemon starts again for the next session.
    fn alive(&self) -> bool {
        let mut l = self.liveness.lock().unwrap_or_else(|p| p.into_inner());
        if !l.1 || l.0.elapsed() < ALIVE_EVERY {
            return l.1;
        }
        let there = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        *l = (Instant::now(), there);
        if !there {
            log::info!("the X server went away");
        }
        there
    }

    fn release_all(&self) {
        let held = std::mem::take(&mut *self.held());
        for code in held.keys {
            let _ = self.fake(KEY_RELEASE_EVENT, code, 0, 0);
        }
        for code in held.buttons {
            let _ = self.fake(BUTTON_RELEASE_EVENT, code, 0, 0);
        }
        let _ = self.conn.flush();
    }

    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        let display = self.display.clone();
        start_capture("x11-capture", move |stop, ready| {
            capture_loop(display.as_deref(), sink, stop, ready)
        })
    }

    fn access(&self) -> Access {
        Access {
            inject: true,
            capture: true,
        }
    }

    fn request_access(&self) {}
}

/// Takes the keyboard alone (see [`crate::take_keys`]), for `window`.
pub(crate) fn take_keys(window: Option<u32>, sink: KeySink) -> Result<Box<dyn Capture>> {
    start_capture("x11-keys", move |stop, ready| {
        keys_loop(window, sink, stop, ready)
    })
}

/// Runs a capture on a thread of its own, once it says that it is ready.
fn start_capture(
    name: &str,
    run: impl FnOnce(&AtomicBool, &std::sync::mpsc::Sender<Result<()>>) -> Result<()> + Send + 'static,
) -> Result<Box<dyn Capture>> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if let Err(e) = run(&stop, &ready_tx) {
                    log::warn!("input capture: {e:#}");
                    let _ = ready_tx.send(Err(e));
                }
            })?
    };
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(Box::new(X11Capture {
            stop,
            thread: Some(thread),
        })),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            bail!("could not take the keyboard and mouse")
        }
    }
}

struct X11Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture for X11Capture {}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Grabs the keyboard on its own connection, and sends its keys to `sink`
/// until `stop`, or until that has enough. The grab is on `window`, which
/// has the focus: on another one, it would lose it.
fn keys_loop(
    window: Option<u32>,
    mut sink: KeySink,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .context("no such X screen")?
        .root;
    report_repeats_as_presses(&conn);
    let deadline = Instant::now() + Duration::from_millis(500);
    while !grab_keyboard(&conn, window.unwrap_or(root))? {
        if Instant::now() > deadline {
            bail!("another program holds the keyboard");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = ready.send(Ok(()));
    let mut keys_down = HashSet::new();
    let mut taking = true;
    while taking && !stop.load(Ordering::SeqCst) {
        let Some(event) = conn.poll_for_event()? else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        if let XEvent::KeyPress(e) | XEvent::KeyRelease(e) = event
            && let Some(key) = on_key(&e, &mut keys_down)
        {
            taking = sink(key);
        }
    }
    conn.ungrab_keyboard(CURRENT_TIME)?;
    conn.flush()?;
    Ok(())
}

/// Grabs the keyboard: false if another client holds it.
fn grab_keyboard(conn: &RustConnection, window: Window) -> Result<bool> {
    let k = conn
        .grab_keyboard(
            false,
            window,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )?
        .reply()?;
    Ok(k.status == GrabStatus::SUCCESS)
}

/// The key of a press or release, unless it is a repeat or unknown.
fn on_key(e: &KeyPressEvent, keys_down: &mut HashSet<u16>) -> Option<Event> {
    let down = e.response_type & 0x7f == KEY_PRESS_EVENT;
    let usage = (e.detail as u16)
        .checked_sub(KEYCODE_OFFSET)
        .and_then(keymap::from_evdev)?;
    let news = if down {
        keys_down.insert(usage)
    } else {
        keys_down.remove(&usage);
        true
    };
    news.then_some(Event::Key { usage, down })
}

/// Grabs the pointer and keyboard on its own connection, sends what it
/// gets to `sink` until `stop`, then lets go.
fn capture_loop(
    display: Option<&str>,
    mut sink: Box<dyn FnMut(Event) + Send>,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let (conn, screen) = x11rb::connect(display).context("connecting to the X server")?;
    let screens = &conn.setup().roots;
    let s = screens.get(screen).context("no such X screen")?;
    let (root, cx, cy) = (
        s.root,
        (s.width_in_pixels / 2) as i16,
        (s.height_in_pixels / 2) as i16,
    );

    report_repeats_as_presses(&conn);
    let (pixmap, cursor) = invisible_cursor(&conn, root)?;
    grab(&conn, root, cursor)?;
    conn.warp_pointer(NONE, root, 0, 0, 0, 0, cx, cy)?;
    conn.flush()?;
    let _ = ready.send(Ok(()));

    let mut keys_down = HashSet::new();
    while !stop.load(Ordering::SeqCst) {
        let mut idle = true;
        let (mut dx, mut dy) = (0i32, 0i32);
        while let Some(event) = conn.poll_for_event()? {
            idle = false;
            match event {
                XEvent::MotionNotify(e) => {
                    if (e.root_x, e.root_y) != (cx, cy) {
                        dx += (e.root_x - cx) as i32;
                        dy += (e.root_y - cy) as i32;
                    }
                }
                XEvent::ButtonPress(e) | XEvent::ButtonRelease(e) => on_button(&e, &mut *sink),
                XEvent::KeyPress(e) | XEvent::KeyRelease(e) => {
                    if let Some(key) = on_key(&e, &mut keys_down) {
                        sink(key);
                    }
                }
                _ => {}
            }
        }
        if (dx, dy) != (0, 0) {
            sink(Event::Motion { dx, dy });
            conn.warp_pointer(NONE, root, 0, 0, 0, 0, cx, cy)?;
            conn.flush()?;
        }
        if idle {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    conn.ungrab_keyboard(CURRENT_TIME)?;
    conn.ungrab_pointer(CURRENT_TIME)?;
    conn.free_cursor(cursor)?;
    conn.free_pixmap(pixmap)?;
    conn.flush()?;
    Ok(())
}

/// Asks for a held key's repeats as presses alone.
fn report_repeats_as_presses(conn: &RustConnection) {
    // A held key repeats as presses alone (no fake releases), so repeats
    // can be told apart and dropped: the other side repeats on its own.
    if conn
        .xkb_use_extension(1, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.supported)
    {
        let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
        let _ = conn
            .xkb_per_client_flags(
                xkb::ID::USE_CORE_KBD.into(),
                flag,
                flag,
                xkb::BoolCtrl::from(0u32),
                xkb::BoolCtrl::from(0u32),
                xkb::BoolCtrl::from(0u32),
            )
            .map(|c| c.reply());
    }
}

/// A cursor that shows nothing, with the bitmap it is made of.
fn invisible_cursor(conn: &RustConnection, root: Window) -> Result<(Pixmap, Cursor)> {
    // An invisible cursor: a 1×1 empty bitmap as both shape and mask.
    let pixmap = conn.generate_id()?;
    conn.create_pixmap(1, pixmap, root, 1, 1)?;
    let cursor = conn.generate_id()?;
    conn.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;
    Ok((pixmap, cursor))
}

/// Grabs the pointer (showing `cursor`) and the keyboard.
fn grab(conn: &RustConnection, root: Window, cursor: Cursor) -> Result<()> {
    // Another client (a menu, a drag) may hold a grab for a moment.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let mask = EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
        let p = conn
            .grab_pointer(
                false,
                root,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                NONE,
                cursor,
                CURRENT_TIME,
            )?
            .reply()?;
        if p.status == GrabStatus::SUCCESS {
            if grab_keyboard(conn, root)? {
                return Ok(());
            }
            conn.ungrab_pointer(CURRENT_TIME)?;
        }
        if Instant::now() > deadline {
            conn.flush()?;
            bail!("another program holds the keyboard or mouse");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A button, or a wheel's notch (the wheel is buttons 4 to 7).
fn on_button(e: &ButtonPressEvent, sink: &mut dyn FnMut(Event)) {
    let down = e.response_type & 0x7f == BUTTON_PRESS_EVENT;
    let button = match e.detail {
        1 => Some(Button::Left),
        2 => Some(Button::Middle),
        3 => Some(Button::Right),
        8 => Some(Button::Back),
        9 => Some(Button::Forward),
        _ => None,
    };
    if let Some(button) = button {
        sink(Event::Button { button, down });
    } else if down {
        let (wx, wy) = match e.detail {
            4 => (0, NOTCH),
            5 => (0, -NOTCH),
            6 => (-NOTCH, 0),
            7 => (NOTCH, 0),
            _ => (0, 0),
        };
        if (wx, wy) != (0, 0) {
            sink(Event::Wheel {
                dx: wx,
                dy: wy,
                trackpad: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A display server that goes away is noticed (a daemon then starts
    /// again for the next session). Needs Xvfb; skipped without it.
    #[test]
    fn a_server_that_goes_away_is_not_alive() {
        let display = ":99";
        let Ok(mut xvfb) = std::process::Command::new("Xvfb")
            .args([display, "-nolisten", "tcp", "-screen", "0", "640x480x24"])
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("no Xvfb: skipped");
            return;
        };
        let mut desktop = None;
        for _ in 0..50 {
            if let Ok(d) = X11Desktop::open(Some(display)) {
                desktop = Some(d);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let Some(d) = desktop else {
            let _ = xvfb.kill();
            panic!("Xvfb did not start on {display}");
        };
        assert!(d.alive());
        xvfb.kill().unwrap();
        xvfb.wait().unwrap();
        // Within a second, the last answer stands; after it, the server
        // is asked again.
        std::thread::sleep(ALIVE_EVERY + Duration::from_millis(100));
        assert!(!d.alive());
        assert!(!d.alive(), "gone stays gone");
    }
}
