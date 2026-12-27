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
//! Platforms: X11 and Wayland (Linux), macOS, Windows. Elsewhere [`open`]
//! says it's not supported.

use serde::{Deserialize, Serialize};

pub mod awake;
pub mod edid;
pub mod idle;
pub mod keymap;
pub mod lock;

#[cfg(target_os = "linux")]
pub mod login;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", windows, test))]
mod repeat;
#[cfg(target_os = "linux")]
pub mod standin;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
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
    /// `trackpad`: from a trackpad (smooth scrolling), not a mouse wheel
    /// (X11 can't tell: always false there).
    Wheel {
        dx: i32,
        dy: i32,
        trackpad: bool,
    },
    /// A key, as a USB HID usage (keyboard page).
    Key {
        usage: u16,
        down: bool,
    },
}

/// The desktop: the rectangle around all displays, in the platform's
/// pointer coordinates (pixels on X11, points on macOS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x..=self.right()).contains(&x) && (self.y..=self.bottom()).contains(&y)
    }
}

/// The box around `displays`.
pub fn around(displays: &[Bounds]) -> Option<Bounds> {
    let x0 = displays.iter().map(|d| d.x).min()?;
    let y0 = displays.iter().map(|d| d.y).min()?;
    let x1 = displays.iter().map(|d| d.x + d.width).max()?;
    let y1 = displays.iter().map(|d| d.y + d.height).max()?;
    Some(Bounds {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// Where a pointer at `from` moving to `to` ends up, kept on the displays
/// as a desktop keeps it: `to` if it's on one, else as far as it gets on the
/// display it's on (stopped at that display's edge).
pub fn confine(displays: &[Bounds], from: (i32, i32), to: (i32, i32)) -> (i32, i32) {
    if displays.iter().any(|d| d.contains(to.0, to.1)) {
        return to;
    }
    let on = displays
        .iter()
        .find(|d| d.contains(from.0, from.1))
        .or_else(|| {
            // Off every display (it was moved meanwhile): the nearest.
            displays.iter().min_by_key(|d| {
                let (cx, cy) = d.clamp(from.0, from.1);
                (cx - from.0).abs() + (cy - from.1).abs()
            })
        });
    match on {
        Some(d) => d.clamp(to.0, to.1),
        None => to,
    }
}

/// A side of a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// Where the pointer can leave: the part of `display`'s `side` from `from`
/// to `to` (inclusive; y for left and right, x for top and bottom).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Exit {
    pub display: Bounds,
    pub side: Side,
    pub from: i32,
    pub to: i32,
}

/// A display, with what tells how large it looks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    pub bounds: Bounds,
    /// Its picture's width and height in millimetres, as the display says.
    pub mm: Option<(u32, u32)>,
    /// How much the system enlarges what's on it, where pointer coordinates
    /// don't account for it (Windows: 1.5 at 150%; elsewhere 1).
    pub scale: f64,
}

impl Measured {
    pub fn unknown(bounds: Bounds) -> Measured {
        Measured {
            bounds,
            mm: None,
            scale: 1.0,
        }
    }
}

/// What this computer lets RemoteSync do with input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    /// Moving the pointer and typing here (macOS: Accessibility; Wayland:
    /// the remote desktop portal).
    pub inject: bool,
    /// Taking this computer's keyboard and mouse to send them elsewhere
    /// (macOS: Input Monitoring).
    pub capture: bool,
}

