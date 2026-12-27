//! macOS: Quartz events. Injecting posts them at the HID level (needs
//! Accessibility); capturing is an event tap that swallows local input
//! (needs Input Monitoring too) while the pointer is hidden and held still.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode};
use core_foundation::string::CFString;
use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFTypeRef};
use core_foundation_sys::dictionary::CFDictionaryRef;
use core_foundation_sys::mach_port::CFMachPortRef;
use core_foundation_sys::number::CFBooleanGetTypeID;
use core_foundation_sys::preferences::{CFPreferencesCopyAppValue, kCFPreferencesAnyApplication};
use core_foundation_sys::string::CFStringRef;
use core_graphics::display::CGDisplay;
use std::ffi::c_void;

use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CGMouseButton, CallbackResult, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use foreign_types::ForeignType;

use crate::{Access, Bounds, Button, Capture, Desktop, Event, Measured, around, confine, keymap};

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

/// Lets this app hide the cursor while it isn't the one in front (it
/// rarely is while sharing).
fn hide_cursor_in_background() {
    unsafe {
        let key = CFString::new("SetsCursorInBackground");
        let c = _CGSDefaultConnection();
        CGSSetConnectionProperty(
            c,
            c,
            key.as_concrete_TypeRef(),
            CFBoolean::true_value().as_CFTypeRef(),
        );
    }
}

/// One wheel notch.
const NOTCH: i32 = 120;
/// Pixels of trackpad scrolling taken as one notch.
const PIXELS_PER_NOTCH: i64 = 10;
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
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("mac-capture".into())
                .spawn(move || capture_loop(sink, &stop, &ready_tx))?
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

/// Locks the screen. macOS has no public call for it: this is the login
/// framework's, which the Apple menu's Lock Screen uses (looked up when
/// needed, so that a macOS without it only fails here).
pub fn lock_screen() -> Result<()> {
    unsafe extern "C" {
        fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut c_void;
        fn dlsym(library: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }
    const RTLD_LAZY: i32 = 1;
    let locked = || {
        // SAFETY: a dictionary this owns (+1), or null outside a graphical
        // session.
        let session = unsafe {
            let d = CGSessionCopyCurrentDictionary();
            if d.is_null() {
                return false;
            }
            CFDictionary::<CFString, core_foundation::base::CFType>::wrap_under_create_rule(d)
        };
        session
            .find(CFString::from_static_string("CGSSessionScreenIsLocked"))
            .and_then(|v| v.downcast::<CFBoolean>())
            .is_some_and(bool::from)
    };
    // SAFETY: a system library that stays loaded; the function takes nothing
    // and returns a status.
    let status = unsafe {
        let library = dlopen(
            c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login".as_ptr(),
            RTLD_LAZY,
        );
        if library.is_null() {
            bail!("the login framework of macOS is missing");
        }
        let lock = dlsym(library, c"SACLockScreenImmediate".as_ptr());
        if lock.is_null() {
            bail!("this version of macOS does not support locking the screen");
        }
        let lock: unsafe extern "C" fn() -> i32 = std::mem::transmute(lock);
        lock()
    };
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if locked() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("macOS did not lock the screen (status {status})")
}

struct MacCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture for MacCapture {}

impl Drop for MacCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// macOS drops typed keys from other programs while Secure Input is on (a
/// password field, Terminal's Secure Keyboard Entry, a password manager,
/// or an app that left it on): logs it, and who holds it, once each time
/// it's found on.
fn note_secure_input() {
    use std::sync::atomic::AtomicBool;
    static ON: AtomicBool = AtomicBool::new(false);
    let on = unsafe { IsSecureEventInputEnabled() } != 0;
    if ON.swap(on, Ordering::Relaxed) == on || !on {
        return;
    }
    // Who: the session's kCGSSessionSecureInputPID, by name.
    let _ = std::thread::Builder::new()
        .name("secure-input".into())
        .spawn(|| {
            let holder = std::process::Command::new("/usr/sbin/ioreg")
                .args(["-l", "-w", "0", "-d", "4", "-c", "IOConsoleUsers"])
                .output()
                .ok()
                .and_then(|o| {
                    let text = String::from_utf8_lossy(&o.stdout).into_owned();
                    let at = text.find("kCGSSessionSecureInputPID\"=")?;
                    let rest = &text[at + "kCGSSessionSecureInputPID\"=".len()..];
                    let pid: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    let name = std::process::Command::new("/bin/ps")
                        .args(["-o", "comm=", "-p", &pid])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    Some(format!("{name} (pid {pid})"))
                })
                .unwrap_or_else(|| "an unknown app".into());
            log::warn!(
                "keyboard and mouse: macOS Secure Input is on, held by {holder}: keys typed from other computers are dropped until it is off"
            );
        });
}

/// A number from the user's global preferences (e.g. key repeat).
fn pref_int(key: &str) -> Option<i64> {
    use core_foundation::number::CFNumber;
    use core_foundation_sys::number::CFNumberGetTypeID;
    unsafe {
        let key = CFString::new(key);
        let v: CFTypeRef =
            CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), kCFPreferencesAnyApplication);
        if v.is_null() {
            return None;
        }
        if CFGetTypeID(v) != CFNumberGetTypeID() {
            CFRelease(v);
            return None;
        }
        CFNumber::wrap_under_create_rule(v as _).to_i64()
    }
}

