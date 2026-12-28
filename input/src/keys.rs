//! Taking the keyboard alone, for a window that passes every key on (the
//! remote desktop viewer's immersive mode): also those the system itself
//! acts on otherwise, such as ⌘Tab and the Windows key. Holding both Shift
//! keys gives it back; that is noticed here, where the keys come in, so
//! that it works whatever the window's program is doing.

use crate::{Capture, Event};

/// From a keyboard that was taken ([`take_keys`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// A key, as [`Event::Key`] has it (without repeats).
    Key { usage: u16, down: bool },
    /// Both Shift keys were held: the keyboard is the system's again.
    Leave,
}

/// Tells when both Shift keys are down.
#[derive(Debug, Default)]
pub struct BothShifts {
    left: bool,
    right: bool,
}

impl BothShifts {
    /// Whether this key brings both down.
    pub fn key(&mut self, usage: u16, down: bool) -> bool {
        match usage {
            0xE1 => self.left = down,
            0xE5 => self.right = down,
            _ => return false,
        }
        self.left && self.right
    }
}

/// What a system's part hands its keys to: false once the keyboard is to be
/// given back.
pub(crate) type KeySink = Box<dyn FnMut(Event) -> bool + Send>;

/// Takes the keyboard until the returned capture is dropped, or both Shift
/// keys are held ([`Taken::Leave`]). `window`: on X11, the window that has
/// the keyboard (it keeps the focus). Not on Wayland, where only the window
/// itself can ask for the keys.
pub fn take_keys(
    window: Option<u32>,
    on: impl FnMut(Taken) + Send + 'static,
) -> anyhow::Result<Box<dyn Capture>> {
    let sink = until_both_shifts(on);
    #[cfg(target_os = "linux")]
    return crate::x11::take_keys(window, sink);
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        crate::macos::take_keys(sink)
    }
    #[cfg(windows)]
    {
        let _ = window;
        crate::windows::take_keys(sink)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (window, sink);
        anyhow::bail!("not supported on this system")
    }
}

fn until_both_shifts(mut on: impl FnMut(Taken) + Send + 'static) -> KeySink {
    let (mut shifts, mut over) = (BothShifts::default(), false);
    Box::new(move |event| {
        if let Event::Key { usage, down } = event
            && !over
        {
            over = shifts.key(usage, down);
            on(if over {
                Taken::Leave
            } else {
                Taken::Key { usage, down }
            });
        }
        !over
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn both_shifts_leave_and_a_double_shift_does_not() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let to = heard.clone();
        let mut sink = until_both_shifts(move |t| to.lock().unwrap().push(t));
        let mut key = |usage, down| sink(Event::Key { usage, down });
        // Shift twice, then the other one after it, then ⌘Tab.
        for usage in [0xE1, 0xE1, 0xE5, 0xE3, 0x2B] {
            assert!(key(usage, true));
            assert!(key(usage, false));
        }
        assert!(key(0xE5, true));
        assert!(!key(0xE1, true), "both");
        assert!(!key(0x04, true), "over");
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 12);
        assert_eq!(heard.last(), Some(&Taken::Leave));
        assert_eq!(heard.iter().filter(|t| **t == Taken::Leave).count(), 1);
    }
}
