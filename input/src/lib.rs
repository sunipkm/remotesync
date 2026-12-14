//! RemoteSync's keyboard and mouse layer, for sharing one computer's
//! keyboard and mouse with others: the desktop's bounds and the pointer,
//! capturing local input (and keeping it from the local desktop) while it's
//! sent elsewhere, injecting input that came from elsewhere, and the
//! clipboard's text.
//!
//! Keys travel as physical keys (USB HID usages, [`keymap`]), not
//! characters: each computer applies its own keyboard layout. Scrolling is
//! in the device's own direction (see [`Event::Wheel`]).
//!
//! Platforms: X11 (Linux) and macOS. Elsewhere [`open`] says it's not
//! supported.

use serde::{Deserialize, Serialize};

pub mod keymap;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod x11;

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// One piece of input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// The pointer moved by this much (pixels, after the sender's
    /// acceleration).
    Motion {
        dx: i32,
        dy: i32,
    },
    Button {
        button: Button,
        down: bool,
    },
    /// Scrolling, in 120ths of a wheel notch, in the device's own direction:
    /// positive `dy` is the wheel turned away from the user (content scrolls
    /// up, as without "natural scrolling"); positive `dx`, to the right.
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// A key, as a USB HID usage (keyboard page).
    Key {
        usage: u16,
        down: bool,
    },
}

/// The desktop: the rectangle around all displays, in the platform's
/// pointer coordinates (pixels on X11, points on macOS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    pub fn right(&self) -> i32 {
        self.x + self.width - 1
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height - 1
    }
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.x, self.right()),
            y.clamp(self.y, self.bottom()),
        )
    }
}

/// What this computer lets RemoteSync do with input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    /// Moving the pointer and typing here (macOS: Accessibility).
    pub inject: bool,
    /// Taking this computer's keyboard and mouse to send them elsewhere
    /// (macOS: Input Monitoring).
    pub capture: bool,
}

/// The pointer and synthetic input on this computer.
pub trait Desktop: Send + Sync {
    fn bounds(&self) -> anyhow::Result<Bounds>;
    fn pointer(&self) -> anyhow::Result<(i32, i32)>;
    /// Moves the pointer without a motion event.
    fn warp(&self, x: i32, y: i32) -> anyhow::Result<()>;
    /// Injects `event` as if it came from this computer's own devices.
    /// Motion is applied to the current pointer, kept within the desktop;
    /// returns where the pointer is after it.
    fn inject(&self, event: &Event) -> anyhow::Result<(i32, i32)>;
    /// Lets go of every key and button this injected (leaving, or when the
    /// other side went away).
    fn release_all(&self);
    /// Starts taking this computer's keyboard and mouse: until the returned
    /// capture is dropped, local input goes to `sink` instead of the
    /// desktop, and the pointer is hidden and held still.
    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> anyhow::Result<Box<dyn Capture>>;
    fn access(&self) -> Access;
    /// Asks the system for what [`Desktop::access`] lacks (macOS opens its
    /// prompts; elsewhere nothing is needed).
    fn request_access(&self);
}

/// Taking local input; dropping it gives the keyboard and mouse back.
pub trait Capture: Send {}

/// This computer's desktop.
pub fn open() -> anyhow::Result<Box<dyn Desktop>> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
        {
            anyhow::bail!(
                "keyboard and mouse sharing needs an X11 session for now (this is Wayland)"
            );
        }
        Ok(Box::new(x11::X11Desktop::open(None)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacDesktop::open()?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!("keyboard and mouse sharing isn't available on this system yet")
    }
}

/// The desktop of a given X display (e.g. `:99`), not `$DISPLAY`'s: for
/// tests on virtual displays.
#[cfg(target_os = "linux")]
pub fn open_x11(display: &str) -> anyhow::Result<Box<dyn Desktop>> {
    Ok(Box::new(x11::X11Desktop::open(Some(display))?))
}

/// The clipboard's text, if it holds text.
pub fn clipboard_text() -> Option<String> {
    with_clipboard(|c| c.get_text().ok()).flatten()
}

/// Puts `text` on the clipboard.
pub fn set_clipboard_text(text: &str) {
    with_clipboard(|c| {
        if let Err(e) = c.set_text(text) {
            log::warn!("clipboard: {e}");
        }
    });
}

/// One clipboard for the process: on X11 the clipboard's owner has to stay
/// alive to hand its text to others.
fn with_clipboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> T) -> Option<T> {
    use std::sync::{Mutex, OnceLock};
    static CLIPBOARD: OnceLock<Option<Mutex<arboard::Clipboard>>> = OnceLock::new();
    let c = CLIPBOARD.get_or_init(|| match arboard::Clipboard::new() {
        Ok(c) => Some(Mutex::new(c)),
        Err(e) => {
            log::warn!("clipboard unavailable: {e}");
            None
        }
    });
    let mut c = c.as_ref()?.lock().unwrap_or_else(|p| p.into_inner());
    Some(f(&mut c))
}
