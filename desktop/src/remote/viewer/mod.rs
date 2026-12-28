//! The viewer: a window of its own for each of the host's monitors (winit),
//! which shows the host's H.264 (`super::screen`: each system's decoder and
//! drawing), plays its sound (`super::playback`), and sends the keyboard and
//! mouse back when input is granted.

mod app;
mod immersive;
mod session;
#[cfg(target_os = "linux")]
mod shortcuts_wayland;
mod stats;
#[cfg(test)]
mod tests;
mod view;
mod window;

use std::io::Read;
use std::sync::Arc;

use anyhow::{Result, bail};
use winit::event_loop::EventLoop;

use super::wire::Hello;
use app::App;
use session::{CONNECTING, Incoming, Pending, sessions};

pub use session::NoReconnect;
pub use window::{fills_screen, picture_rect};

/// The windows' event loop has run: on macOS, AppKit can't show a dialog in
/// this process any more (the window library still handles its events, and
/// aborts once it has finished).
pub static LOOP_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Opens a connection to the host.
pub type Connect = Arc<dyn Fn() -> Result<Connection> + Send + Sync>;

/// What became of a frame given to a [`super::screen::Screen`].
#[derive(Debug, PartialEq, Eq)]
pub enum Shown {
    /// The decoder took it.
    Yes,
    /// The decoder lost its state, or never had it: only a keyframe helps.
    NeedsKeyframe,
}

/// Sends bytes to the host.
pub type Sender = Arc<dyn Fn(&[u8]) -> std::io::Result<()> + Send + Sync>;

/// The connection to the host: what it sends, and a way to send to it.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub send: Sender,
}

/// Shows the device's screens, each monitor in a window of its own, until
/// they're closed or the host ends the sessions. The window opens at once,
/// with a spinner ([`super::connecting`]), while `connect` opens the first
/// session (the primary monitor, with the sound, asked with `hello`) in the
/// background; `connect` then opens a connection for each other monitor,
/// and again for a window whose connection was lost (see
/// [`session::RECONNECT_FOR`]).
pub fn run(title: &str, hello: Hello, connect: Connect) -> Result<()> {
    // Kept on time while another window covers the viewer's (macOS's App
    // Nap would otherwise slow it, and the picture lag behind).
    let _awake = remotesync_core::power::Activity::latency_critical("Showing a remote screen");
    let mut event_loop = EventLoop::<(usize, Incoming)>::with_user_event();
    // Tests don't run on the main thread.
    #[cfg(all(test, target_os = "linux"))]
    winit::platform::x11::EventLoopBuilderExtX11::with_any_thread(&mut event_loop, true);
    let event_loop = event_loop.build()?;
    // Windows calls no keyboard hook of a program that reads raw input
    // itself (immersive mode's); the windows' events are all this needs.
    #[cfg(windows)]
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    {
        let (hello, connect, proxy) = (hello.clone(), connect.clone(), event_loop.create_proxy());
        std::thread::Builder::new()
            .name("viewer-connect".into())
            .spawn(move || {
                let event = match sessions(&hello, &connect) {
                    Ok(s) => Incoming::Ready(s),
                    Err(e) => Incoming::Failed(format!("{e:#}")),
                };
                let _ = proxy.send_event((CONNECTING, event));
            })?;
    }
    let mut app = App {
        views: Vec::new(),
        connecting: None,
        pending: Some(Pending {
            title: title.to_string(),
            hello: hello.clone(),
            connect,
            proxy: event_loop.create_proxy(),
        }),
        sound: None,
        ended: None,
        kbps: hello.kbps,
        fps: hello.fps,
        sound_on: true,
        clipboard: None,
        clipboard_on: true,
        immersive: None,
        sounds: hello.audio.clone(),
        show_stats: false,
        button_shown: true,
        pointer_shown: false,
        modifiers: winit::keyboard::ModifiersState::empty(),
        monitor_names: Vec::new(),
    };
    LOOP_RAN.store(true, std::sync::atomic::Ordering::Relaxed);
    event_loop.run_app(&mut app)?;
    match app.ended {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}
