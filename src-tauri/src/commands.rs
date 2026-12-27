//! Commands the frontend invokes: the engine's (see `remotesync_core::api`),
//! run on this app's node or by the user's daemon, and the app's own
//! (windows, pickers, opening files, updates). Errors come back as one
//! plain sentence for the UI.

// `#[tauri::command]` expands async commands with `unreachable!()`; none is
// written here.
#![allow(clippy::unreachable)]

use std::path::PathBuf;
use std::sync::Arc;

use remotesync_core::Locked;
use remotesync_core::api::{self, Res, client::Remote, dto::DirEntryDto};
use remotesync_core::integration;
use remotesync_core::node::Node;
use serde_json::{Value, json};
use tauri::State;

/// Who runs the engine.
#[derive(Clone)]
pub enum Engine {
    /// This app, on its own node.
    Local(Arc<Node>),
    /// The user's daemon; the app's node isn't started.
    Remote(Remote),
}

impl Engine {
    pub async fn call(&self, cmd: &str, args: Value) -> Res<Value> {
        match self {
            Engine::Local(node) => api::call(node, cmd, args).await,
            Engine::Remote(r) => {
                let (r, cmd) = (r.clone(), cmd.to_string());
                tauri::async_runtime::spawn_blocking(move || r.call(&cmd, args))
                    .await
                    .map_err(|e| e.to_string())?
            }
        }
    }

    /// A command whose answer is a string.
    async fn text(&self, cmd: &str, args: Value) -> Res<String> {
        let v = self.call(cmd, args).await?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{cmd}: no answer"))
    }
}

pub struct AppState {
    /// The engine's node, or (remote) the app's own, unstarted.
    pub node: Arc<Node>,
    pub engine: Engine,
    pub ready: Arc<std::sync::atomic::AtomicBool>,
}

/// One of the engine's commands (`remotesync_core::api::call`), with the
/// arguments the frontend gives.
#[tauri::command]
pub async fn engine(state: State<'_, AppState>, cmd: String, args: Option<Value>) -> Res<Value> {
    state.engine.call(&cmd, args.unwrap_or(Value::Null)).await
}

/// Shows a transfer's item in the file manager (see [`reveal`]).
#[tauri::command]
pub async fn show_transfer(state: State<'_, AppState>, id: u64) -> Res<()> {
    let place = state
        .engine
        .text("transfer_place", json!({ "id": id }))
        .await?;
    reveal(std::path::Path::new(&place))
}

/// Shows `place` in the file manager, selected in its folder; if it's gone
/// (moved, discarded), opens the folder it was in.
pub fn reveal(place: &std::path::Path) -> Res<()> {
    if place.exists() {
        return tauri_plugin_opener::reveal_item_in_dir(place).map_err(|e| e.to_string());
    }
    match place.parent().filter(|d| d.is_dir()) {
        Some(dir) => tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| e.to_string()),
        None => Err(format!("{} no longer exists", place.display())),
    }
}

async fn chat_file(state: &AppState, peer: String, id: String) -> Res<PathBuf> {
    let path = state
        .engine
        .text("chat_file", json!({ "peer": peer, "id": id }))
        .await?;
    Ok(PathBuf::from(path))
}

#[tauri::command]
pub async fn chat_open_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let path = chat_file(&state, peer, id).await?;
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn chat_reveal_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let path = chat_file(&state, peer, id).await?;
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string())
}

