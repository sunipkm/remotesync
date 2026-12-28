//! The viewer's session menu (as in Parsec's): Ctrl+Alt+Del, the bitrate,
//! the frame rate, sound, the clipboard, statistics, fullscreen, the monitors, letting go of keys, and
//! disconnecting. A native menu (muda), shown where the session button or
//! the shortcut asks for it.

use anyhow::Result;
use muda::{CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use winit::window::Window;

/// The bitrates offered, in kbit/s.
pub const BITRATES: [u32; 7] = [5_000, 10_000, 15_000, 20_000, 30_000, 40_000, 50_000];

/// The frame rates offered.
pub const FRAME_RATES: [u32; 3] = [30, 60, 120];

/// What the menu shows.
pub struct State {
    /// The host takes the menu's requests (see `wire::ToViewer::Granted`).
    pub live: bool,
    /// The session controls the host's input.
    pub input: bool,
    /// The host has Ctrl+Alt+Del (Windows, Linux).
    pub cad: bool,
    pub kbps: u32,
    pub fps: u32,
    /// The host takes another frame rate, up to this (0: none).
    pub fps_most: u32,
    /// None: no sound in this session.
    pub sound: Option<bool>,
    /// The clipboard is shared (None: this session cannot).
    pub clipboard: Option<bool>,
    /// Immersive mode is on.
    pub immersive: bool,
    pub stats: bool,
    pub fullscreen: bool,
    /// The host's monitors, as their windows are named; which is this one.
    pub monitors: Vec<String>,
    pub current: usize,
    /// The session button is shown.
    pub button: bool,
    /// This device's own pointer shows over the picture.
    pub pointer: bool,
    /// A call's share whose screen may be controlled: whether this viewer
    /// controls it (None: not such a share).
    pub control: Option<bool>,
}

/// What was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    CtrlAltDel,
    Bitrate(u32),
    FrameRate(u32),
    Sound(bool),
    Clipboard(bool),
    Immersive(bool),
    Stats(bool),
    Fullscreen(bool),
    Monitor(usize),
    ReleaseKeys,
    Button(bool),
    Pointer(bool),
    Disconnect,
    RequestControl,
    ReleaseControl,
}

impl Choice {
    fn id(&self) -> String {
        match self {
            Choice::CtrlAltDel => "cad".into(),
            Choice::Bitrate(k) => format!("kbps:{k}"),
            Choice::FrameRate(f) => format!("fps:{f}"),
            Choice::Sound(on) => format!("sound:{on}"),
            Choice::Clipboard(on) => format!("clipboard:{on}"),
            Choice::Immersive(on) => format!("immersive:{on}"),
            Choice::Stats(on) => format!("stats:{on}"),
            Choice::Fullscreen(on) => format!("fullscreen:{on}"),
            Choice::Monitor(n) => format!("monitor:{n}"),
            Choice::ReleaseKeys => "release".into(),
            Choice::Button(on) => format!("button:{on}"),
            Choice::Pointer(on) => format!("pointer:{on}"),
            Choice::Disconnect => "disconnect".into(),
            Choice::RequestControl => "request-control".into(),
            Choice::ReleaseControl => "release-control".into(),
        }
    }

    fn from_id(id: &str) -> Option<Choice> {
        let (what, arg) = id.split_once(':').unwrap_or((id, ""));
        let on = arg == "true";
        Some(match what {
            "cad" => Choice::CtrlAltDel,
            "kbps" => Choice::Bitrate(arg.parse().ok()?),
            "fps" => Choice::FrameRate(arg.parse().ok()?),
            "sound" => Choice::Sound(on),
            "clipboard" => Choice::Clipboard(on),
            "immersive" => Choice::Immersive(on),
            "stats" => Choice::Stats(on),
            "fullscreen" => Choice::Fullscreen(on),
            "monitor" => Choice::Monitor(arg.parse().ok()?),
            "release" => Choice::ReleaseKeys,
            "button" => Choice::Button(on),
            "pointer" => Choice::Pointer(on),
            "disconnect" => Choice::Disconnect,
            "request-control" => Choice::RequestControl,
            "release-control" => Choice::ReleaseControl,
            _ => return None,
        })
    }
}

