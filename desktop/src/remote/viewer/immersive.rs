//! Immersive mode: every key goes to the host, also the shortcuts this
//! device's system acts on otherwise (⌘Tab, the Windows key), until both
//! Shift keys are held. Off when the viewer starts.
//!
//! On macOS, Windows and X11 the keyboard is taken, and its keys come as
//! [`Incoming::Key`]. On Wayland the window keeps it, and asks the
//! desktop to leave its shortcuts alone ([`super::shortcuts_wayland`]).

use std::time::{Duration, Instant};

use anyhow::Result;
use remotesync_input::{BothShifts, Taken};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use super::session::Incoming;

/// Without the focus this long, the viewer leaves immersive mode: the focus
/// goes from one of its windows to another, or to its menu, by way of none.
const UNFOCUSED: Duration = Duration::from_millis(300);

/// For a test without anyone at the menu: starts the mode.
#[cfg(test)]
pub(super) static START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The mode while it is on.
#[derive(Default)]
pub(super) struct Immersive {
    /// Holds the keyboard; None while the session menu needs it.
    hold: Option<Hold>,
    unfocused: Option<Instant>,
    shifts: BothShifts,
}

/// The keyboard, held while this exists.
enum Hold {
    Taken {
        _keys: Box<dyn remotesync_input::Capture>,
    },
    #[cfg(target_os = "linux")]
    Wayland {
        _inhibitor: super::shortcuts_wayland::Inhibitor,
    },
}

impl Immersive {
    /// Takes the keyboard for `window`, the `n`th view's.
    pub(super) fn hold(
        &mut self,
        window: &Window,
        n: usize,
        proxy: &EventLoopProxy<(usize, Incoming)>,
    ) -> Result<()> {
        if self.hold.is_some() {
            return Ok(());
        }
        self.shifts = BothShifts::default();
        self.unfocused = None;
        #[cfg(target_os = "linux")]
        if let Some(asked) = super::shortcuts_wayland::inhibit(window) {
            self.hold = Some(Hold::Wayland { _inhibitor: asked? });
            return Ok(());
        }
        let proxy = proxy.clone();
        let keys = remotesync_input::take_keys(x11_window(window), move |t| {
            let event = match t {
                Taken::Key { usage, down } => Incoming::Key { usage, down },
                Taken::Leave => Incoming::LeaveImmersive,
            };
            let _ = proxy.send_event((n, event));
        })?;
        self.hold = Some(Hold::Taken { _keys: keys });
        Ok(())
    }

    /// Gives the keyboard back for now (the session menu needs it).
    pub(super) fn pause(&mut self) {
        self.hold = None;
    }

    /// A key that came to the window: whether it leaves the mode.
    pub(super) fn key(&mut self, usage: u16, down: bool) -> bool {
        self.shifts.key(usage, down)
    }

    /// Whether the mode ends because its windows are out of focus; else when
    /// to look again.
    pub(super) fn unfocused(&mut self, focused: bool, now: Instant) -> (bool, Option<Instant>) {
        if focused {
            self.unfocused = None;
            return (false, None);
        }
        let until = *self.unfocused.get_or_insert(now) + UNFOCUSED;
        (now >= until, Some(until))
    }
}

/// The window's X11 name, where it has one.
fn x11_window(window: &Window) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
            RawWindowHandle::Xcb(h) => Some(h.window.get()),
            _ => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_loss_of_focus_is_no_end() {
        let mut m = Immersive::default();
        let now = Instant::now();
        let later = |ms| now + Duration::from_millis(ms);
        assert_eq!(m.unfocused(true, now), (false, None));
        assert_eq!(m.unfocused(false, now), (false, Some(later(300))));
        assert_eq!(m.unfocused(true, later(100)), (false, None));
        assert!(!m.unfocused(false, later(200)).0);
        assert!(!m.unfocused(false, later(499)).0);
        assert!(m.unfocused(false, later(500)).0);
    }
}