/// Opens the pending sign-in link again (e.g. the browser tab was closed).
#[tauri::command]
pub async fn account_open_sign_in(state: State<'_, AppState>) -> Res<()> {
    let url = state
        .engine
        .text("account_sign_in_url", Value::Null)
        .await?;
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_integration(install: bool) -> Res<String> {
    let r = if install {
        integration::install()
    } else {
        integration::uninstall()
    };
    r.map_err(|e| format!("{e:#}"))
}

/// The frontend calls this once its event listeners are set up; queued UI
/// events (e.g. a context-menu Send that started the app) are delivered
/// from then on, so none are lost while the page loads.
/// Which of these local paths are folders (for icons in the Send dialog).
#[tauri::command]
pub fn paths_info(paths: Vec<String>) -> Vec<bool> {
    paths
        .iter()
        .map(|p| std::path::Path::new(p).is_dir())
        .collect()
}

#[tauri::command]
pub async fn ui_ready(state: State<'_, AppState>) -> Res<()> {
    log::info!("frontend ready");
    state
        .ready
        .store(true, std::sync::atomic::Ordering::Relaxed);
    state.engine.call("refresh", Value::Null).await.map(|_| ())
}

#[tauri::command]
pub async fn set_autostart(state: State<'_, AppState>, enabled: bool) -> Res<String> {
    let r = remotesync_core::autostart::set(enabled).map_err(|e| format!("{e:#}"));
    let _ = state.engine.call("refresh", Value::Null).await;
    r
}

/// Whether RemoteSync can keep running when the user signs out (a system
/// service), and whether it does for them.
#[tauri::command]
pub async fn service_state() -> Res<remotesync_core::enroll::ServiceState> {
    tauri::async_runtime::spawn_blocking(remotesync_core::enroll::state)
        .await
        .map_err(|e| e.to_string())
}

/// Turns the service on or off for this user (asks for an administrator).
/// The app then starts again: as the service's window, or running
/// RemoteSync itself.
#[tauri::command]
pub async fn set_service(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Res<String> {
    let done = tauri::async_runtime::spawn_blocking(move || remotesync_core::enroll::set(enabled))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    let remote = matches!(state.engine, Engine::Remote(_));
    if remote != enabled {
        crate::update::restart(&app, &state.node);
    }
    Ok(done)
}

#[cfg(target_os = "linux")]
use remotesync_core::loginscreen as login_setting;
#[cfg(windows)]
use remotesync_core::signin as login_setting;

/// Linux and Windows: input at the login screen (see
/// `remotesync_core::loginscreen` and `remotesync_core::signin`): whether
/// it's offered to this user, on, and whose.
#[tauri::command]
pub async fn login_screen_state() -> Res<serde_json::Value> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let s = tauri::async_runtime::spawn_blocking(login_setting::state)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::to_value(s).map_err(|e| e.to_string())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(serde_json::json!({ "available": false, "on": false, "mine": false, "owner": null }))
    }
}

/// Linux and Windows: turns input at the login screen on or off (asks for an
/// administrator; off only for whoever turned it on).
#[tauri::command]
pub async fn set_login_screen(on: bool) -> Res<String> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            if on {
                login_setting::on()
            } else {
                login_setting::off()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = on;
        Err("Supported only on Linux and Windows".into())
    }
}

/// macOS: whether the `remotesync` command is set up in Terminal.
#[tauri::command]
pub async fn cli_tool_state() -> Res<remotesync_core::cli_tool::State> {
    tauri::async_runtime::spawn_blocking(remotesync_core::cli_tool::state)
        .await
        .map_err(|e| e.to_string())
}