/// The menu for `s`.
fn build(s: &State) -> Result<Menu> {
    let menu = Menu::new();
    let item =
        |c: Choice, text: &str, enabled: bool| MenuItem::with_id(c.id(), text, enabled, None);
    let check = |c: Choice, text: &str, enabled: bool, checked: bool| {
        CheckMenuItem::with_id(c.id(), text, enabled, checked, None)
    };
    match s.control {
        Some(false) => {
            menu.append(&item(Choice::RequestControl, "Request Control", true))?;
            menu.append(&PredefinedMenuItem::separator())?;
        }
        Some(true) => {
            menu.append(&item(Choice::ReleaseControl, "Release Control", true))?;
            menu.append(&PredefinedMenuItem::separator())?;
        }
        None => {}
    }
    if s.cad {
        menu.append(&item(
            Choice::CtrlAltDel,
            "Send Ctrl+Alt+Del",
            s.live && s.input,
        ))?;
    }
    let bitrate = Submenu::new(format!("Bitrate: {} Mbit/s", s.kbps / 1000), s.live);
    for k in BITRATES {
        bitrate.append(&check(
            Choice::Bitrate(k),
            &format!("{} Mbit/s", k / 1000),
            true,
            k == s.kbps,
        ))?;
    }
    menu.append(&bitrate)?;
    let rate = Submenu::new(format!("Frame Rate: {} fps", s.fps), s.fps_most > 0);
    for f in FRAME_RATES {
        rate.append(&check(
            Choice::FrameRate(f),
            &format!("{f} fps"),
            f <= s.fps_most,
            f == s.fps,
        ))?;
    }
    menu.append(&rate)?;
    if let Some(on) = s.sound {
        menu.append(&check(Choice::Sound(!on), "Sound", s.live, on))?;
    }
    // (A call's share has none.)
    if s.control.is_none() {
        let on = s.clipboard == Some(true);
        menu.append(&check(
            Choice::Clipboard(!on),
            "Share Clipboard",
            s.clipboard.is_some(),
            on,
        ))?;
    }
    menu.append(&check(Choice::Stats(!s.stats), "Statistics", true, s.stats))?;
    menu.append(&check(
        Choice::Immersive(!s.immersive),
        "Immersive Mode (Hold Both Shift Keys to Leave)",
        s.input,
        s.immersive,
    ))?;
    menu.append(&check(
        Choice::Fullscreen(!s.fullscreen),
        "Fullscreen",
        true,
        s.fullscreen,
    ))?;
    if s.monitors.len() > 1 {
        let monitors = Submenu::new("Monitors", true);
        for (n, name) in s.monitors.iter().enumerate() {
            monitors.append(&check(Choice::Monitor(n), name, true, n == s.current))?;
        }
        menu.append(&monitors)?;
    }
    menu.append(&item(Choice::ReleaseKeys, "Release All Keys", s.input))?;
    menu.append(&check(
        Choice::Pointer(!s.pointer),
        "Show Local Pointer",
        s.input,
        s.pointer,
    ))?;
    menu.append(&item(
        Choice::Button(!s.button),
        if s.button {
            "Hide Button"
        } else {
            "Show Button"
        },
        true,
    ))?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&item(Choice::Disconnect, "Disconnect", true))?;
    Ok(menu)
}

/// Shows the menu for `s` in `window`, at `at` (logical pixels from its
/// top left), until it closes: what was chosen, if anything.
pub fn show(window: &Window, at: (f64, f64), s: &State) -> Result<Option<Choice>> {
    #[cfg(target_os = "linux")]
    gtk::init().map_err(|e| anyhow::anyhow!("GTK: {e}"))?;
    let menu = build(s)?;
    // Events of a menu closed before.
    while MenuEvent::receiver().try_recv().is_ok() {}
    let position = muda::dpi::Position::Logical(muda::dpi::LogicalPosition::new(at.0, at.1));
    popup(&menu, window, position)?;
    let mut chosen = None;
    while let Ok(e) = MenuEvent::receiver().try_recv() {
        chosen = Choice::from_id(&e.id.0);
    }
    Ok(chosen)
}

#[cfg(target_os = "macos")]
fn popup(menu: &Menu, window: &Window, at: muda::dpi::Position) -> Result<()> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let RawWindowHandle::AppKit(h) = window.window_handle()?.as_raw() else {
        anyhow::bail!("not an AppKit window");
    };
    // SAFETY: winit's content view, alive with the window, on the main
    // thread (the event loop's); the menu tracks until it closes.
    unsafe { menu.show_context_menu_for_nsview(h.ns_view.as_ptr(), Some(at)) };
    Ok(())
}

