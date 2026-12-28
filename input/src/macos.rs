//! macOS: Quartz events. Injecting posts them at the HID level (needs
//! Accessibility); capturing is an event tap that swallows local input
//! (needs Input Monitoring too) while the pointer is hidden and held still.

mod capture;
mod session;
mod settings;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use core_foundation_sys::base::CFTypeRef;
use core_foundation_sys::dictionary::CFDictionaryRef;
use core_foundation_sys::mach_port::CFMachPortRef;
use core_foundation_sys::string::CFStringRef;
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

use crate::keys::KeySink;
use crate::{Access, Bounds, Button, Capture, Desktop, Event, Measured, around, confine, keymap};
use capture::{capture_loop, keys_loop};
use session::note_secure_input;
use settings::pref_int;

pub use session::{lock_screen, screen_is_locked};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    // Deprecated, but the only way to ask.
    fn CGCursorIsVisible() -> u32;
    // Private, long-standing (Deskflow and others rely on it): lets an app
    // that isn't in front hide the cursor.
    fn _CGSDefaultConnection() -> i32;
    fn CGSSetConnectionProperty(
        connection: i32,
        target: i32,
        key: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
}

/// One wheel notch.
const NOTCH: i32 = 120;

/// Clicks closer than this (and near each other) count as a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Modifier keys by macOS key code: the side-independent flag, and the
/// device-dependent bit telling left from right.
const MODIFIERS: &[(u16, u64, u64)] = &[
    (0x38, 0x0002_0000, 0x0002), // left shift
    (0x3C, 0x0002_0000, 0x0004), // right shift
    (0x3B, 0x0004_0000, 0x0001), // left control
    (0x3E, 0x0004_0000, 0x2000), // right control
    (0x3A, 0x0008_0000, 0x0020), // left option
    (0x3D, 0x0008_0000, 0x0040), // right option
    (0x37, 0x0010_0000, 0x0008), // left command
    (0x36, 0x0010_0000, 0x0010), // right command
];
const CAPS_LOCK: u16 = 0x39;

fn modifier(code: u16) -> Option<(u64, u64)> {
    MODIFIERS.iter().find(|m| m.0 == code).map(|m| (m.1, m.2))
}

fn source() -> Result<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| anyhow!("no event source"))
}

pub struct MacDesktop {
    held: Arc<Mutex<Held>>,
    /// macOS doesn't repeat injected keys: this does.
    repeat: crate::repeat::Repeater,
}

#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<Button>,
    /// Modifier keys held, by key code (for the events' flags).
    modifiers: HashSet<u16>,
    /// The last press, for double clicks: button, when, where, count.
    last_click: Option<(Button, Instant, (i32, i32), i64)>,
    /// Scrolling not yet a whole notch (x, y).
    wheel: (i32, i32),
}

impl Held {
    fn flags(&self) -> CGEventFlags {
        let bits = self
            .modifiers
            .iter()
            .filter_map(|&c| modifier(c))
            .fold(0u64, |acc, (generic, side)| acc | generic | side);
        CGEventFlags::from_bits_retain(bits)
    }
}

