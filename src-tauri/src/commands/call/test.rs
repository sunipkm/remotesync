//! The devices of calls, and their tests (Settings → Calls).

use remotesync_core::api::Res;
use std::sync::Arc;

use super::video::video_message;

/// This computer's microphones, speakers and cameras (Settings → Calls).
#[tauri::command]
pub async fn call_devices() -> Res<remotesync_desktop::call::devices::Devices> {
    tauri::async_runtime::spawn_blocking(remotesync_desktop::call::devices::list)
        .await
        .map_err(|e| e.to_string())
}

/// The microphone's test (Settings → Calls), while it runs, and its number.
static METER: std::sync::Mutex<(u64, Option<remotesync_desktop::call::Meter>)> =
    std::sync::Mutex::new((0, None));

/// The longest a test of the microphone runs, should the page that began it
/// not end it.
const TEST_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// Tests the microphone that calls use: its level (0 to 1), 20 times a
/// second, on `channel`, until [`call_stop_test`].
#[tauri::command]
pub fn call_test_microphone(channel: tauri::ipc::Channel<f32>) -> Res<()> {
    let home = remotesync_core::config::home_dir();
    let meter = remotesync_desktop::call::Meter::start(&home, move |level| {
        let _ = channel.send(level);
    })
    .map_err(|e| format!("{e:#}"))?;
    let number = {
        let mut now = METER.lock().unwrap_or_else(|e| e.into_inner());
        *now = (now.0 + 1, Some(meter));
        now.0
    };
    std::thread::spawn(move || {
        std::thread::sleep(TEST_FOR);
        let mut now = METER.lock().unwrap_or_else(|e| e.into_inner());
        if now.0 == number {
            now.1 = None;
        }
    });
    Ok(())
}

#[tauri::command]
pub fn call_stop_test() {
    METER.lock().unwrap_or_else(|e| e.into_inner()).1 = None;
}

/// Why the camera stopped, and whether the user declined it to RemoteSync
/// (then only the system's settings permit it).
#[derive(Clone, serde::Serialize)]
pub struct CameraFailed {
    why: String,
    declined: bool,
}

impl CameraFailed {
    pub(super) fn new(why: String) -> CameraFailed {
        CameraFailed {
            why,
            declined: remotesync_desktop::call::camera_declined(),
        }
    }
}

/// The camera's test, which stops with this.
pub(super) struct CameraTest(pub(super) remotesync_desktop::call::video::Sending);

impl Drop for CameraTest {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The camera's test (Settings → Calls), while it runs, and its number.
pub(super) static CAMERA_TEST: std::sync::Mutex<(u64, Option<CameraTest>)> =
    std::sync::Mutex::new((0, None));

/// Tests the camera that calls use: its frames on `channel`, as
/// [`call_video`] gives them, until [`call_stop_camera_test`]. A camera that
/// fails ends it with a [`CameraFailed`] on `channel`.
#[tauri::command]
pub fn call_test_camera(channel: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>) -> Res<()> {
    let home = remotesync_core::config::home_dir();
    // Held until the test is kept, so that its first frame finds it.
    let mut now = CAMERA_TEST.lock().unwrap_or_else(|e| e.into_inner());
    // The one before first: a camera opens once only.
    now.1 = None;
    now.0 += 1;
    let number = now.0;
    let (frames, limited) = (channel.clone(), std::sync::Once::new());
    let test = remotesync_desktop::call::video::test(
        &home,
        Arc::new(move |f| {
            // Counted from the first picture: the system may ask the user
            // for the camera before it.
            limited.call_once(|| {
                std::thread::spawn(move || {
                    std::thread::sleep(TEST_FOR);
                    let mut now = CAMERA_TEST.lock().unwrap_or_else(|e| e.into_inner());
                    if now.0 == number {
                        now.1 = None;
                    }
                });
            });
            let _ = frames.send(tauri::ipc::InvokeResponseBody::Raw(video_message(&f)));
        }),
        Box::new(move |why| {
            if why.is_empty() {
                return;
            }
            log::info!("the camera's test: {why}");
            if let Ok(json) = serde_json::to_string(&CameraFailed::new(why)) {
                let _ = channel.send(tauri::ipc::InvokeResponseBody::Json(json));
            }
        }),
    )
    .map_err(|e| format!("{e:#}"))?;
    now.1 = Some(CameraTest(test));
    Ok(())
}

#[tauri::command]
pub fn call_stop_camera_test() {
    CAMERA_TEST.lock().unwrap_or_else(|e| e.into_inner()).1 = None;
}

/// Opens the system's settings where the camera is permitted to apps (macOS).
#[tauri::command]
pub fn call_camera_settings() -> Res<()> {
    tauri_plugin_opener::open_url(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
        None::<&str>,
    )
    .map_err(|e| e.to_string())
}