/// Sets up (or brings up to date) the `remotesync` command, or takes it
/// away (asks for an administrator).
#[tauri::command]
pub async fn set_cli_tool(on: bool) -> Res<String> {
    tauri::async_runtime::spawn_blocking(move || {
        if on {
            remotesync_core::cli_tool::install()
        } else {
            remotesync_core::cli_tool::remove()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

/// Brings RemoteSync's service up to this version (asks for an
/// administrator).
#[tauri::command]
pub async fn update_service() -> Res<String> {
    tauri::async_runtime::spawn_blocking(remotesync_core::enroll::update)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// macOS: a native open panel that picks files and folders together.
/// Elsewhere `None`: the native pickers there can't mix the two, so the UI
/// uses its built-in picker (LocalPicker) for a mix.
#[tauri::command]
pub async fn pick_items(app: tauri::AppHandle) -> Res<Option<Vec<String>>> {
    #[cfg(target_os = "macos")]
    let picked = {
        // AppKit panels live on the main thread.
        let (tx, rx) = std::sync::mpsc::channel();
        app.run_on_main_thread(move || {
            let _ = tx.send(open_panel());
        })
        .map_err(|e| e.to_string())?;
        let paths = tauri::async_runtime::spawn_blocking(move || rx.recv())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Some(paths)
    };
    #[cfg(not(target_os = "macos"))]
    let picked = {
        let _ = app;
        None
    };
    Ok(picked)
}

#[cfg(target_os = "macos")]
fn open_panel() -> Vec<String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSOpenPanel;
    use objc2_foundation::NSString;
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(true);
    panel.setAllowsMultipleSelection(true);
    panel.setPrompt(Some(&NSString::from_str("Choose")));
    // NSModalResponseOK
    if panel.runModal() != 1 {
        return Vec::new();
    }
    panel
        .URLs()
        .iter()
        .filter_map(|u| u.path().map(|p| p.to_string()))
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPlace {
    pub name: String,
    pub path: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalListing {
    /// The folder listed (absolute).
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryDto>,
    /// Shortcuts: home, standard folders, drives (Windows) or `/`.
    pub places: Vec<LocalPlace>,
}

/// Lists a folder on this computer for the built-in picker (files and
/// folders, any number of each), used where the OS picker can't mix them.
/// `None`: the home folder.
#[tauri::command]
pub async fn list_local(path: Option<String>) -> Res<LocalListing> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let dir = path.map(PathBuf::from).unwrap_or_else(|| home.clone());
        let entries = remotesync_core::fsutil::list_dir(&dir).map_err(|e| format!("{e:#}"))?;
        let mut places = vec![LocalPlace {
            name: "Home".into(),
            path: home.display().to_string(),
        }];
        for (name, p) in [
            ("Desktop", dirs::desktop_dir()),
            ("Documents", dirs::document_dir()),
            ("Downloads", dirs::download_dir()),
            ("Pictures", dirs::picture_dir()),
            ("Videos", dirs::video_dir()),
            ("Music", dirs::audio_dir()),
        ] {
            if let Some(p) = p.filter(|p| p.is_dir()) {
                places.push(LocalPlace {
                    name: name.into(),
                    path: p.display().to_string(),
                });
            }
        }
        #[cfg(windows)]
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if std::path::Path::new(&root).is_dir() {
                places.push(LocalPlace {
                    name: format!("{}:", letter as char),
                    path: root,
                });
            }
        }
        #[cfg(not(windows))]
        places.push(LocalPlace {
            name: "Computer".into(),
            path: "/".into(),
        });
        Ok(LocalListing {
            path: dir.display().to_string(),
            parent: dir.parent().map(|p| p.display().to_string()),
            entries: entries.into_iter().map(DirEntryDto::from).collect(),
            places,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ────────────────────────────── updates ──────────────────────────────

#[tauri::command]
pub fn update_state(updates: State<crate::update::Updates>) -> crate::update::UpdateDto {
    updates.get()
}

#[tauri::command]
pub async fn update_check(app: tauri::AppHandle) -> crate::update::UpdateDto {
    crate::update::check(&app).await
}

#[tauri::command]
pub async fn update_install(app: tauri::AppHandle, state: State<'_, AppState>) -> Res<()> {
    let (node, engine) = (state.node.clone(), state.engine.clone());
    crate::update::install(&app, &node, &engine).await
}

/// The app's icons in the chosen accent, drawn by the UI (see `appicon`).
#[tauri::command]
pub fn set_app_icons(
    app: tauri::AppHandle,
    accent: String,
    tray: Vec<u8>,
    window: Vec<u8>,
    app_icon: Vec<Vec<u8>>,
) -> Res<()> {
    crate::appicon::set(&app, &accent, tray, window, app_icon)
}

/// The keyboard and mouse arrangement in a window of its own, for when the
/// app's window is too narrow to drag screens around in. Brought to the
/// front if it's open already. Async: on Windows, a window built from a
/// synchronous command (run on the main thread, which WebView2 needs to set
/// the window up) stays blank.
#[tauri::command]
pub async fn open_arrange_window(app: tauri::AppHandle, desk: Option<String>) -> Res<()> {
    use tauri::{Emitter, Manager};
    // Desk IDs are of letters, digits and dashes (see desktop/kvm/layout.rs).
    let desk = desk.filter(|d| d.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    if let Some(w) = app.get_webview_window("arrange") {
        // Open already: it shows the desk asked for.
        let _ = app.emit_to("arrange", "arrange-desk", desk.clone());
        let _ = w.unminimize();
        w.show().map_err(|e| e.to_string())?;
        return w.set_focus().map_err(|e| e.to_string());
    }
    let url = match &desk {
        Some(d) => format!("index.html?window=arrange&desk={d}"),
        None => "index.html?window=arrange".to_string(),
    };
    tauri::WebviewWindowBuilder::new(&app, "arrange", tauri::WebviewUrl::App(url.into()))
        .title("Arrange Screens")
        .inner_size(760.0, 520.0)
        .min_inner_size(520.0, 380.0)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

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

/// The call in progress (one at a time), for muting and hanging up.
static CALL: std::sync::Mutex<Option<Arc<remotesync_desktop::call::Control>>> =
    std::sync::Mutex::new(None);

/// A call's news, for the window: with whom, and what became of it.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CallUpdate {
    peer: String,
    #[serde(flatten)]
    event: remotesync_desktop::call::Event,
}

/// The call in progress as the call window shows it (`call_state`, and the
/// `call-state` event at every change).
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CallState {
    /// With whom.
    peer: String,
    /// `calling` (ringing the other side), `ringing` (the other side
    /// rings), `connecting` (answered here) or `connected`.
    stage: &'static str,
    /// When it connected (Unix time in milliseconds).
    since: Option<u64>,
    muted: bool,
    /// The other side muted, or has no microphone or no speakers.
    peer_sound: remotesync_desktop::call::PeerSound,
    /// This side's microphones, speakers and cameras, and the ones in use;
    /// none until they were opened.
    devices: Option<remotesync_desktop::call::devices::Devices>,
    /// This side shares a screen or a window.
    sharing: bool,
    /// The other device controls the shared screen.
    controlled: bool,
    /// The other device asks to control the shared screen.
    control_requested: bool,
    /// This side's camera is sent.
    camera: bool,
    /// The other device's video comes.
    peer_video: bool,
}

static CALL_STATE: std::sync::Mutex<Option<CallState>> = std::sync::Mutex::new(None);

/// The call in progress, for the call window when it opens.
#[tauri::command]
pub fn call_state() -> Option<CallState> {
    CALL_STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Changes the call's state and tells the windows.
fn update_call_state(app: &tauri::AppHandle, change: impl FnOnce(&mut Option<CallState>)) {
    use tauri::Emitter;
    let now = {
        let mut state = CALL_STATE.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut state);
        state.clone()
    };
    let _ = app.emit("call-state", now);
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The windows hear of the call (`call` and `call-state` events); once it's
/// over, it's forgotten here and its window closes.
fn call_events(app: tauri::AppHandle, peer: String) -> remotesync_desktop::call::Events {
    use remotesync_desktop::call::Event;
    use tauri::Emitter;
    Arc::new(move |event| {
        if matches!(event, Event::Ended { .. }) {
            *CALL.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        match &event {
            Event::Sharing { on: true, .. } => share_control(&app, true),
            Event::Sharing { on: false, .. } | Event::Ended { .. } => share_control(&app, false),
            _ => {}
        }
        update_call_state(&app, |state| {
            if matches!(event, Event::Ended { .. }) {
                *state = None;
                return;
            }
            let Some(s) = state.as_mut() else { return };
            match &event {
                Event::Ringing => s.stage = "ringing",
                Event::Connected { .. } => {
                    s.stage = "connected";
                    s.since = Some(unix_ms());
                }
                Event::PeerSound(sound) => s.peer_sound = *sound,
                Event::Devices(d) => s.devices = Some(d.clone()),
                Event::Sharing { on, .. } => {
                    s.sharing = *on;
                    s.controlled &= *on;
                    s.control_requested &= *on;
                }
                Event::ControlRequested => s.control_requested = true,
                Event::Controlled { on } => {
                    s.controlled = *on;
                    s.control_requested = false;
                }
                Event::Camera { on, .. } => s.camera = *on,
                Event::PeerVideo { on } => s.peer_video = *on,
                Event::Ended { .. } => {}
            }
        });
        if matches!(event, Event::Ended { .. }) {
            call_window(&app, None);
            *VIDEO_SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else if matches!(event, Event::ControlRequested) {
            call_window(&app, Some(peer.clone()));
        }
        // A video call: the camera once connected.
        if matches!(event, Event::Connected { .. })
            && WANT_CAMERA.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            std::thread::spawn(|| {
                if let Err(e) = call_camera(true) {
                    log::info!("call: the camera: {e}");
                }
            });
        }
        if let Event::Camera { on: false, why } = &event
            && !why.is_empty()
        {
            let _ = app.emit("call-camera-failed", CameraFailed::new(why.clone()));
        }
        let _ = app.emit(
            "call",
            CallUpdate {
                peer: peer.clone(),
                event,
            },
        );
    })
}

/// The sharing control's size, in logical pixels, and its distance from the
/// top of the screen (below macOS's menu bar).
const SHARE_CONTROL: (f64, f64) = (300.0, 44.0);
const SHARE_CONTROL_TOP: f64 = if cfg!(target_os = "macos") {
    36.0
} else {
    12.0
};

/// While this device shares: a small window that stays on top, with the
/// share's time and Stop Sharing, for when the app's window is hidden or
/// covered. Kept out of the share itself where the system allows (Windows,
/// macOS), so a shared monitor does not show it. Closed when sharing ends.
fn share_control(app: &tauri::AppHandle, open: bool) {
    // On the async runtime, as the Arrange window is built: building or
    // closing a window waits for the main thread, which the caller may be
    // (a command) or wait on.
    let app = app.clone();
    tauri::async_runtime::spawn(async move { share_control_now(&app, open) });
}

fn share_control_now(app: &tauri::AppHandle, open: bool) {
    use tauri::Manager;
    let existing = app.get_webview_window("share-control");
    if !open {
        if let Some(w) = existing {
            match w.close() {
                Ok(()) => log::info!("the sharing control: closed"),
                Err(e) => log::warn!("the sharing control: closing: {e}"),
            }
        }
        return;
    }
    if existing.is_some() {
        log::info!("the sharing control: open already");
        return;
    }
    log::info!("the sharing control: opening");
    let (width, height) = SHARE_CONTROL;
    let x = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| (f64::from(m.size().width) / m.scale_factor() - width) / 2.0)
        .unwrap_or(200.0);
    let built = tauri::WebviewWindowBuilder::new(
        app,
        "share-control",
        tauri::WebviewUrl::App("index.html?window=share-control".into()),
    )
    .title("Sharing")
    .inner_size(width, height)
    // Its size held (GTK otherwise makes an unresizable window without
    // decorations as tall as it likes).
    .min_inner_size(width, height)
    .max_inner_size(width, height)
    .position(x.max(0.0), SHARE_CONTROL_TOP)
    .resizable(cfg!(target_os = "linux"))
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .content_protected(true);
    // Not taking the focus from the window in front, where that does not
    // keep it hidden (on Windows, a window built unfocused may never show).
    #[cfg(not(windows))]
    let built = built.focused(false);
    match built.build() {
        Ok(w) => {
            let _ = w.show();
            let _ = w.set_size(tauri::LogicalSize::new(width, height));
            log::info!(
                "the sharing control: open (visible {:?}, at {:?}, {:?})",
                w.is_visible(),
                w.outer_position(),
                w.outer_size()
            );
        }
        Err(e) => log::warn!("the sharing control: {e}"),
    }
}

/// The call window's size, in logical pixels, and its smallest.
const CALL_WINDOW: (f64, f64) = (640.0, 500.0);
const CALL_WINDOW_MIN: (f64, f64) = (300.0, 360.0);

/// The call window, with `peer` (opened, or brought to the front if open),
/// or none (closed). Closing it hangs up (see `app`).
fn call_window(app: &tauri::AppHandle, peer: Option<String>) {
    // On the async runtime, as the sharing control is built.
    let app = app.clone();
    tauri::async_runtime::spawn(async move { call_window_now(&app, peer) });
}

fn call_window_now(app: &tauri::AppHandle, peer: Option<String>) {
    use tauri::Manager;
    let existing = app.get_webview_window("call");
    let Some(peer) = peer else {
        if let Some(w) = existing {
            match w.destroy() {
                Ok(()) => log::info!("the call window: closed"),
                Err(e) => log::warn!("the call window: closing: {e}"),
            }
        }
        return;
    };
    crate::app::set_in_dock(app, true);
    if let Some(w) = existing {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let (width, height) = CALL_WINDOW;
    let (min_width, min_height) = CALL_WINDOW_MIN;
    let built = tauri::WebviewWindowBuilder::new(
        app,
        "call",
        tauri::WebviewUrl::App("index.html?window=call".into()),
    )
    .title(format!("Call with {peer}"))
    .inner_size(width, height)
    .min_inner_size(min_width, min_height)
    .center()
    .build();
    match built {
        Ok(_) => log::info!("the call window: open"),
        Err(e) => log::warn!("the call window: {e}"),
    }
}

/// Brings the call window to the front.
#[tauri::command]
pub fn call_show(app: tauri::AppHandle) -> Res<()> {
    let peer = CALL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.peer.clone());
    match peer {
        Some(p) => {
            call_window(&app, Some(p));
            Ok(())
        }
        None => Err("No call is in progress".into()),
    }
}

fn start_call(
    app: &tauri::AppHandle,
    peer: &str,
    stage: &'static str,
    make: impl FnOnce() -> Arc<remotesync_desktop::call::Control>,
) -> Res<()> {
    let mut call = CALL.lock().unwrap_or_else(|e| e.into_inner());
    if call.as_ref().is_some_and(|c| !c.is_over()) {
        return Err("A call is in progress. Hang up first.".into());
    }
    // The state first: the call's first news may come before `make` returns.
    update_call_state(app, |state| {
        *state = Some(CallState {
            peer: peer.to_string(),
            stage,
            since: None,
            muted: false,
            peer_sound: Default::default(),
            devices: None,
            sharing: false,
            controlled: false,
            control_requested: false,
            camera: false,
            peer_video: false,
        });
    });
    let made = make();
    // Frames to the call window's channel, once it asks for them.
    made.set_video_sink(Some(Arc::new(|f| {
        let channel = VIDEO_SINK.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(channel) = channel {
            let _ = channel.send(tauri::ipc::InvokeResponseBody::Raw(video_message(&f)));
        }
    })));
    *call = Some(made);
    drop(call);
    call_window(app, Some(peer.to_string()));
    Ok(())
}

/// Where the call's video frames go: the call window's channel, once it
/// asks (see `call_video`).
static VIDEO_SINK: std::sync::Mutex<Option<tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>>> =
    std::sync::Mutex::new(None);

/// The call placed is a video call: the camera starts once it connects.
static WANT_CAMERA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A frame for the call window: a byte of flags (1: this side's own, 2: a
/// keyframe), the capture time in microseconds (8 bytes, little-endian),
/// then the frame (an Annex B access unit).
fn video_message(f: &remotesync_desktop::call::video::VideoFrame) -> Vec<u8> {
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

/// The incoming call that rings here (its ID), and its ringtone. (Only one rings at a time: others hear busy, or replace it.)
static RINGTONE: std::sync::Mutex<Option<(u64, remotesync_desktop::call::ring::Ring)>> =
    std::sync::Mutex::new(None);

/// Plays the ringtone for incoming call `id`, until it is answered,
/// declined or gone (or, should that not be heard of, for a little longer
/// than calls ring). A device that does not ring (Settings →
/// Notifications) gets no calls.
pub fn ring(id: u64) {
    use remotesync_desktop::call::ring::{Ring, Tune};
    let ringing = Ring::start(&remotesync_core::config::home_dir(), Tune::Ringtone);
    match ringing {
        Ok(r) => {
            *RINGTONE.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, r));
        }
        Err(e) => {
            log::warn!("call: the ringtone: {e:#}");
            return;
        }
    }
    std::thread::spawn(move || {
        std::thread::sleep(remotesync_desktop::call::RING_FOR + std::time::Duration::from_secs(5));
        stop_ringing(id);
    });
}

/// Incoming call `id` rings no longer. (Closing the speakers is not waited
/// for.)
pub fn stop_ringing(id: u64) {
    let mut ringing = RINGTONE.lock().unwrap_or_else(|e| e.into_inner());
    if ringing.as_ref().is_some_and(|(r, _)| *r == id) {
        *ringing = None;
    }
}

/// Calls `devices` (IDs: a person's online devices, which all ring; the
/// first to answer takes the call), shown as `name`: this app plays the call
/// (it runs in the user's session, with the microphone and speakers).
/// `video`: a video call (the camera starts once connected).
#[tauri::command]
pub fn call_place(
    app: tauri::AppHandle,
    devices: Vec<String>,
    name: String,
    video: Option<bool>,
) -> Res<()> {
    let home = remotesync_core::config::home_dir();
    WANT_CAMERA.store(video.unwrap_or(false), std::sync::atomic::Ordering::Relaxed);
    let events = call_events(app.clone(), name.clone());
    start_call(&app, &name, "calling", || {
        remotesync_desktop::call::place(&home, &devices, events)
    })
}

/// Answers incoming call `id`, from `from`.
#[tauri::command]
pub fn call_answer(app: tauri::AppHandle, id: u64, from: String) -> Res<()> {
    stop_ringing(id);
    WANT_CAMERA.store(false, std::sync::atomic::Ordering::Relaxed);
    let home = remotesync_core::config::home_dir();
    let events = call_events(app.clone(), from.clone());
    start_call(&app, &from, "connecting", || {
        remotesync_desktop::call::answer(&home, id, events)
    })
}

#[tauri::command]
pub fn call_decline(id: u64) -> Res<()> {
    stop_ringing(id);
    remotesync_desktop::call::decline(&remotesync_core::config::home_dir(), id)
        .map_err(|e| format!("{e:#}"))
}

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
    fn new(why: String) -> CameraFailed {
        CameraFailed {
            why,
            declined: remotesync_desktop::call::camera_declined(),
        }
    }
}

/// The camera's test, which stops with this.
struct CameraTest(remotesync_desktop::call::video::Sending);

impl Drop for CameraTest {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The camera's test (Settings → Calls), while it runs, and its number.
static CAMERA_TEST: std::sync::Mutex<(u64, Option<CameraTest>)> = std::sync::Mutex::new((0, None));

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

#[tauri::command]
pub fn call_mute(app: tauri::AppHandle, muted: bool) -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.set_muted(muted);
    }
    update_call_state(&app, |state| {
        if let Some(s) = state.as_mut() {
            s.muted = muted;
        }
    });
    Ok(())
}

/// Shares a screen or a window with the call's other device: the system's
/// picker first. Async: it opens the sharing control, and on Windows a
/// window built while a synchronous command holds the main thread never
/// opens, and the app's window stops responding.
#[tauri::command]
pub async fn call_share() -> Res<()> {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => c
            .share(&remotesync_core::config::home_dir())
            .map_err(|e| format!("{e:#}")),
        None => Err("No call is in progress".into()),
    }
}

/// Answers the other device's request to control the shared screen.
#[tauri::command]
pub fn call_answer_control(app: tauri::AppHandle, allow: bool) -> Res<()> {
    update_call_state(&app, |state| {
        if let Some(s) = state.as_mut() {
            s.control_requested = false;
        }
    });
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => c.answer_control(allow).map_err(|e| format!("{e:#}")),
        None => Err("No call is in progress".into()),
    }
}

/// Takes control of the shared screen back.
#[tauri::command]
pub fn call_take_back() -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.take_back_control();
    }
    Ok(())
}

#[tauri::command]
pub fn call_stop_sharing() -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.stop_sharing();
    }
    Ok(())
}

#[tauri::command]
pub fn call_hang_up() -> Res<()> {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(c) = call {
        c.hang_up();
    }
    Ok(())
}
