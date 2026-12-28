//! Remote desktop: another of the account's devices views this screen and
//! controls it (see docs/proposals/remotesync/remote-desktop.md). The
//! session runs over the service [`SERVICE`] ([`wire`] has its messages).
//!
//! - The host side is Linux with X11, Windows and macOS ([`share`]).
//! - The viewer is a window of its own, a separate process (`remotesync
//!   view <device>`, which the app starts). It reaches the device through
//!   the running app or daemon (`remotesync_core::service::relay`).

mod clipboard;
mod commands;
mod picture;
pub mod wire;

// The host: each system's capture, encoding and sound behind the same
// names.
#[cfg_attr(target_os = "macos", path = "audio_mac.rs")]
#[cfg_attr(windows, path = "audio_win.rs")]
mod audio;
#[cfg_attr(target_os = "macos", path = "capture_mac.rs")]
#[cfg_attr(windows, path = "capture_win.rs")]
pub(crate) mod capture;
#[cfg(target_os = "linux")]
mod capture_kms;
#[cfg_attr(target_os = "macos", path = "encode_mac.rs")]
#[cfg_attr(windows, path = "encode_win/mod.rs")]
pub(crate) mod encode;
pub(crate) mod host;
mod lock;
// (macOS' encoder takes the system's own pictures, which it does not make.)
#[cfg(any(windows, all(test, target_os = "linux")))]
mod measure;
mod mute;
pub(crate) mod pace;
#[cfg(windows)]
#[path = "sas_win.rs"]
mod sas;
#[cfg(target_os = "macos")]
pub(crate) mod stream_mac;
#[cfg(target_os = "macos")]
mod tap_mac;
#[cfg(windows)]
#[path = "vdisplay_win.rs"]
pub mod vdisplay;

// The viewer: its windows, and each system's decoding, drawing and sound
// behind the same names. Not in a host device's build.
#[cfg(feature = "viewer")]
mod connecting;
#[cfg(feature = "viewer")]
mod menu;
#[cfg(feature = "viewer")]
#[cfg_attr(target_os = "linux", path = "playback_linux.rs")]
#[cfg_attr(target_os = "macos", path = "playback_mac.rs")]
#[cfg_attr(windows, path = "playback_win.rs")]
mod playback;
#[cfg(feature = "viewer")]
mod pointer;
#[cfg(feature = "viewer")]
#[cfg_attr(target_os = "linux", path = "screen_linux.rs")]
#[cfg_attr(target_os = "macos", path = "screen_mac.rs")]
#[cfg_attr(windows, path = "screen_win/mod.rs")]
mod screen;
mod timing;
#[cfg(feature = "viewer")]
mod viewer;

#[cfg(feature = "viewer")]
pub(crate) use viewer::{Connect as ViewerConnect, Connection as ViewerConnection, NoReconnect};

#[cfg(target_os = "macos")]
use picture::annex_b;
#[cfg(all(windows, feature = "viewer"))]
use picture::nv12_into;

pub use commands::main_if_view;
#[cfg(target_os = "linux")]
pub(crate) use host::tend_sound;
pub use picture::{Cursor, bgrx_to_nv12, draw_cursor, fit, nal_types};

use std::sync::Arc;

use remotesync_core::node::Node;

/// The remote desktop service, and its protocol's version.
pub const SERVICE: &str = remotesync_core::service::DESKTOP;

/// Lets the account's other devices view and control this screen, where
/// this system can share it.
pub fn share(node: &Arc<Node>) {
    host::serve(node);
}

/// Whether the system lets this app share the screen: macOS asks the user
/// (None: nothing to ask here).
pub fn permitted() -> Option<bool> {
    #[cfg(target_os = "macos")]
    return Some(stream_mac::permitted());
    #[cfg(not(target_os = "macos"))]
    None
}

/// Asks the user for what [`permitted`] says is missing.
pub fn request_permission() {
    #[cfg(target_os = "macos")]
    stream_mac::request_permission();
}

/// `remotesync agent` asked for a remote desktop session: hosts it on the
/// agent's line (see `host::serve_on_stdio`), with the console's sound.
#[cfg(windows)]
pub fn host_in_agent(peer: String) -> anyhow::Result<()> {
    host::serve_on_stdio(peer)
}

/// A rectangle of the desktop, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Capture's error when the system shows another desktop than the one
/// captured (Windows: the sign-in or a UAC prompt, and back): it goes on
/// with a capture opened on a new thread.
#[derive(Debug)]
pub struct Handover;

impl std::fmt::Display for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another desktop is shown")
    }
}

impl std::error::Error for Handover {}

/// Which monitor to capture: `index` if given (an error if there's no such
/// one), else the primary, else the first.
pub fn pick<R>(monitors: &[(wire::Monitor, R)], index: Option<usize>) -> anyhow::Result<usize> {
    match index {
        Some(i) if i < monitors.len() => Ok(i),
        Some(i) => anyhow::bail!(
            "monitor {} does not exist (the remote computer has {})",
            i + 1,
            monitors.len()
        ),
        None => Ok(monitors.iter().position(|(m, _)| m.primary).unwrap_or(0)),
    }
}

/// Where the app leaves its icon in the chosen accent (a PNG), for the
/// viewer, a process of its own. Absent, the installed icon is used.
pub fn icon_file(home: &std::path::Path) -> std::path::PathBuf {
    home.join("viewer-icon.png")
}
