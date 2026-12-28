//! The viewer's input on this computer.

#[cfg(not(any(windows, target_os = "macos")))]
use anyhow::Context;
use anyhow::Result;

#[cfg(target_os = "linux")]
use super::pipeline::use_kms;
use crate::remote::Rect;
use crate::remote::wire::ToHost;

/// The desktop that takes the viewer's input: with KMS capture (root, no
/// X display), the login-screen helper's virtual keyboard and absolute
/// pointer over the DRM display; else the session's own.
pub(super) fn open_input() -> Result<Box<dyn remotesync_input::Desktop>> {
    #[cfg(target_os = "linux")]
    if use_kms() {
        return Ok(Box::new(remotesync_input::login::LoginScreen::open()?));
    }
    remotesync_input::open()
}

/// Puts the pointer at `to`.
fn move_to(desktop: &dyn remotesync_input::Desktop, to: (i32, i32)) -> Result<()> {
    // On macOS, a warp moves the pointer without telling any program:
    // nothing would be dragged, or notice the pointer over it.
    if cfg!(target_os = "macos") {
        let from = desktop.pointer()?;
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        if (dx, dy) != (0, 0) {
            desktop.inject(&remotesync_input::Event::Motion { dx, dy })?;
        }
        return Ok(());
    }
    desktop.warp(to.0, to.1)
}

/// Ctrl+Alt+Del, for a viewer in control: Windows' secure attention
/// sequence, which only SYSTEM may send (the console agent, which hosts the
/// session where the service runs); elsewhere the three keys (a Mac has no
/// such sequence).
pub(super) fn secure_attention(desktop: Option<&dyn remotesync_input::Desktop>) -> Result<()> {
    #[cfg(windows)]
    {
        let _ = desktop;
        crate::remote::sas::send()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = desktop;
        anyhow::bail!("a Mac has no Ctrl+Alt+Del")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let desktop = desktop.context("no input")?;
        // Left Control, Left Alt, Delete (USB HID usages).
        let keys = [0xE0u16, 0xE2, 0x4C];
        for usage in keys {
            desktop.inject(&remotesync_input::Event::Key { usage, down: true })?;
        }
        for usage in keys.iter().rev() {
            desktop.inject(&remotesync_input::Event::Key {
                usage: *usage,
                down: false,
            })?;
        }
        Ok(())
    }
}

/// The viewer's input, on this screen.
pub(crate) fn apply(desktop: &dyn remotesync_input::Desktop, rect: Rect, msg: ToHost) {
    let done = match msg {
        ToHost::Pointer { x, y } => {
            let at = |frac: f32, origin: i32, size: u32| {
                origin + (frac.clamp(0.0, 1.0) * size.saturating_sub(1) as f32).round() as i32
            };
            let to = (at(x, rect.x, rect.width), at(y, rect.y, rect.height));
            move_to(desktop, to)
        }
        // Motion arrives as positions.
        ToHost::Input(remotesync_input::Event::Motion { .. }) => Ok(()),
        ToHost::Input(e) => desktop.inject(&e).map(|_| ()),
        ToHost::ReleaseAll => {
            desktop.release_all();
            Ok(())
        }
        ToHost::Keyframe
        | ToHost::End
        | ToHost::Relayed(_)
        | ToHost::Bitrate(_)
        | ToHost::Sound(_)
        | ToHost::Ping(_)
        | ToHost::SecureAttention
        | ToHost::RequestControl
        | ToHost::ReleaseControl
        | ToHost::Received(_)
        | ToHost::FrameRate(_)
        | ToHost::Clipboard(_)
        | ToHost::ShareClipboard(_) => Ok(()),
    };
    if let Err(e) = done {
        // Once for each reason in a row: every event may fail.
        static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        let why = format!("{e:#}");
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if *last != why {
            log::warn!("desktop: input: {why}");
            *last = why;
        }
    }
}
