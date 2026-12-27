//! Remote desktop's viewer, a process of its own.

use remotesync_core::Locked;
use remotesync_core::api::Res;

/// Remote desktop: the viewer, a process of its own (`remotesync view`,
/// see the desktop crate's `remote` module), for `device` (an ID); its
/// windows are called "RemoteSync: `name`" (`studio@ann`). It says its errors
/// itself.
#[tauri::command]
pub fn view_screen(app: tauri::AppHandle, device: String, name: String) -> Res<()> {
    // One viewer per device: from the press until its window closes, the
    // app's Control button for it is off (it connects for a while first).
    if !VIEWING.locked().insert(device.clone()) {
        return Ok(());
    }
    tell_viewing(&app);
    let done = {
        let (app, device) = (app.clone(), device.clone());
        move || {
            VIEWING.locked().remove(&device);
            tell_viewing(&app);
        }
    };
    spawn_viewer_then(&["view", &device, "--title", &name], done)
}

/// The devices whose viewer runs (by ID).
static VIEWING: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The devices whose viewer runs, for a window that opens.
#[tauri::command]
pub fn viewing() -> Vec<String> {
    VIEWING.locked().iter().cloned().collect()
}

fn tell_viewing(app: &tauri::AppHandle) {
    use tauri::Emitter;
    let _ = app.emit("viewing", viewing());
}

/// A share from the call's other device (parked as `id`), from `from`: the
/// viewer takes it.
pub fn view_share(id: u64, from: &str) -> Res<()> {
    spawn_viewer(&[
        "view",
        "--share",
        &id.to_string(),
        "--title",
        &format!("{from} (shared)"),
    ])
}

/// The viewer process with `args`; it says its errors itself.
fn spawn_viewer(args: &[&str]) -> Res<()> {
    spawn_viewer_then(args, || {})
}

/// As [`spawn_viewer`], with `done` run when the viewer ends (or doesn't
/// start).
fn spawn_viewer_then(args: &[&str], done: impl FnOnce() + Send + 'static) -> Res<()> {
    let started = std::env::current_exe()
        .map_err(|e| e.to_string())
        .and_then(|exe| {
            std::process::Command::new(exe)
                .args(args)
                .stdin(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Could not start the viewer: {e}"))
        });
    let mut viewer = match started {
        Ok(v) => v,
        Err(e) => {
            done();
            return Err(e);
        }
    };
    // Waited for, so that it isn't left as a zombie when it ends.
    std::thread::Builder::new()
        .name("viewer-wait".into())
        .spawn(move || {
            let _ = viewer.wait();
            done();
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}
