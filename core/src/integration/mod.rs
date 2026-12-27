//! OS integration: a "Send with RemoteSync" entry in the file manager's
//! context menu, plus (Linux) a launcher entry and icons.
//!
//! Every entry just runs `remotesync send <paths…>`, which forwards to the
//! running instance over IPC (see `ipc.rs`), or starts the app with the
//! send dialog open.
//!
//! - **Windows**: per-user registry verbs under `HKCU\Software\Classes`
//!   for files (`*`) and folders (`Directory`). No admin rights needed.
//! - **macOS**: a Finder Quick Action (`~/Library/Services/*.workflow`),
//!   shown under right-click > Quick Actions.
//! - **Linux**: Nautilus/Caja scripts, a Nemo action and a KDE Dolphin
//!   service menu. Thunar keeps custom actions in one shared `uca.xml`,
//!   so it isn't touched automatically (see docs/GUIDE.md).

use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(all(unix, not(target_os = "macos")))]
mod launcher;
#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(all(unix, not(target_os = "macos")))]
pub use launcher::{APP_ID, spawn_desktop_registration};
#[cfg(all(unix, not(target_os = "macos")))]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
use windows as imp;

pub const MENU_LABEL: &str = "Send with RemoteSync";

fn exe() -> Result<PathBuf> {
    let exe = crate::fsutil::current_exe()?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

pub fn install() -> Result<String> {
    imp::install(&exe()?)
}

pub fn uninstall() -> Result<String> {
    imp::uninstall()
}

pub fn is_installed() -> bool {
    imp::is_installed()
}

/// macOS: a Quick Action installed before it was switched on as it's
/// installed (see `imp::switch_on`) is switched on once, unless the user
/// set it either way. Elsewhere nothing.
pub fn ensure_switched_on() {
    #[cfg(target_os = "macos")]
    imp::switch_on_if_unset();
}
