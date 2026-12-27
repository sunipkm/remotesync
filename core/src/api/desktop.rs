//! Commands on remote desktops and calls.

use std::sync::Arc;

use super::{Res, plain};
use crate::Locked;
use crate::node::Node;

/// Whether the account's other devices may view and control this screen
/// (sessions running end when not), and whether it locks after they did.
pub(super) fn set_remote_desktop(
    node: &Arc<Node>,
    allow: bool,
    lock_on_disconnect: bool,
) -> Res<()> {
    {
        let mut cfg = node.config.locked();
        cfg.remote_desktop.allow = allow;
        cfg.remote_desktop.lock_on_disconnect = lock_on_disconnect;
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The bitrates (kbit/s) this device asks of the ones it views, from the
/// next session on.
pub(super) fn set_remote_desktop_bitrates(
    node: &Arc<Node>,
    video_kbps: u32,
    audio_kbps: u32,
) -> Res<()> {
    use crate::config::RemoteDesktop;
    if !RemoteDesktop::VIDEO_KBPS.contains(&video_kbps)
        || !RemoteDesktop::AUDIO_KBPS.contains(&audio_kbps)
    {
        return Err("Bitrate out of range".into());
    }
    {
        let mut cfg = node.config.locked();
        cfg.remote_desktop.video_kbps = video_kbps;
        cfg.remote_desktop.audio_kbps = audio_kbps;
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The frame rate this device asks of the ones it views, from the next
/// session on.
pub(super) fn set_remote_desktop_frame_rate(node: &Arc<Node>, fps: u32) -> Res<()> {
    if !crate::config::RemoteDesktop::FPS.contains(&fps) {
        return Err("Frame rate out of range".into());
    }
    node.config.locked().remote_desktop.fps = fps;
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// What calls use here as `kind` (`microphone`, `speakers`, `camera`): a
/// device (its ID and name), or the system's default. A call in progress
/// follows.
pub(super) fn set_call_device(
    node: &Arc<Node>,
    kind: String,
    id: Option<String>,
    name: Option<String>,
) -> Res<()> {
    let device = id.map(|id| crate::config::CallDevice {
        name: name.unwrap_or_else(|| id.clone()),
        id,
    });
    {
        let mut cfg = node.config.locked();
        match kind.as_str() {
            "microphone" => cfg.calls.microphone = device,
            "speakers" => cfg.calls.speakers = device,
            "camera" => cfg.calls.camera = device,
            _ => return Err(format!("Unknown kind of device: {kind}")),
        }
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// Asks the system for the permissions remote desktop to this device needs
/// (macOS).
pub(super) fn request_remote_desktop_access(node: &Arc<Node>) -> Res<()> {
    if let Some(p) = crate::desktop::part() {
        p.request_remote_desktop_permission();
    }
    node.notify();
    Ok(())
}