/// Whether macOS inverts scrolling ("natural scrolling"; on unless turned
/// off). Captured scrolling is turned back to the device's own direction.
fn system_natural_scrolling() -> bool {
    unsafe {
        let key = CFString::new("com.apple.swipescrolldirection");
        let v: CFTypeRef =
            CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), kCFPreferencesAnyApplication);
        if v.is_null() {
            return true;
        }
        let natural = if CFGetTypeID(v) == CFBooleanGetTypeID() {
            bool::from(CFBoolean::wrap_under_get_rule(v as _))
        } else {
            true
        };
        CFRelease(v);
        natural
    }
}

/// Trackpad gestures (swipes, pinches, rotations; Mission Control and
/// switching spaces): event types the core-graphics crate has no names
/// for. Dropped while capturing.
const GESTURES: &[u32] = &[18, 19, 20, 29, 30, 31, 32, 33, 34, 37];

/// The event types the core-graphics crate names (its callback mustn't see
/// any other: they'd be invalid values of its enum).
fn known(t: u32) -> Option<CGEventType> {
    use CGEventType::*;
    Some(match t {
        0 => Null,
        1 => LeftMouseDown,
        2 => LeftMouseUp,
        3 => RightMouseDown,
        4 => RightMouseUp,
        5 => MouseMoved,
        6 => LeftMouseDragged,
        7 => RightMouseDragged,
        10 => KeyDown,
        11 => KeyUp,
        12 => FlagsChanged,
        22 => ScrollWheel,
        23 => TabletPointer,
        24 => TabletProximity,
        25 => OtherMouseDown,
        26 => OtherMouseUp,
        27 => OtherMouseDragged,
        0xFFFF_FFFE => TapDisabledByTimeout,
        0xFFFF_FFFF => TapDisabledByUserInput,
        _ => return None,
    })
}

type RawCallback = Box<dyn Fn(u32, &CGEvent) -> CallbackResult + Send>;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CGEventTapCreate"]
    fn CGEventTapCreateRaw(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: unsafe extern "C" fn(
            *const c_void,
            u32,
            core_graphics::sys::CGEventRef,
            *const c_void,
        ) -> core_graphics::sys::CGEventRef,
        user: *const c_void,
    ) -> CFMachPortRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortInvalidate(port: CFMachPortRef);
}

/// An event tap taking event types by number (the crate's takes only the
/// ones it names, and gestures aren't among them).
struct RawTap {
    port: core_foundation::mach_port::CFMachPort,
    _callback: Box<RawCallback>,
}

unsafe extern "C" fn raw_tap_callback(
    _proxy: *const c_void,
    kind: u32,
    event: core_graphics::sys::CGEventRef,
    user: *const c_void,
) -> core_graphics::sys::CGEventRef {
    let callback = unsafe { &*(user as *const RawCallback) };
    let e = std::mem::ManuallyDrop::new(unsafe { CGEvent::from_ptr(event) });
    match callback(kind, &e) {
        CallbackResult::Keep => event,
        CallbackResult::Drop => std::ptr::null_mut(),
        CallbackResult::Replace(n) => std::mem::ManuallyDrop::new(n).as_ptr(),
    }
}

