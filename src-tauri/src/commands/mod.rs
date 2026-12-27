//! Commands the frontend invokes: the engine's (see `remotesync_core::api`),
//! run on this app's node or by the user's daemon, and the app's own
//! (windows, pickers, opening files, updates). Errors come back as one
//! plain sentence for the UI.

// `#[tauri::command]` expands async commands with `unreachable!()`; none is
// written here.
#![allow(clippy::unreachable)]

mod call;
mod files;
mod system;
mod viewer;

use remotesync_core::api::{self, Res, client::Remote};
use remotesync_core::node::Node;
use serde_json::Value;
use std::sync::Arc;
use tauri::State;

pub use call::*;
pub use files::*;
pub use system::*;
pub use viewer::*;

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

/// Opens the pending sign-in link again (e.g. the browser tab was closed).
#[tauri::command]
pub async fn account_open_sign_in(state: State<'_, AppState>) -> Res<()> {
    let url = state
        .engine
        .text("account_sign_in_url", Value::Null)
        .await?;
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

/// The frontend calls this once its event listeners are set up; queued UI
/// events (e.g. a context-menu Send that started the app) are delivered
/// from then on, so none are lost while the page loads.
#[tauri::command]
pub async fn ui_ready(state: State<'_, AppState>) -> Res<()> {
    log::info!("frontend ready");
    state
        .ready
        .store(true, std::sync::atomic::Ordering::Relaxed);
    state.engine.call("refresh", Value::Null).await.map(|_| ())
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
    // Desk IDs are of letters, digits and dashes (see desktop/kvm/layout/).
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
