//! The tray icon and its menu.

use crate::commands::AppState;
use remotesync_core::Locked;
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use super::show_window;

/// A desk as the tray offers it.
#[derive(Debug, Clone, PartialEq)]
struct TrayDesk {
    id: String,
    /// Its name, or (unnamed) its devices' names.
    label: String,
    active: bool,
}

/// The desks to offer in the tray, from a state snapshot as the frontend
/// gets it: those available now, while keyboard and mouse sharing works
/// here.
fn tray_desks(state: &serde_json::Value) -> Vec<TrayDesk> {
    if state
        .pointer("/keyboardMouse/status/unavailable")
        .is_some_and(|u| !u.is_null())
    {
        return Vec::new();
    }
    let names: HashMap<&str, &str> = state
        .pointer("/peers")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p.get("id")?.as_str()?, p.get("name")?.as_str()?)))
        .collect();
    state
        .pointer("/keyboardMouse/desks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|d| d.get("available").and_then(serde_json::Value::as_bool) == Some(true))
        .filter_map(|d| {
            let id = d.get("id")?.as_str()?.to_string();
            let name = d
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let label = if name.is_empty() {
                d.get("devices")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .map(|id| names.get(id).copied().unwrap_or(id))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                name.to_string()
            };
            let active = d.get("active").and_then(serde_json::Value::as_bool) == Some(true);
            Some(TrayDesk { id, label, active })
        })
        .collect()
}

/// Whether a desk is in use, available (listed in the tray) or not: the
/// tray offers to disconnect from it.
fn desk_in_use(state: &serde_json::Value) -> bool {
    state
        .pointer("/keyboardMouse/desks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .any(|d| d.get("active").and_then(serde_json::Value::as_bool) == Some(true))
}

/// What the tray menu offers now: the desks, and whether one is in use
/// (None: rebuild at the next state).
static TRAY_DESKS: Mutex<Option<(Vec<TrayDesk>, bool)>> = Mutex::new(None);

/// Rebuilds the tray menu when the desks it offers change.
pub(super) fn update_tray(app: &AppHandle, state: &serde_json::Value) {
    let now = (tray_desks(state), desk_in_use(state));
    {
        let mut last = TRAY_DESKS.locked();
        if last.as_ref() == Some(&now) {
            return;
        }
        *last = Some(now.clone());
    }
    let (desks, in_use) = now;
    let Some(tray) = app.tray_by_id("main") else {
        return;
    };
    match tray_menu(app, &desks, in_use) {
        Ok(menu) => {
            if let Err(e) = tray.set_menu(Some(menu)) {
                log::warn!("tray menu: {e}");
            }
        }
        Err(e) => log::warn!("tray menu: {e}"),
    }
}

/// The tray menu, with a Desks submenu when any desk is available or in use.
fn tray_menu(app: &AppHandle, desks: &[TrayDesk], in_use: bool) -> tauri::Result<Menu<Wry>> {
    let show = MenuItem::with_id(app, "show", "Show RemoteSync", true, None::<&str>)?;
    let send = MenuItem::with_id(app, "send", "Send Files…", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit RemoteSync", true, None::<&str>)?;
    let items = desks
        .iter()
        .map(|d| {
            CheckMenuItem::with_id(
                app,
                format!("desk:{}", d.id),
                &d.label,
                true,
                d.active,
                None::<&str>,
            )
        })
        .collect::<tauri::Result<Vec<_>>>()?;
    let mut refs: Vec<&dyn IsMenuItem<Wry>> =
        items.iter().map(|i| i as &dyn IsMenuItem<Wry>).collect();
    let line = PredefinedMenuItem::separator(app)?;
    let disconnect = MenuItem::with_id(app, "disconnect-desks", "Disconnect", true, None::<&str>)?;
    if in_use {
        if !refs.is_empty() {
            refs.push(&line);
        }
        refs.push(&disconnect);
    }
    let submenu = if refs.is_empty() {
        None
    } else {
        Some(Submenu::with_items(app, "Desks", true, &refs)?)
    };
    let mut all: Vec<&dyn IsMenuItem<Wry>> = vec![&show, &send];
    if let Some(m) = &submenu {
        all.push(m);
    }
    all.push(&separator);
    all.push(&quit);
    Menu::with_items(app, &all)
}

/// Calls `method` (about desks), from the tray, through the engine (the
/// app's own or the daemon's).
fn desk_call_from_tray(app: &AppHandle, method: &'static str, args: serde_json::Value) {
    // The menu is rebuilt at the next state, with the right one checked
    // (a check item checks itself when clicked).
    *TRAY_DESKS.locked() = None;
    let engine = app.state::<AppState>().engine.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = engine.call(method, args).await {
            log::warn!("{method} from the tray: {e}");
        }
    });
}

pub(super) fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = tray_menu(app, &[], false)?;
    let mut tray = TrayIconBuilder::with_id("main")
        .menu(&menu)
        .tooltip("RemoteSync")
        // macOS: a click on a menu bar icon opens its menu. Windows/Linux:
        // a click opens the app (handled below), right-click the menu.
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_window(app),
            "send" => {
                show_window(app);
                let _ = app.emit("pick-and-send", ());
            }
            "quit" => app.exit(0),
            "disconnect-desks" => {
                desk_call_from_tray(app, "disconnect_desks", serde_json::json!({}));
            }
            id => {
                if let Some(desk) = id.strip_prefix("desk:") {
                    desk_call_from_tray(app, "use_desk", serde_json::json!({ "id": desk }));
                }
            }
        })
        .on_tray_icon_event(|tray, event| {
            if cfg!(target_os = "macos") {
                return;
            }
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });
    // macOS menu bar icons are template images: a black shape that macOS
    // tints to match the bar (light, dark, highlighted). Elsewhere a tile
    // filling the tray's square (scripts/icons.mjs).
    #[cfg(target_os = "macos")]
    {
        let template =
            tauri::image::Image::from_bytes(include_bytes!("../../icons/tray-template.png"))?;
        tray = tray.icon_templated(template);
    }
    #[cfg(not(target_os = "macos"))]
    {
        tray = tray.icon(tauri::image::Image::from_bytes(include_bytes!(
            "../../icons/tray.png"
        ))?);
    }
    tray.build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_offers_the_desks_available_now() {
        let state = serde_json::json!({
            "peers": [{ "id": "mac", "name": "laptop" }, { "id": "pc", "name": "dragonfly" }],
            "keyboardMouse": {
                "status": { "unavailable": null },
                "desks": [
                    { "id": "a", "name": "Laptop Left", "devices": ["mac"], "active": true, "available": true },
                    { "id": "b", "name": "", "devices": ["mac", "pc"], "active": false, "available": true },
                    { "id": "c", "name": "Work", "devices": ["x"], "active": false, "available": false },
                ],
            },
        });
        assert_eq!(
            tray_desks(&state),
            vec![
                TrayDesk {
                    id: "a".into(),
                    label: "Laptop Left".into(),
                    active: true
                },
                TrayDesk {
                    id: "b".into(),
                    label: "laptop, dragonfly".into(),
                    active: false
                },
            ]
        );
        // One in use: disconnecting is offered, listed or not.
        assert!(desk_in_use(&state));
        let mut none = state.clone();
        none["keyboardMouse"]["desks"][0]["active"] = false.into();
        assert!(!desk_in_use(&none));
        // Sharing unavailable here: none.
        let mut off = state.clone();
        off["keyboardMouse"]["status"]["unavailable"] = "Wayland".into();
        assert!(tray_desks(&off).is_empty());
        assert!(tray_desks(&serde_json::json!({})).is_empty());
    }
}