impl MacDesktop {
    pub fn open() -> Result<MacDesktop> {
        let held: Arc<Mutex<Held>> = Arc::default();
        // The user's key repeat settings, in 15 ms ticks (macOS's
        // defaults without them).
        let tick = |key: &str, default: i64| {
            Duration::from_millis(15 * pref_int(key).unwrap_or(default).clamp(1, 200) as u64)
        };
        let repeat = {
            let held = held.clone();
            crate::repeat::Repeater::new(
                tick("InitialKeyRepeat", 25),
                tick("KeyRepeat", 6),
                move |code| {
                    let flags = held.lock().unwrap_or_else(|p| p.into_inner()).flags();
                    if let Ok(src) = source()
                        && let Ok(e) = CGEvent::new_keyboard_event(src, code, true)
                    {
                        e.set_flags(flags);
                        e.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
                        e.post(CGEventTapLocation::HID);
                    }
                },
            )
        };
        unsafe {
            log::info!(
                "macOS permissions: accessibility {}, post events {}, input monitoring {}",
                AXIsProcessTrusted() != 0,
                CGPreflightPostEventAccess(),
                CGPreflightListenEventAccess()
            );
        }
        Ok(MacDesktop { held, repeat })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mouse(&self, kind: CGEventType, at: (i32, i32), button: CGMouseButton) -> Result<CGEvent> {
        let point = CGPoint::new(at.0 as f64, at.1 as f64);
        CGEvent::new_mouse_event(source()?, kind, point, button)
            .map_err(|()| anyhow!("could not make a mouse event"))
    }

    fn post_button(&self, button: Button, down: bool, at: (i32, i32)) -> Result<()> {
        let (kind, cg, number) = match (button, down) {
            (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left, 0),
            (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left, 0),
            (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right, 1),
            (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right, 1),
            (b, true) => (
                CGEventType::OtherMouseDown,
                CGMouseButton::Center,
                other_number(b),
            ),
            (b, false) => (
                CGEventType::OtherMouseUp,
                CGMouseButton::Center,
                other_number(b),
            ),
        };
        let clicks = {
            let mut held = self.held();
            if down {
                held.buttons.insert(button);
                let n = match held.last_click {
                    Some((b, t, p, n))
                        if b == button
                            && t.elapsed() < DOUBLE_CLICK
                            && (p.0 - at.0).abs() <= 4
                            && (p.1 - at.1).abs() <= 4 =>
                    {
                        n + 1
                    }
                    _ => 1,
                };
                held.last_click = Some((button, Instant::now(), at, n));
                n
            } else {
                held.buttons.remove(&button);
                held.last_click.map_or(1, |c| c.3)
            }
        };
        let e = self.mouse(kind, at, cg)?;
        e.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, clicks);
        e.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn post_key(&self, code: u16, down: bool) -> Result<()> {
        let flags = {
            let mut held = self.held();
            if down {
                held.keys.insert(code);
            } else {
                held.keys.remove(&code);
            }
            if modifier(code).is_some() {
                if down {
                    held.modifiers.insert(code);
                } else {
                    held.modifiers.remove(&code);
                }
            }
            held.flags()
        };
        let e = CGEvent::new_keyboard_event(source()?, code, down)
            .map_err(|()| anyhow!("could not make a key event"))?;
        if modifier(code).is_some() || code == CAPS_LOCK {
            e.set_type(CGEventType::FlagsChanged);
        }
        e.set_flags(flags);
        e.post(CGEventTapLocation::HID);
        Ok(())
    }
}

fn other_number(b: Button) -> i64 {
    match b {
        Button::Back => 3,
        Button::Forward => 4,
        _ => 2,
    }
}

/// The displays in use.
fn active() -> Result<Vec<CGDisplay>> {
    let ids = CGDisplay::active_displays().map_err(|e| anyhow!("listing displays: {e}"))?;
    Ok(ids.into_iter().map(CGDisplay::new).collect())
}

fn points(d: &CGDisplay) -> Bounds {
    let b = d.bounds();
    Bounds {
        x: b.origin.x as i32,
        y: b.origin.y as i32,
        width: b.size.width as i32,
        height: b.size.height as i32,
    }
}

impl Desktop for MacDesktop {
    fn bounds(&self) -> Result<Bounds> {
        around(&self.displays()?).ok_or_else(|| anyhow!("no displays"))
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        let displays: Vec<Bounds> = active()?.iter().map(points).collect();
        if displays.is_empty() {
            bail!("no displays");
        }
        Ok(displays)
    }

    fn measured(&self) -> Result<Vec<Measured>> {
        Ok(active()?
            .iter()
            .map(|d| {
                let mm = d.screen_size();
                Measured {
                    bounds: points(d),
                    mm: Some((mm.width.round() as u32, mm.height.round() as u32)),
                    scale: 1.0,
                }
            })
            .collect())
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        let e = CGEvent::new(source()?).map_err(|()| anyhow!("no event"))?;
        let p = e.location();
        Ok((p.x as i32, p.y as i32))
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        CGDisplay::warp_mouse_cursor_position(CGPoint::new(x as f64, y as f64))
            .map_err(|e| anyhow!("moving the pointer: {e}"))?;
        // Without this, macOS ignores the mouse for a moment after a warp.
        unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        Ok(())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        let here = self.pointer()?;
        match *event {
            Event::Motion { dx, dy } => {
                let to = confine(&self.displays()?, here, (here.0 + dx, here.1 + dy));
                let (kind, button) = {
                    let held = self.held();
                    if held.buttons.contains(&Button::Left) {
                        (CGEventType::LeftMouseDragged, CGMouseButton::Left)
                    } else if held.buttons.contains(&Button::Right) {
                        (CGEventType::RightMouseDragged, CGMouseButton::Right)
                    } else if !held.buttons.is_empty() {
                        (CGEventType::OtherMouseDragged, CGMouseButton::Center)
                    } else {
                        (CGEventType::MouseMoved, CGMouseButton::Left)
                    }
                };
                let e = self.mouse(kind, to, button)?;
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
                e.post(CGEventTapLocation::HID);
                return Ok(to);
            }
            Event::Button { button, down } => self.post_button(button, down, here)?,
            Event::Wheel { dx, dy, .. } => {
                let (lines_x, lines_y) = {
                    let mut held = self.held();
                    held.wheel.0 += dx;
                    held.wheel.1 += dy;
                    let (lx, ly) = (held.wheel.0 / NOTCH, held.wheel.1 / NOTCH);
                    held.wheel.0 -= lx * NOTCH;
                    held.wheel.1 -= ly * NOTCH;
                    (lx, ly)
                };
                if (lines_x, lines_y) != (0, 0) {
                    // Wheel 1 is vertical (positive: up), wheel 2 horizontal
                    // (positive: left). Synthetic scrolling isn't inverted
                    // by "natural scrolling".
                    let e = CGEvent::new_scroll_event(
                        source()?,
                        ScrollEventUnit::LINE,
                        2,
                        lines_y,
                        -lines_x,
                        0,
                    )
                    .map_err(|()| anyhow!("could not make a scroll event"))?;
                    e.post(CGEventTapLocation::HID);
                }
            }
            Event::Key { usage, down } => {
                if down {
                    note_secure_input();
                }
                if let Some(code) = keymap::to_mac(usage) {
                    self.post_key(code, down)?;
                    if modifier(code).is_none() && code != CAPS_LOCK {
                        if down {
                            self.repeat.press(code);
                        } else {
                            self.repeat.release(code);
                        }
                    }
                }
            }
        }
        Ok(here)
    }

