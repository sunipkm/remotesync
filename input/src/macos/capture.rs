//! Taking the keyboard and mouse: an event tap at the HID level, on its own
//! run loop, while input goes to another computer.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode};
use core_foundation::string::CFString;
use core_foundation_sys::mach_port::CFMachPortRef;
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};
use core_graphics::geometry::CGPoint;
use foreign_types::ForeignType;

use super::settings::system_natural_scrolling;
use super::{
    _CGSDefaultConnection, CAPS_LOCK, CGAssociateMouseAndMouseCursorPosition, CGCursorIsVisible,
    CGEventTapEnable, CGSSetConnectionProperty, NOTCH, modifier, source,
};
use crate::keys::KeySink;
use crate::{Button, Event, keymap};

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

/// Pixels of trackpad scrolling taken as one notch.
const PIXELS_PER_NOTCH: i64 = 10;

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

/// The events macOS hands over, and where they go.
struct Taken {
    /// macOS inverts scrolling (see [`system_natural_scrolling`]).
    natural: bool,
    sink: Mutex<Box<dyn FnMut(Event) + Send>>,
    /// The tap's port, and whether this moved the pointer (see
    /// [`capture_loop`]).
    port: Arc<AtomicUsize>,
    warped: Arc<AtomicBool>,
}

impl Taken {
    fn emit(&self, e: Event) {
        (self.sink.lock().unwrap_or_else(|p| p.into_inner()))(e)
    }

    /// Sends an event on, and says whether this Mac acts on it too.
    fn take(&self, kind: CGEventType, event: &CGEvent) -> CallbackResult {
        let field = |f| event.get_integer_value_field(f);
        match kind {
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                let p = self.port.load(Ordering::SeqCst);
                if p != 0 {
                    unsafe { CGEventTapEnable(p as CFMachPortRef, true) };
                }
                return CallbackResult::Keep;
            }
            CGEventType::MouseMoved
            | CGEventType::LeftMouseDragged
            | CGEventType::RightMouseDragged
            | CGEventType::OtherMouseDragged => {
                if self.warped.swap(false, Ordering::SeqCst) {
                    return CallbackResult::Drop;
                }
                let (dx, dy) = (
                    field(EventField::MOUSE_EVENT_DELTA_X),
                    field(EventField::MOUSE_EVENT_DELTA_Y),
                );
                if (dx, dy) != (0, 0) {
                    self.emit(Event::Motion {
                        dx: dx as i32,
                        dy: dy as i32,
                    });
                }
            }
            CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => self.emit(Event::Button {
                button: Button::Left,
                down: matches!(kind, CGEventType::LeftMouseDown),
            }),
            CGEventType::RightMouseDown | CGEventType::RightMouseUp => self.emit(Event::Button {
                button: Button::Right,
                down: matches!(kind, CGEventType::RightMouseDown),
            }),
            CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
                let button = match field(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
                    3 => Button::Back,
                    4 => Button::Forward,
                    _ => Button::Middle,
                };
                self.emit(Event::Button {
                    button,
                    down: matches!(kind, CGEventType::OtherMouseDown),
                });
            }
            CGEventType::ScrollWheel => self.scroll(event),
            CGEventType::KeyDown | CGEventType::KeyUp => {
                let down = matches!(kind, CGEventType::KeyDown);
                if down && field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0 {
                    return CallbackResult::Drop; // the other side repeats
                }
                let code = field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                if let Some(usage) = keymap::from_mac(code) {
                    self.emit(Event::Key { usage, down });
                }
            }
            CGEventType::FlagsChanged => {
                let code = field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                let Some(usage) = keymap::from_mac(code) else {
                    return CallbackResult::Drop;
                };
                if code == CAPS_LOCK {
                    // One event per press: a press and a release there.
                    self.emit(Event::Key { usage, down: true });
                    self.emit(Event::Key { usage, down: false });
                } else if let Some((_, side)) = modifier(code) {
                    let down = event.get_flags().bits() & side != 0;
                    self.emit(Event::Key { usage, down });
                }
            }
            _ => return CallbackResult::Keep,
        }
        CallbackResult::Drop
    }

    fn scroll(&self, event: &CGEvent) {
        let field = |f| event.get_integer_value_field(f);
        let continuous = field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0;
        let notch = NOTCH as i64;
        let (y, x) = if continuous {
            (
                field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) * notch / PIXELS_PER_NOTCH,
                field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2) * notch / PIXELS_PER_NOTCH,
            )
        } else {
            (
                field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) * notch,
                field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2) * notch,
            )
        };
        // Back to the device's direction; axis 2 is positive to
        // the left.
        let sign = if self.natural { -1 } else { 1 };
        let (dx, dy) = ((-x * sign) as i32, (y * sign) as i32);
        if (dx, dy) != (0, 0) {
            self.emit(Event::Wheel {
                dx,
                dy,
                trackpad: continuous,
            });
        }
    }
}

