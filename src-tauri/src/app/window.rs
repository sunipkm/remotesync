//! The main window, and whether RemoteSync is in the Dock.

use tauri::{AppHandle, Manager};

/// Whether a window other than `label` is showing.
pub(super) fn other_window_open(app: &AppHandle, label: &str) -> bool {
    app.webview_windows()
        .iter()
        .any(|(l, w)| l != label && w.is_visible().unwrap_or(false))
}

/// macOS: in the Dock (and Cmd+Tab) while a window is open; with none,
/// RemoteSync keeps running in the menu bar alone.
pub(crate) fn set_in_dock(app: &AppHandle, show: bool) {
    #[cfg(target_os = "macos")]
    {
        let policy = if show {
            tauri::ActivationPolicy::Regular
        } else {
            tauri::ActivationPolicy::Accessory
        };
        let _ = app.set_activation_policy(policy);
        // Back in the Dock, macOS shows the bundle's icon: the accent's again.
        if show {
            crate::appicon::restore_dock_icon(app);
        }
    }
    let _ = (app, show);
}

pub fn show_window(app: &AppHandle) {
    set_in_dock(app, true);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Whether the window is visible and focused: then the frontend's own
/// pop-ups are enough, otherwise notifications go through the OS.
pub(super) fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false))
}
