//! The desktop app: window, tray, events to the frontend, notifications.

mod events;
mod notices;
mod pump;
mod tray;
mod window;

use crate::commands::{self, AppState, Engine};
use crate::media;
use remotesync_core::Locked;
use remotesync_core::api::client::Remote;
use remotesync_core::node::Node;
use remotesync_core::notify;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager, WindowEvent};

use pump::start_pump;
use tray::build_tray;
use window::other_window_open;

pub(crate) use window::{set_in_dock, show_window};

/// Runs the app on `node`, or with `remote` as a window onto the user's
/// daemon (`node` is then the app's own, not started).
pub fn run(node: Arc<Node>, remote: Option<Remote>) -> anyhow::Result<()> {
    #[cfg(all(unix, not(target_os = "macos")))]
    remotesync_core::integration::spawn_desktop_registration();

    let ready = Arc::new(AtomicBool::new(false));
    let dirty = Arc::new(AtomicBool::new(true));
    {
        let dirty = dirty.clone();
        node.set_notifier(move |_| dirty.store(true, Ordering::Relaxed));
    }
    let engine = match &remote {
        Some(r) => Engine::Remote(r.clone()),
        None => Engine::Local(node.clone()),
    };
    let media_engine = engine.clone();
    let setup_node = node.clone();
    let window_node = node.clone();
    let exit_node = node.clone();
    let local = remote.is_none();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // The window opens where it was, at the size it was (or maximized).
        // Not its visibility: RemoteSync decides that (tray, --background).
        // A position that's off every screen now falls back to centered.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        - tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .manage(crate::update::Updates::new(
            crate::update::VERSION.to_string(),
        ))
        .manage(AppState {
            node: node.clone(),
            engine: engine.clone(),
            ready: ready.clone(),
        })
        .invoke_handler(tauri::generate_handler![
            commands::engine,
            commands::ui_ready,
            commands::call_place,
            commands::call_answer,
            commands::call_decline,
            commands::call_mute,
            commands::call_devices,
            commands::call_test_microphone,
            commands::call_stop_test,
            commands::call_test_camera,
            commands::call_stop_camera_test,
            commands::call_camera_settings,
            commands::call_hang_up,
            commands::call_share,
            commands::call_stop_sharing,
            commands::call_answer_control,
            commands::call_take_back,
            commands::call_state,
            commands::call_show,
            commands::call_video,
            commands::call_keyframes,
            commands::call_camera,
            commands::paths_info,
            commands::account_open_sign_in,
            commands::pick_items,
            commands::list_local,
            commands::show_transfer,
            commands::set_autostart,
            commands::chat_open_file,
            commands::chat_reveal_file,
            commands::set_integration,
            commands::update_state,
            commands::update_check,
            commands::update_install,
            commands::set_app_icons,
            commands::open_arrange_window,
            commands::service_state,
            commands::set_service,
            commands::login_screen_state,
            commands::set_login_screen,
            commands::update_service,
            commands::cli_tool_state,
            commands::set_cli_tool,
            commands::view_screen,
            commands::viewing,
        ])
        .register_asynchronous_uri_scheme_protocol("fsmedia", move |_ctx, req, responder| {
            let engine = media_engine.clone();
            // Off the main thread: files can be large.
            std::thread::spawn(move || responder.respond(media::handle(&engine, &req)));
        })
        .setup(move |app| {
            setup(
                app.handle(),
                &setup_node,
                remote.clone(),
                dirty.clone(),
                ready.clone(),
            )?;
            Ok(())
        })
        .on_window_event(move |window, event| window_event(window, event, &window_node))
        .build(tauri::generate_context!())?;

    app.run(move |app, event| {
        // Every way of quitting (tray, Cmd+Q, logout) ends here: say
        // goodbye on the network so peers show this device offline now.
        if let tauri::RunEvent::Exit = event
            && local
        {
            remotesync_core::discovery::shutdown(&exit_node);
        }
        // macOS: clicking the Dock icon while the window is hidden.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_window(app);
        }
        let _ = (app, event);
    });
    Ok(())
}