/// The pointer and synthetic input on this computer.
pub trait Desktop: Send + Sync {
    /// The box around all displays.
    fn bounds(&self) -> anyhow::Result<Bounds>;
    /// Each display (monitor), in pointer coordinates.
    fn displays(&self) -> anyhow::Result<Vec<Bounds>>;
    /// The same displays in the same order, with their physical sizes where
    /// the system knows them.
    fn measured(&self) -> anyhow::Result<Vec<Measured>> {
        Ok(self
            .displays()?
            .into_iter()
            .map(Measured::unknown)
            .collect())
    }
    fn pointer(&self) -> anyhow::Result<(i32, i32)>;
    /// Moves the pointer without a motion event.
    fn warp(&self, x: i32, y: i32) -> anyhow::Result<()>;
    /// Injects `event` as if it came from this computer's own devices.
    /// Motion is applied to the current pointer, kept on the displays
    /// ([`confine`]); returns where the pointer is after it.
    fn inject(&self, event: &Event) -> anyhow::Result<(i32, i32)>;
    /// Lets go of every key and button this injected (leaving, or when the
    /// other side went away).
    fn release_all(&self);
    /// Starts taking this computer's keyboard and mouse: until the returned
    /// capture is dropped, local input goes to `sink` instead of the
    /// desktop, and the pointer is hidden and held still.
    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> anyhow::Result<Box<dyn Capture>>;
    fn access(&self) -> Access;
    /// Asks the system for what [`Desktop::access`] lacks (macOS and
    /// Wayland open their prompts; elsewhere nothing is needed).
    fn request_access(&self);
    /// Where the pointer can leave this computer now. Where the system
    /// doesn't let a program follow the pointer (Wayland), these become
    /// barriers: [`Desktop::pointer`] then only knows where the pointer is
    /// while it's pressing against one, and [`Desktop::capture`] works only
    /// then. Elsewhere unused.
    fn set_exits(&self, _exits: &[Exit]) {}
    /// Still connected to the desktop it was opened on: false once that
    /// session ended (Wayland: its compositor went away), when only a new
    /// process can reach the next one.
    fn alive(&self) -> bool {
        true
    }
    /// The screen is locked, and input from elsewhere does nothing there
    /// (Wayland; see [`lock`]).
    fn locked(&self) -> bool {
        false
    }
}

/// Taking local input; dropping it gives the keyboard and mouse back.
pub trait Capture: Send {
    /// Gives input back with the pointer at (x, y), where the system only
    /// lets that happen as input comes back (Wayland); false if it's up to
    /// the caller ([`Desktop::warp`], after dropping this).
    fn release_to(&mut self, _x: i32, _y: i32) -> bool {
        false
    }
    /// The system ended the capture by itself (Wayland: the compositor took
    /// input back).
    fn ended(&self) -> bool {
        false
    }
}

/// This computer's desktop.
pub fn open() -> anyhow::Result<Box<dyn Desktop>> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
        {
            return Ok(Box::new(wayland::WaylandDesktop::open()?));
        }
        Ok(Box::new(x11::X11Desktop::open(None)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacDesktop::open()?))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows::WindowsDesktop::open()?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        anyhow::bail!("keyboard and mouse sharing is not available on this system yet")
    }
}

/// From now on, input goes to whichever desktop has it, the secure desktop
/// (UAC prompts, the lock screen) too: for the console agent, which runs as
/// SYSTEM in the console session (see RemoteSync's `winservice.rs`).
#[cfg(windows)]
pub fn follow_input_desktop() {
    windows::follow_input_desktop();
}

/// Moves the calling thread onto the desktop that has the input now (the
/// console agent's screen capture, which follows the lock screen and UAC
/// prompts; see [`follow_input_desktop`]).
#[cfg(windows)]
pub fn attach_to_input_desktop() {
    windows::attach_to_input_desktop();
}

/// The name of the desktop that has the input now, in a process that
/// follows it ([`follow_input_desktop`]): a change means that Windows shows
/// another desktop.
#[cfg(windows)]
pub fn input_desktop_name() -> Option<String> {
    windows::input_desktop_name()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn b(x: i32, y: i32, width: i32, height: i32) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn confined_to_the_displays() {
        // A 1920×1080 screen and a taller 1440×2560 one to its right, tops
        // aligned: below the first is no display.
        let d = [b(0, 0, 1920, 1080), b(1920, 0, 1440, 2560)];
        // Into the neighbour: free.
        assert_eq!(confine(&d, (1900, 500), (1950, 500)), (1950, 500));
        // Down off the first display's bottom: stopped at its edge.
        assert_eq!(confine(&d, (500, 1000), (500, 1300)), (500, 1079));
        // Down the second: free, then stopped at its own bottom.
        assert_eq!(confine(&d, (2000, 2000), (2000, 2600)), (2000, 2559));
        // Out past the right of everything.
        assert_eq!(confine(&d, (3300, 100), (3500, 100)), (3359, 100));
        assert_eq!(around(&d), Some(b(0, 0, 3360, 2560)));
    }
}