#[cfg(windows)]
fn popup(menu: &Menu, window: &Window, at: muda::dpi::Position) -> Result<()> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let RawWindowHandle::Win32(h) = window.window_handle()?.as_raw() else {
        anyhow::bail!("not a Win32 window");
    };
    let hwnd = h.hwnd.get();
    // SAFETY: winit's window, alive with it, on its thread; the menu
    // tracks until it closes, and its choice comes to the subclass.
    unsafe {
        menu.attach_menu_subclass_for_hwnd(hwnd);
        menu.show_context_menu_for_hwnd(hwnd, Some(at));
        menu.detach_menu_subclass_from_hwnd(hwnd);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn popup(menu: &Menu, _window: &Window, _at: muda::dpi::Position) -> Result<()> {
    use gtk::prelude::*;
    // At the pointer (where the button or the shortcut was), with GTK's
    // events handled until it closes.
    let gtk_menu = menu.gtk_context_menu();
    gtk_menu.popup_at_pointer(None);
    while gtk_menu.is_visible() {
        gtk::main_iteration_do(true);
    }
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_survive_their_ids() {
        for c in [
            Choice::CtrlAltDel,
            Choice::Bitrate(15_000),
            Choice::FrameRate(120),
            Choice::Sound(false),
            Choice::Clipboard(false),
            Choice::Immersive(true),
            Choice::Stats(true),
            Choice::Fullscreen(true),
            Choice::Monitor(2),
            Choice::ReleaseKeys,
            Choice::Button(false),
            Choice::Pointer(true),
            Choice::Disconnect,
        ] {
            assert_eq!(Choice::from_id(&c.id()), Some(c));
        }
        assert_eq!(Choice::from_id("kbps:x"), None);
    }
}

/// The session button's size, in logical pixels.
const BUTTON: (f64, f64) = (44.0, 18.0);

/// Where the menu opens under the session button, in the window's logical
/// pixels: its middle, just below the button.
pub fn below_button(window: &Window) -> (f64, f64) {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    ((size.width - BUTTON.0) / 2.0, BUTTON.1 + 2.0)
}

/// Where the session button is in `window`, in its pixels (x, y, width,
/// height).
pub fn button_rect(window: &Window) -> (f64, f64, f64, f64) {
    let scale = window.scale_factor();
    let (w, h) = (BUTTON.0 * scale, BUTTON.1 * scale);
    let width = f64::from(window.inner_size().width);
    ((width - w) / 2.0, 0.0, w, h)
}

/// The session button, at the top of the window's middle: a click opens the
/// menu. On macOS a native button over the picture; on Windows and X11 a
/// small window of its own inside the viewer's, drawn here. (Wayland has
/// none: the shortcut opens the menu.)
#[cfg(target_os = "macos")]
pub use mac::Button;

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::Cell;

    use anyhow::{Result, bail};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{NSAutoresizingMaskOptions, NSButton, NSView};
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::{Window, WindowId};

    pub struct Ivars {
        pressed: Box<dyn Fn()>,
        enabled: Cell<bool>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; the class is
        // only used on the main thread, where its button is.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "RemoteSyncSessionButton"]
        #[ivars = Ivars]
        pub struct Target;

        impl Target {
            #[unsafe(method(pressed:))]
            fn pressed(&self, _sender: Option<&AnyObject>) {
                if self.ivars().enabled.get() {
                    (self.ivars().pressed)();
                }
            }
        }
    );

    pub struct Button {
        button: Retained<NSButton>,
        _target: Retained<Target>,
    }

    impl Button {
        pub fn new(window: &Window, pressed: Box<dyn Fn()>) -> Result<Button> {
            let Some(mtm) = MainThreadMarker::new() else {
                bail!("not on the main thread");
            };
            let RawWindowHandle::AppKit(h) = window.window_handle()?.as_raw() else {
                bail!("not an AppKit window");
            };
            // SAFETY: winit's content view, alive with the window, on the
            // main thread.
            let view: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
            let target = Target::alloc(mtm).set_ivars(Ivars {
                pressed,
                enabled: Cell::new(true),
            });
            // SAFETY: NSObject's init, on a fresh instance.
            let target: Retained<Target> = unsafe { msg_send![super(target), init] };
            // SAFETY: the target outlives the button (both kept here), and
            // its action takes the sender.
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("•••"),
                    Some(&target),
                    Some(sel!(pressed:)),
                    mtm,
                )
            };
            let (w, h) = super::BUTTON;
            let bounds = view.bounds();
            // At the top, wherever the view's origin is.
            let (y, keep) = if view.isFlipped() {
                (4.0, NSAutoresizingMaskOptions::ViewMaxYMargin)
            } else {
                (
                    bounds.size.height - h - 4.0,
                    NSAutoresizingMaskOptions::ViewMinYMargin,
                )
            };
            button.setFrame(NSRect::new(
                NSPoint::new((bounds.size.width - w) / 2.0, y),
                NSSize::new(w, h + 6.0),
            ));
            button.setAutoresizingMask(
                keep | NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMaxXMargin,
            );
            view.addSubview(&button);
            Ok(Button {
                button,
                _target: target,
            })
        }

        pub fn id(&self) -> Option<WindowId> {
            None
        }

        pub fn place(&self, _window: &Window) {}

        pub fn draw(&mut self) {}

        pub fn set_visible(&self, on: bool) {
            self.button.setHidden(!on);
        }
    }

    impl Drop for Button {
        fn drop(&mut self) {
            // Left in its view, which frees it with the window (AppKit may
            // still be tracking the mouse in it).
            // Its target goes now (a button doesn't retain its target).
            // SAFETY: on the main thread, where the button is used.
            unsafe { self.button.setTarget(None) };
            self.button.setHidden(true);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use drawn::Button;

#[cfg(not(target_os = "macos"))]
mod drawn {
    use std::num::NonZeroU32;
    use std::sync::Arc;

    use anyhow::Result;
    use winit::dpi::LogicalPosition;
    use winit::event_loop::ActiveEventLoop;
    use winit::raw_window_handle::HasWindowHandle;
    use winit::window::{Window, WindowId};

    pub struct Button {
        window: Arc<Window>,
        surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    }

    impl Button {
        /// A child window of `parent`'s (Windows, X11).
        pub fn new(event_loop: &ActiveEventLoop, parent: &Window) -> Result<Button> {
            let (w, h) = super::BUTTON;
            let raw = parent.window_handle()?.as_raw();
            // SAFETY: the parent is the viewer's window, which outlives the
            // button (the button is dropped first).
            let attrs = unsafe {
                Window::default_attributes()
                    .with_parent_window(Some(raw))
                    .with_decorations(false)
                    .with_resizable(false)
                    .with_inner_size(winit::dpi::LogicalSize::new(w, h))
                    .with_position(top_middle(parent))
            };
            let window = Arc::new(event_loop.create_window(attrs)?);
            let context =
                softbuffer::Context::new(window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let surface = softbuffer::Surface::new(&context, window.clone())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            window.set_cursor(winit::window::CursorIcon::Pointer);
            Ok(Button { window, surface })
        }

        pub fn id(&self) -> Option<WindowId> {
            Some(self.window.id())
        }

        /// Back at the top of the middle (the viewer's window resized).
        pub fn place(&self, parent: &Window) {
            self.window.set_outer_position(top_middle(parent));
        }

        pub fn set_visible(&self, on: bool) {
            self.window.set_visible(on);
        }

        /// A dark pill with three dots.
        pub fn draw(&mut self) {
            let size = self.window.inner_size();
            let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            else {
                return;
            };
            if self.surface.resize(w, h).is_err() {
                return;
            }
            let Ok(mut buffer) = self.surface.buffer_mut() else {
                return;
            };
            let (w, h) = (size.width as i64, size.height as i64);
            let dot = (h / 7).max(1);
            for (i, px) in buffer.iter_mut().enumerate() {
                let (x, y) = (i as i64 % w, i as i64 / w);
                let centre_y = h / 2;
                let on_dot = [-1i64, 0, 1].iter().any(|k| {
                    let cx = w / 2 + k * dot * 3;
                    (x - cx).pow(2) + (y - centre_y).pow(2) <= dot * dot
                });
                *px = if on_dot { 0x00E8_E8EC } else { 0x002B_2B30 };
            }
            let _ = buffer.present();
        }
    }

    fn top_middle(parent: &Window) -> LogicalPosition<f64> {
        let size = parent.inner_size().to_logical::<f64>(parent.scale_factor());
        LogicalPosition::new((size.width - super::BUTTON.0) / 2.0, 0.0)
    }
}