impl RawTap {
    /// At the HID level, first in line, able to drop events.
    fn new(mask: u64, callback: RawCallback) -> Option<RawTap> {
        let callback = Box::new(callback);
        let user = &*callback as *const RawCallback as *const c_void;
        let port = unsafe {
            CGEventTapCreateRaw(
                CGEventTapLocation::HID as u32,
                CGEventTapPlacement::HeadInsertEventTap as u32,
                CGEventTapOptions::Default as u32,
                mask,
                raw_tap_callback,
                user,
            )
        };
        if port.is_null() {
            return None;
        }
        Some(RawTap {
            port: unsafe { core_foundation::mach_port::CFMachPort::wrap_under_create_rule(port) },
            _callback: callback,
        })
    }
}

impl Drop for RawTap {
    fn drop(&mut self) {
        unsafe { CFMachPortInvalidate(self.port.as_concrete_TypeRef()) };
    }
}

/// The event tap, on its own run loop, until `stop`.
fn capture_loop(
    sink: Box<dyn FnMut(Event) + Send>,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) {
    let natural = system_natural_scrolling();
    let sink = Mutex::new(sink);
    // The tap's port, to turn it back on if macOS disables it for being
    // slow (set once the tap exists).
    let port = Arc::new(AtomicUsize::new(0));
    // Set when this moves the pointer: macOS adds that jump to the next
    // movement's delta, which isn't the user's.
    let warped = Arc::new(AtomicBool::new(false));
    let emit = move |e: Event| (sink.lock().unwrap_or_else(|p| p.into_inner()))(e);

    let callback = {
        let port = port.clone();
        let warped = warped.clone();
        move |kind: CGEventType, event: &CGEvent| -> CallbackResult {
            let field = |f| event.get_integer_value_field(f);
            match kind {
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                    let p = port.load(Ordering::SeqCst);
                    if p != 0 {
                        unsafe { CGEventTapEnable(p as CFMachPortRef, true) };
                    }
                    return CallbackResult::Keep;
                }
                CGEventType::MouseMoved
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged => {
                    if warped.swap(false, Ordering::SeqCst) {
                        return CallbackResult::Drop;
                    }
                    let (dx, dy) = (
                        field(EventField::MOUSE_EVENT_DELTA_X),
                        field(EventField::MOUSE_EVENT_DELTA_Y),
                    );
                    if (dx, dy) != (0, 0) {
                        emit(Event::Motion {
                            dx: dx as i32,
                            dy: dy as i32,
                        });
                    }
                }
                CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => emit(Event::Button {
                    button: Button::Left,
                    down: matches!(kind, CGEventType::LeftMouseDown),
                }),
                CGEventType::RightMouseDown | CGEventType::RightMouseUp => emit(Event::Button {
                    button: Button::Right,
                    down: matches!(kind, CGEventType::RightMouseDown),
                }),
                CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
                    let button = match field(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
                        3 => Button::Back,
                        4 => Button::Forward,
                        _ => Button::Middle,
                    };
                    emit(Event::Button {
                        button,
                        down: matches!(kind, CGEventType::OtherMouseDown),
                    });
                }
                CGEventType::ScrollWheel => {
                    let continuous = field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0;
                    let notch = NOTCH as i64;
                    let (y, x) = if continuous {
                        (
                            field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) * notch
                                / PIXELS_PER_NOTCH,
                            field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2) * notch
                                / PIXELS_PER_NOTCH,
                        )
                    } else {
                        (
                            field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) * notch,
                            field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2) * notch,
                        )
                    };
                    // Back to the device's direction; axis 2 is positive to
                    // the left.
                    let sign = if natural { -1 } else { 1 };
                    let (dx, dy) = ((-x * sign) as i32, (y * sign) as i32);
                    if (dx, dy) != (0, 0) {
                        emit(Event::Wheel {
                            dx,
                            dy,
                            trackpad: continuous,
                        });
                    }
                }
                CGEventType::KeyDown | CGEventType::KeyUp => {
                    let down = matches!(kind, CGEventType::KeyDown);
                    if down && field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0 {
                        return CallbackResult::Drop; // the other side repeats
                    }
                    let code = field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                    if let Some(usage) = keymap::from_mac(code) {
                        emit(Event::Key { usage, down });
                    }
                }
                CGEventType::FlagsChanged => {
                    let code = field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                    let Some(usage) = keymap::from_mac(code) else {
                        return CallbackResult::Drop;
                    };
                    if code == CAPS_LOCK {
                        // One event per press: a press and a release there.
                        emit(Event::Key { usage, down: true });
                        emit(Event::Key { usage, down: false });
                    } else if let Some((_, side)) = modifier(code) {
                        let down = event.get_flags().bits() & side != 0;
                        emit(Event::Key { usage, down });
                    }
                }
                _ => return CallbackResult::Keep,
            }
            CallbackResult::Drop
        }
    };

    let kinds = vec![
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ];
    let mask = kinds.iter().fold(0u64, |m, &k| m | (1u64 << k as u64))
        | GESTURES.iter().fold(0u64, |m, &t| m | (1u64 << t));
    let me = std::process::id() as i64;
    let dispatch: RawCallback = Box::new(move |t: u32, event: &CGEvent| match known(t) {
        // This app's own (input from another computer, injected here):
        // through, never taken.
        Some(_)
            if event.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID) == me =>
        {
            CallbackResult::Keep
        }
        Some(kind) => callback(kind, event),
        // A gesture: this Mac mustn't act on it (switch spaces, go back).
        None if GESTURES.contains(&t) => CallbackResult::Drop,
        None => CallbackResult::Keep,
    });
    // Where the pointer stays meanwhile.
    // Where the pointer waits meanwhile: the middle of its display, away
    // from every edge (resting on one, macOS reveals a full-screen app's
    // menu bar or the Dock, and shows the cursor).
    let hold = source()
        .ok()
        .and_then(|s| CGEvent::new(s).ok())
        .map(|e| e.location())
        .map(|p| {
            CGDisplay::active_displays()
                .unwrap_or_default()
                .into_iter()
                .map(|id| CGDisplay::new(id).bounds())
                .find(|b| {
                    p.x >= b.origin.x
                        && p.x < b.origin.x + b.size.width
                        && p.y >= b.origin.y
                        && p.y < b.origin.y + b.size.height
                })
                .map(|b| {
                    CGPoint::new(
                        b.origin.x + b.size.width / 2.0,
                        b.origin.y + b.size.height / 2.0,
                    )
                })
                .unwrap_or(p)
        });
    // At the HID level, before the window server: dropped there, the
    // pointer doesn't move and nothing here sees a click (a session tap
    // only keeps events from apps).
    let tap = match RawTap::new(mask, dispatch) {
        Some(t) => t,
        None => {
            let _ = ready.send(Err(anyhow!(
                "sharing this Mac's keyboard and mouse requires Input Monitoring (macOS applies it once RemoteSync restarts)"
            )));
            return;
        }
    };
    port.store(tap.port.as_concrete_TypeRef() as usize, Ordering::SeqCst);
    let Ok(loop_source) = tap.port.create_runloop_source(0) else {
        let _ = ready.send(Err(anyhow!(
            "could not start watching the keyboard and mouse"
        )));
        return;
    };
    CFRunLoop::get_current().add_source(&loop_source, unsafe { kCFRunLoopCommonModes });
    unsafe { CGEventTapEnable(tap.port.as_concrete_TypeRef(), true) };
    // The pointer stays put and out of sight while input goes elsewhere.
    // Warped first: setting the association after a warp keeps macOS from
    // ignoring the mouse for a moment.
    if let Some(hold) = hold {
        warped.store(true, Ordering::SeqCst);
        let _ = CGDisplay::warp_mouse_cursor_position(hold);
    }
    unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
    hide_cursor_in_background();
    let _ = CGDisplay::main().hide_cursor();
    // Hidden once more for each time macOS showed it again meanwhile.
    let mut hidden = 1;
    let _ = ready.send(Ok(()));

    while !stop.load(Ordering::SeqCst) {
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(50),
            false,
        );
        // macOS ties the pointer to the mouse again on its own (switching
        // spaces or apps): untie it, and put the pointer back if it moved.
        unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        if unsafe { CGCursorIsVisible() } != 0 {
            let _ = CGDisplay::main().hide_cursor();
            hidden += 1;
        }
        if let Some(hold) = hold {
            let now = source()
                .ok()
                .and_then(|s| CGEvent::new(s).ok())
                .map(|e| e.location());
            if now.is_some_and(|p| (p.x - hold.x).abs() > 1.0 || (p.y - hold.y).abs() > 1.0) {
                warped.store(true, Ordering::SeqCst);
                let _ = CGDisplay::warp_mouse_cursor_position(hold);
            }
        }
    }
    drop(tap);
    unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
    for _ in 0..hidden {
        let _ = CGDisplay::main().show_cursor();
    }
}
