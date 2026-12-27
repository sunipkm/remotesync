//! RemoteSync in the system: at login, as a service, at the login screen,
//! the command line, and updates.

use remotesync_core::api::Res;
use remotesync_core::integration;
use serde_json::Value;
use tauri::State;

use super::{AppState, Engine};

#[tauri::command]
pub fn set_integration(install: bool) -> Res<String> {
    let r = if install {
        integration::install()
    } else {
        integration::uninstall()
    };
    r.map_err(|e| format!("{e:#}"))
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
