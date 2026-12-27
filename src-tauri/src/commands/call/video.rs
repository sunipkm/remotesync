//! A call's video, for the call window.

use remotesync_core::api::Res;

use super::CALL;
use super::test::CAMERA_TEST;

/// Where the call's video frames go: the call window's channel, once it
/// asks (see `call_video`).
pub(super) static VIDEO_SINK: std::sync::Mutex<
    Option<tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>>,
> = std::sync::Mutex::new(None);

/// A frame for the call window: a byte of flags (1: this side's own, 2: a
/// keyframe), the capture time in microseconds (8 bytes, little-endian),
/// then the frame (an Annex B access unit).
pub(super) fn video_message(f: &remotesync_desktop::call::video::VideoFrame) -> Vec<u8> {
    let mut m = Vec::with_capacity(9 + f.data.len());
    m.push(u8::from(f.own) | (u8::from(f.keyframe) << 1));
    m.extend_from_slice(&f.micros.to_le_bytes());
    m.extend_from_slice(&f.data);
    m
}

/// The call window takes the call's video frames on `channel` (both sides'
/// next frames are keyframes).
#[tauri::command]
pub fn call_video(channel: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>) -> Res<()> {
    *VIDEO_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(channel);
    call_keyframes()
}

/// Asks both sides, and the camera's test, for a keyframe (a decoder
/// restarting).
#[tauri::command]
pub fn call_keyframes() -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.video_keyframes();
    }
    let test = CAMERA_TEST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = test.1.as_ref() {
        t.0.keyframe();
    }
    Ok(())
}

/// Turns this side's camera on or off.
#[tauri::command]
pub fn call_camera(on: bool) -> Res<()> {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => c
            .set_camera(&remotesync_core::config::home_dir(), on)
            .map_err(|e| format!("{e:#}")),
        None => Err("No call is in progress".into()),
    }
}

/// The call's other device sends its camera (parked as `id`, from `from`):
/// taken for the call window, if this app holds the call.
pub fn take_video(id: u64, from: &str) {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => {
            if let Err(e) = c.take_video(&remotesync_core::config::home_dir(), id) {
                log::info!("video from {from}: {e:#}");
            }
        }
        None => log::info!("video from {from}: no call in this app"),
    }
}
