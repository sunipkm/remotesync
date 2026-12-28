//! The clipboard's text, and when it changed.

use std::sync::{Mutex, OnceLock};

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

/// A number that changes with the clipboard's content, whoever changes it:
/// the text is then read only when there is something new (a read can ask
/// the program that has it, or the user, first). None where the system does
/// not say (Wayland's data control): the text has to be compared.
pub fn clipboard_count() -> Option<u64> {
    imp::count()
}

/// The user's desktop is shown, not a lock or login screen (nor a UAC
/// prompt), as far as the system says.
pub fn desktop_is_shown() -> bool {
    imp::desktop_is_shown()
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::{Mutex, OnceLock};

    use anyhow::{Context, Result};
    use wayland_client::protocol::wl_registry;
    use wayland_client::{Connection, Dispatch, QueueHandle};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    pub fn desktop_is_shown() -> bool {
        !crate::lock::is_locked_for_sure()
    }

    /// The X server's word on each new owner of the clipboard.
    struct Watch {
        x: RustConnection,
        count: u64,
    }

    impl Watch {
        fn open() -> Result<Watch> {
            let (x, screen) = x11rb::connect(None)?;
            let root = x.setup().roots.get(screen).context("no X screen")?.root;
            x.xfixes_query_version(5, 0)?.reply()?;
            let clipboard = x.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
            x.xfixes_select_selection_input(
                root,
                clipboard,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )?
            .check()?;
            Ok(Watch { x, count: 0 })
        }

        fn count(&mut self) -> Result<u64> {
            while let Some(event) = self.x.poll_for_event()? {
                if matches!(event, Event::XfixesSelectionNotify(_)) {
                    self.count += 1;
                }
            }
            Ok(self.count)
        }
    }

    pub fn count() -> Option<u64> {
        static WATCH: OnceLock<Option<Mutex<Watch>>> = OnceLock::new();
        let watch = WATCH.get_or_init(|| {
            // The text then comes from Wayland, of which X may know nothing.
            if std::env::var_os("WAYLAND_DISPLAY").is_some() && data_control() {
                return None;
            }
            Watch::open()
                .map(Mutex::new)
                .map_err(|e| log::info!("clipboard: its changes are not followed: {e:#}"))
                .ok()
        });
        let mut watch = watch.as_ref()?.lock().unwrap_or_else(|p| p.into_inner());
        watch.count().ok()
    }

    /// The compositor gives programs without a window the clipboard, as
    /// `arboard` prefers to use it.
    fn data_control() -> bool {
        #[derive(Default)]
        struct Globals(bool);
        impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
            fn event(
                state: &mut Self,
                _: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global { interface, .. } = event {
                    state.0 |= matches!(
                        interface.as_str(),
                        "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1"
                    );
                }
            }
        }
        let look = || -> Result<bool> {
            let conn = Connection::connect_to_env()?;
            let mut queue = conn.new_event_queue();
            let _registry = conn.display().get_registry(&queue.handle(), ());
            let mut globals = Globals::default();
            queue.roundtrip(&mut globals)?;
            Ok(globals.0)
        };
        look().unwrap_or(false)
    }
}

#[cfg(windows)]
mod imp {
    pub fn count() -> Option<u64> {
        // SAFETY: takes nothing; 0 without access to the clipboard.
        let n = unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        (n != 0).then_some(u64::from(n))
    }

    pub fn desktop_is_shown() -> bool {
        // (Only a process that follows the input's desktop knows it.)
        crate::input_desktop_name().is_none_or(|n| n == "Default")
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub fn count() -> Option<u64> {
        // Autoreleased objects are let go of here: this runs on threads
        // without a pool.
        objc2::rc::autoreleasepool(|_| {
            let n = objc2_app_kit::NSPasteboard::generalPasteboard().changeCount();
            u64::try_from(n).ok()
        })
    }

    pub fn desktop_is_shown() -> bool {
        !crate::macos::screen_is_locked()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn count() -> Option<u64> {
        None
    }

    pub fn desktop_is_shown() -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prints what this session's clipboard does; `REMOTESYNC_TEST_SET`:
    /// puts a line on it for a second, then what it held before.
    #[test]
    #[ignore = "needs a desktop session"]
    fn the_clipboard_changes_and_says_so() {
        let before = clipboard_text();
        println!(
            "count {:?}, text of {:?} bytes, desktop shown: {}",
            clipboard_count(),
            before.as_ref().map(String::len),
            desktop_is_shown()
        );
        if std::env::var_os("REMOTESYNC_TEST_SET").is_none() {
            return;
        }
        let pause = || std::thread::sleep(std::time::Duration::from_millis(500));
        let count = clipboard_count();
        set_clipboard_text("RemoteSync's test");
        pause();
        assert_eq!(clipboard_text().as_deref(), Some("RemoteSync's test"));
        if count.is_some() {
            assert_ne!(clipboard_count(), count);
        }
        let count = clipboard_count();
        pause();
        assert_eq!(clipboard_count(), count, "reading changes nothing");
        set_clipboard_text(&before.unwrap_or_default());
        pause();
    }
}