/// The app as it starts: its tray, its window (if shown), notifications,
/// and the threads that keep it up to date.
fn setup(
    app: &AppHandle,
    node: &Arc<Node>,
    remote: Option<Remote>,
    dirty: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
) -> tauri::Result<()> {
    build_tray(app)?;
    // The window starts hidden (tauri.conf.json): shown now unless
    // started at login (`--background`, or macOS's login-item
    // launch), which keeps RemoteSync in the tray.
    let at_login = remotesync_core::autostart::launched_at_login();
    if at_login {
        log::info!("started at login: staying in the tray");
    }
    if !remotesync_core::cli::started_in_background() && !at_login {
        show_window(app);
    } else {
        set_in_dock(app, false);
    }
    // Native notifications: registered on the main thread.
    if let Some(permission) = notify::init(node) {
        drive_on_main_thread(app.clone(), permission);
    }
    crate::update::spawn_checks(app.clone());
    check_service(node);
    // The command line's pages and completions follow the app.
    std::thread::spawn(remotesync_core::cli_tool::refresh);
    start_pump(app.clone(), node.clone(), remote, dirty, ready);
    // Dev-only: REMOTESYNC_OPEN_CHAT=<device id> opens that chat at start.
    #[cfg(debug_assertions)]
    if let Ok(peer) = std::env::var("REMOTESYNC_OPEN_CHAT") {
        node.push_ui_event(remotesync_core::node::UiEvent::OpenChat(peer));
    }
    Ok(())
}

/// Closing a window: the main one stays in the tray if that is set.
fn window_event(window: &tauri::Window, event: &WindowEvent, node: &Node) {
    if let WindowEvent::CloseRequested { api, .. } = event
        && window.label() == "main"
        && node.config.locked().close_to_tray
    {
        // Keep running (and receiving) in the tray.
        api.prevent_close();
        let _ = window.hide();
        if !other_window_open(window.app_handle(), "main") {
            set_in_dock(window.app_handle(), false);
        }
    }
    // Closing the call window hangs up (as in other call programs).
    if let WindowEvent::CloseRequested { .. } = event
        && window.label() == "call"
    {
        let _ = commands::call_hang_up();
    }
    if let WindowEvent::Destroyed = event
        && window.label() != "main"
        && !other_window_open(window.app_handle(), window.label())
    {
        set_in_dock(window.app_handle(), false);
    }
}

/// The first run of a new build (just updated): if RemoteSync's service
/// runs an older one (Windows: its own copy of the program), ask for an
/// administrator to bring it up to date. Otherwise Settings offers it.
fn check_service(node: &Node) {
    let file = node.home.join("app-build");
    let build = remotesync_core::cli::build();
    if std::fs::read_to_string(&file).is_ok_and(|b| b.trim() == build) {
        return;
    }
    let _ = std::fs::write(&file, build);
    let started = std::thread::Builder::new()
        .name("service-check".into())
        .spawn(|| {
            if !remotesync_core::enroll::state().stale {
                return;
            }
            log::info!("RemoteSync's service runs an older build: updating it");
            match remotesync_core::enroll::update() {
                Ok(done) => log::info!("{done}"),
                Err(e) => log::warn!("updating RemoteSync's service: {e:#}"),
            }
        });
    if let Err(e) = started {
        log::warn!("couldn't check RemoteSync's service: {e}");
    }
}

/// The macOS permission request must be polled from the main thread; poll
/// it there every 200 ms until the user answers.
fn drive_on_main_thread(
    app: AppHandle,
    fut: std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
) {
    let slot = Arc::new(Mutex::new(Some(fut)));
    std::thread::spawn(move || {
        while slot.locked().is_some() {
            let s = slot.clone();
            let _ = app.run_on_main_thread(move || {
                let mut g = s.locked();
                if let Some(f) = g.as_mut()
                    && notify::poll_permission(f)
                {
                    *g = None;
                }
            });
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}
