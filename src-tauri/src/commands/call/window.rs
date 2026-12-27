//! The windows of a call: its own, and the sharing control.

use remotesync_core::api::Res;

use super::CALL_STATE;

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
pub(super) fn share_control(app: &tauri::AppHandle, open: bool) {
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
pub(super) fn call_window(app: &tauri::AppHandle, peer: Option<String>) {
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
