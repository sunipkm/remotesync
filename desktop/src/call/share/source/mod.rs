//! Each system's picker and capture, behind the same names.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

use std::time::Duration;

use anyhow::Result;

use crate::remote::capture::Picture;

/// Pictures of what was picked, as they change, with their size.
pub trait Source: Send {
    /// The next picture, waiting at most `wait`.
    fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>>;

    /// The user ended the share with the system's own control: an
    /// ordinary stop.
    fn finished(&self) -> bool {
        false
    }

    /// A whole screen was shared, and where (None: a window or an
    /// application, which cannot be controlled).
    fn screen(&self) -> Option<super::Screen> {
        None
    }
}

#[cfg(target_os = "linux")]
pub use linux::pick;
#[cfg(target_os = "macos")]
pub use mac::pick;
#[cfg(windows)]
pub use win::pick;