/// The event types the tap asks for, as bits.
fn event_mask() -> u64 {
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
    kinds.iter().fold(0u64, |m, &k| m | (1u64 << k as u64))
        | GESTURES.iter().fold(0u64, |m, &t| m | (1u64 << t))
}

/// Where the pointer waits meanwhile: the middle of its display, away
/// from every edge (resting on one, macOS reveals a full-screen app's
/// menu bar or the Dock, and shows the cursor).
fn hold_point() -> Option<CGPoint> {
    source()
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
        })
}

/// An event tap on this thread's run loop, enabled; its port goes to
/// `port`. At the HID level, before the window server: dropped there, the
/// pointer doesn't move and nothing here sees a click or a shortcut (a
/// session tap only keeps events from apps).
fn open_tap(mask: u64, dispatch: RawCallback, port: &AtomicUsize) -> Result<RawTap> {
    let tap = RawTap::new(mask, dispatch).ok_or_else(|| {
        anyhow!(
            "sharing this Mac's keyboard and mouse requires Input Monitoring (macOS applies it once RemoteSync restarts)"
        )
    })?;
    port.store(tap.port.as_concrete_TypeRef() as usize, Ordering::SeqCst);
    let Ok(loop_source) = tap.port.create_runloop_source(0) else {
        bail!("could not start watching the keyboard and mouse");
    };
    CFRunLoop::get_current().add_source(&loop_source, unsafe { kCFRunLoopCommonModes });
    unsafe { CGEventTapEnable(tap.port.as_concrete_TypeRef(), true) };
    Ok(tap)
}

/// The keyboard alone, on its own run loop, until `stop` or until `sink`
/// has enough. The pointer stays this Mac's.
pub(super) fn keys_loop(
    mut sink: KeySink,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) {
    let port = Arc::new(AtomicUsize::new(0));
    let over = Arc::new(AtomicBool::new(false));
    let done = over.clone();
    let taken = Taken {
        natural: false,
        sink: Mutex::new(Box::new(move |e| {
            if !sink(e) {
                done.store(true, Ordering::SeqCst);
            }
        })),
        port: port.clone(),
        warped: Arc::default(),
    };
    let me = std::process::id() as i64;
    let given_back = over.clone();
    let dispatch: RawCallback = Box::new(move |t: u32, event: &CGEvent| match known(t) {
        Some(kind)
            if !given_back.load(Ordering::SeqCst)
                && event.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID)
                    != me =>
        {
            taken.take(kind, event)
        }
        _ => CallbackResult::Keep,
    });
    let mask = [
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ]
    .iter()
    .fold(0u64, |m, &k| m | (1u64 << k as u64));
    let tap = match open_tap(mask, dispatch, &port) {
        Ok(t) => t,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    while !stop.load(Ordering::SeqCst) && !over.load(Ordering::SeqCst) {
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(50),
            false,
        );
    }
    drop(tap);
}

/// The event tap, on its own run loop, until `stop`.
pub(super) fn capture_loop(
    sink: Box<dyn FnMut(Event) + Send>,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) {
    // The tap's port, to turn it back on if macOS disables it for being
    // slow (set once the tap exists).
    let port = Arc::new(AtomicUsize::new(0));
    // Set when this moves the pointer: macOS adds that jump to the next
    // movement's delta, which isn't the user's.
    let warped = Arc::new(AtomicBool::new(false));
    let taken = Taken {
        natural: system_natural_scrolling(),
        sink: Mutex::new(sink),
        port: port.clone(),
        warped: warped.clone(),
    };
    let mask = event_mask();
    let me = std::process::id() as i64;
    let dispatch: RawCallback = Box::new(move |t: u32, event: &CGEvent| match known(t) {
        // This app's own (input from another computer, injected here):
        // through, never taken.
        Some(_)
            if event.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID) == me =>
        {
            CallbackResult::Keep
        }
        Some(kind) => taken.take(kind, event),
        // A gesture: this Mac mustn't act on it (switch spaces, go back).
        None if GESTURES.contains(&t) => CallbackResult::Drop,
        None => CallbackResult::Keep,
    });
    let hold = hold_point();
    let tap = match open_tap(mask, dispatch, &port) {
        Ok(t) => t,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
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