    fn release_all(&self) {
        self.repeat.stop();
        let (keys, buttons) = {
            let held = self.held();
            (held.keys.clone(), held.buttons.clone())
        };
        for code in keys {
            let _ = self.post_key(code, false);
        }
        let here = self.pointer().unwrap_or((0, 0));
        for b in buttons {
            let _ = self.post_button(b, false, here);
        }
        *self.held() = Held::default();
    }

    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            bail!("sharing this Mac's keyboard and mouse requires Accessibility");
        }
        // Without Input Monitoring, ask for it: macOS lists an app under
        // Input Monitoring only once it has asked (or tried to watch the
        // keyboard). The tap below is tried anyway, and fails without it.
        let listening = unsafe { CGPreflightListenEventAccess() };
        if !listening {
            unsafe { CGRequestListenEventAccess() };
        }
        start_capture("mac-capture", move |stop, ready| {
            capture_loop(sink, stop, ready);
        })
    }

    fn access(&self) -> Access {
        // Posting events is checked apart from Accessibility: without it,
        // macOS drops injected keys (a rebuilt app can have one, not the
        // other, until it's started again).
        let inject =
            unsafe { AXIsProcessTrusted() } != 0 && unsafe { CGPreflightPostEventAccess() };
        let listen = unsafe { CGPreflightListenEventAccess() };
        Access {
            inject,
            capture: inject && listen,
        }
    }

    fn request_access(&self) {
        // A permission granted to another build of this app (ad-hoc signed,
        // each build is a different app to macOS) stays listed, switched on,
        // but doesn't count, and asking again does nothing while it's
        // there: clear it first. Only what isn't working now is cleared.
        if let Some(id) = bundle_id() {
            let reset = |service: &str| {
                let _ = std::process::Command::new("/usr/bin/tccutil")
                    .args(["reset", service, &id])
                    .status();
            };
            if unsafe { AXIsProcessTrusted() } == 0 {
                reset("Accessibility");
            }
            if !unsafe { CGPreflightListenEventAccess() } {
                reset("ListenEvent");
            }
        }
        unsafe {
            let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let options = CFDictionary::from_CFType_pairs(&[(
                key.as_CFType(),
                CFBoolean::true_value().as_CFType(),
            )]);
            AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
            CGRequestPostEventAccess();
            CGRequestListenEventAccess();
        }
    }
}

/// This app's bundle identifier (None outside an app bundle).
fn bundle_id() -> Option<String> {
    use core_foundation_sys::bundle::{CFBundleGetIdentifier, CFBundleGetMainBundle};
    unsafe {
        let bundle = CFBundleGetMainBundle();
        if bundle.is_null() {
            return None;
        }
        let id = CFBundleGetIdentifier(bundle);
        if id.is_null() {
            return None;
        }
        Some(CFString::wrap_under_get_rule(id).to_string())
    }
}

impl Capture for MacCapture {}

/// Takes the keyboard alone (see [`crate::take_keys`]).
pub(crate) fn take_keys(sink: KeySink) -> Result<Box<dyn Capture>> {
    // Asked for first: macOS lists an app under Input Monitoring only once
    // it has asked.
    let permitted = unsafe {
        let listening = CGPreflightListenEventAccess() || CGRequestListenEventAccess();
        AXIsProcessTrusted() != 0 && listening
    };
    if !permitted {
        bail!("macOS does not permit it (Accessibility and Input Monitoring)");
    }
    start_capture("mac-keys", move |stop, ready| keys_loop(sink, stop, ready))
}

/// Runs a capture on a thread of its own, once it says that it is ready.
fn start_capture(
    name: &str,
    run: impl FnOnce(&AtomicBool, &std::sync::mpsc::Sender<Result<()>>) + Send + 'static,
) -> Result<Box<dyn Capture>> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(&stop, &ready_tx))?
    };
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(Box::new(MacCapture {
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

struct MacCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
