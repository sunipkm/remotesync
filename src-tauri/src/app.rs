//! The desktop app: window, tray, events to the frontend, notifications.

use remotesync_core::Locked;
use remotesync_core::api::client::Remote;
use remotesync_core::api::events::{self, Update};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_core::api::dto::NotificationsDto;
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::notifications::{Kind, Shown};
use remotesync_core::notify::{self, Action};
use serde::Serialize;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent, Wry};

use crate::commands::{self, AppState, Engine};
use crate::media;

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
            build_tray(app.handle())?;
            // The window starts hidden (tauri.conf.json): shown now unless
            // started at login (`--background`, or macOS's login-item
            // launch), which keeps RemoteSync in the tray.
            let at_login = remotesync_core::autostart::launched_at_login();
            if at_login {
                log::info!("started at login: staying in the tray");
            }
            if !remotesync_core::cli::started_in_background() && !at_login {
                show_window(app.handle());
            } else {
                set_in_dock(app.handle(), false);
            }
            // Native notifications: registered on the main thread.
            if let Some(permission) = notify::init(&setup_node) {
                drive_on_main_thread(app.handle().clone(), permission);
            }
            crate::update::spawn_checks(app.handle().clone());
            check_service(&setup_node);
            // The command line's pages and completions follow the app.
            std::thread::spawn(remotesync_core::cli_tool::refresh);
            start_pump(
                app.handle().clone(),
                setup_node.clone(),
                remote.clone(),
                dirty.clone(),
                ready.clone(),
            );
            // Dev-only: REMOTESYNC_OPEN_CHAT=<device id> opens that chat at start.
            #[cfg(debug_assertions)]
            if let Ok(peer) = std::env::var("REMOTESYNC_OPEN_CHAT") {
                setup_node.push_ui_event(UiEvent::OpenChat(peer));
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && window.label() == "main"
                && window_node.config.locked().close_to_tray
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
        })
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

/// Whether a window other than `label` is showing.
fn other_window_open(app: &AppHandle, label: &str) -> bool {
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
fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false))
}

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
fn update_tray(app: &AppHandle, state: &serde_json::Value) {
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

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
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
            tauri::image::Image::from_bytes(include_bytes!("../icons/tray-template.png"))?;
        tray = tray.icon_templated(template);
    }
    #[cfg(not(target_os = "macos"))]
    {
        tray = tray.icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/tray.png"
        ))?);
    }
    tray.build(app)?;
    Ok(())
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

/// Something to tell the user in the window (a pop-up with actions).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Notice {
    /// "newDevice" (with the device's `key`, to remove it) | "collaborator"
    kind: &'static str,
    title: String,
    body: String,
    key: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ChatEvent {
    peer: String,
    name: String,
    preview: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Navigate {
    view: &'static str,
    peer: Option<String>,
}

/// What the daemon announced, for the app to tell the user.
enum Todo {
    Chat {
        peer: String,
        name: String,
        preview: String,
        /// Its conversation, and whether it is the own devices'.
        convo: String,
        own: bool,
    },
    Prompt {
        title: String,
        body: String,
    },
}

/// Pushes state to the frontend (on change, and continuously while
/// transfers run so progress and rates move), and turns UI events into
/// window actions, frontend events or OS notifications. With `remote`,
/// state and events come from the daemon (see [`follow`]); the node's own
/// UI events (a notification clicked, a second launch) still come here.
fn start_pump(
    app: AppHandle,
    node: Arc<Node>,
    remote: Option<Remote>,
    dirty: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
) {
    let pending: Arc<Mutex<Vec<Todo>>> = Default::default();
    let local = remote.is_none();
    if let Some(r) = remote {
        let (app, node, pending) = (app.clone(), node.clone(), pending.clone());
        let started = std::thread::Builder::new()
            .name("ui-follow".into())
            .spawn(move || follow(&app, &node, &r, &pending));
        if let Err(e) = started {
            log::error!("couldn't follow RemoteSync: {e}");
        }
    }
    let started = std::thread::Builder::new()
        .name("ui-pump".into())
        .spawn(move || {
            let mut seen_prompts: HashSet<u64> = HashSet::new();
            let mut tick: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                tick += 1;
                if local {
                    let busy = node.transfers.locked().iter().any(|t| !t.is_finished());
                    if dirty.swap(false, Ordering::Relaxed) || (busy && tick.is_multiple_of(2)) {
                        match serde_json::to_value(remotesync_core::api::dto::snapshot(&node)) {
                            Ok(state) => {
                                update_tray(&app, &state);
                                let _ = app.emit("state", state);
                            }
                            Err(e) => log::warn!("the state: {e}"),
                        }
                    }
                }
                if !ready.load(Ordering::Relaxed) {
                    continue;
                }
                let events: Vec<UiEvent> = std::mem::take(&mut *node.ui_events.locked());
                for ev in events {
                    handle_ui_event(&app, &node, ev);
                }
                let todos: Vec<Todo> = std::mem::take(&mut *pending.locked());
                for t in todos {
                    match t {
                        t @ Todo::Chat { .. } => chat_arrived(&app, &node, t),
                        Todo::Prompt { title, body } => prompt_arrived(&app, &node, &title, &body),
                    }
                }
                if local {
                    announce_prompts(&app, &node, &mut seen_prompts);
                }
            }
        });
    // The window then doesn't update; the node itself keeps working.
    if let Err(e) = started {
        log::error!("couldn't start the UI update thread: {e}");
    }
}

/// Follows the daemon: its state to the frontend, its events to the pump.
/// If it goes away, waits for it to come back.
fn follow(app: &AppHandle, node: &Arc<Node>, remote: &Remote, pending: &Mutex<Vec<Todo>>) {
    loop {
        let mut first = true;
        let r = remote.subscribe(|u| match u {
            Update::State { state } => {
                if std::mem::take(&mut first) {
                    log::info!("following RemoteSync (the daemon)");
                    // Its keyboard and mouse sharing works in this session.
                    if cfg!(target_os = "linux") {
                        let env = remotesync_core::desktop::current();
                        let r = remote.call("desktop_session", serde_json::json!({ "env": env }));
                        if let Err(e) = r {
                            log::warn!("handing the desktop session to the daemon: {e}");
                        }
                    }
                }
                // The notification settings, decided here.
                if let Some(n) = state
                    .pointer("/settings/notifications")
                    .and_then(|v| serde_json::from_value::<NotificationsDto>(v.clone()).ok())
                {
                    n.apply(&mut node.config.locked().notifications);
                }
                if let Some(m) = state
                    .pointer("/muted")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                {
                    node.config.locked().notifications.muted = m;
                }
                // The window's own setting, kept here for closing.
                if let Some(b) = state
                    .pointer("/settings/closeToTray")
                    .and_then(serde_json::Value::as_bool)
                {
                    node.config.locked().close_to_tray = b;
                }
                update_tray(app, &state);
                let _ = app.emit("state", state);
            }
            Update::Event { event } => node.push_ui_event(event),
            Update::Chat {
                peer,
                name,
                preview,
                convo,
                own,
            } => pending.locked().push(Todo::Chat {
                peer,
                name,
                preview,
                convo,
                own,
            }),
            Update::Prompt { title, body, .. } => {
                pending.locked().push(Todo::Prompt { title, body })
            }
        });
        match r {
            Ok(()) => log::warn!("RemoteSync (the daemon) went away; waiting for it"),
            Err(e) => log::debug!("RemoteSync (the daemon): {e}"),
        }
        // Gone for good (stopped by hand, or the service turned off): run
        // RemoteSync here again. A service comes back by itself.
        let mut gone = 0;
        while remotesync_core::api::client::running(&node.home).as_deref() != Some("daemon") {
            gone += 1;
            if gone >= 4 && !remotesync_core::enroll::state().enabled {
                log::info!("RemoteSync's daemon stopped: running it in the app again");
                crate::update::restart(app, node);
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

fn alert(
    app: &AppHandle,
    node: &Node,
    title: &str,
    body: &str,
    action: Action,
    thread: Option<&str>,
) {
    if notify::available() {
        notify::send(node, title, body, action, thread);
    } else if let Some(w) = app.get_webview_window("main") {
        let _ = w.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
}

fn handle_ui_event(app: &AppHandle, node: &Arc<Node>, ev: UiEvent) {
    log::debug!("ui event: {ev:?}");
    match ev {
        UiEvent::Show => show_window(app),
        UiEvent::Send(paths) => {
            show_window(app);
            let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            let _ = app.emit("send-files", paths);
        }
        UiEvent::Chat(peer) => {
            let (name, preview) = events::chat_text(node, &peer);
            let (convo, own) = node.config.locked().convo_of(&peer);
            chat_arrived(
                app,
                node,
                Todo::Chat {
                    peer,
                    name,
                    preview,
                    convo,
                    own,
                },
            );
        }
        UiEvent::OpenChat(peer) => {
            show_window(app);
            let _ = app.emit(
                "navigate",
                Navigate {
                    view: "chat",
                    peer: Some(peer),
                },
            );
        }
        UiEvent::OpenUrl(url) => {
            // Only the account server's sign-in pages.
            if (url.starts_with("https://") || url.starts_with("http://"))
                && let Err(e) = tauri_plugin_opener::open_url(&url, None::<&str>)
            {
                node.log(format!(
                    "Could not open the browser ({e}). Open {url} manually."
                ));
            }
        }
        // The window stays as it is, unless there's nothing to show.
        UiEvent::Reveal(place) => {
            if let Err(e) = commands::reveal(&place) {
                node.log(format!("Could not show {}: {e}", place.display()));
                handle_ui_event(app, node, UiEvent::OpenTransfers);
            }
        }
        UiEvent::OpenTransfers => {
            show_window(app);
            let _ = app.emit(
                "navigate",
                Navigate {
                    view: "transfers",
                    peer: None,
                },
            );
        }
        UiEvent::DeviceWaiting { key, name } => {
            let title = "A device requests to join your account".to_string();
            let body = format!(
                "\"{name}\" signed in with a GitHub code or token. Approve it only if it is yours."
            );
            announce(
                app,
                node,
                Kind::Security,
                Notice {
                    kind: "deviceWaiting",
                    title: title.clone(),
                    body: body.clone(),
                    key: Some(key),
                },
            );
        }
        UiEvent::NewDevice { key, name } => {
            let title = "New device on your account".to_string();
            let body = format!("\"{name}\" signed in. If it is not yours, remove it.");
            announce(
                app,
                node,
                Kind::Security,
                Notice {
                    kind: "newDevice",
                    title: title.clone(),
                    body: body.clone(),
                    key: Some(key),
                },
            );
        }
        UiEvent::CollaboratorRequest(login) => {
            let title = format!("@{login} asks to collaborate");
            let body = "Accept or decline under People.".to_string();
            announce(
                app,
                node,
                Kind::CollaboratorRequest,
                Notice {
                    kind: "collaborator",
                    title: title.clone(),
                    body: body.clone(),
                    key: None,
                },
            );
        }
        UiEvent::InviteRequest { org, from, invitee } => {
            let title = format!("@{from} asks to invite {invitee} to {org}");
            let body = "Approve or decline under People.".to_string();
            announce(
                app,
                node,
                Kind::InvitationToApprove,
                Notice {
                    kind: "inviteRequest",
                    title: title.clone(),
                    body: body.clone(),
                    key: None,
                },
            );
        }
        UiEvent::IncomingCall { id, from } => {
            let title = format!("{from} is calling");
            let body = String::new();
            let _ = app.emit(
                "notice",
                Notice {
                    kind: "call",
                    title: title.clone(),
                    body: from.clone(),
                    // The call's ID, to answer it.
                    key: Some(id.to_string()),
                },
            );
            alert(app, node, &title, &body, Action::Show, None);
            commands::ring(id);
        }
        UiEvent::CallGone { id } => {
            commands::stop_ringing(id);
            let _ = app.emit("call-gone", id);
        }
        UiEvent::IncomingShare { id, from } => {
            if let Err(e) = commands::view_share(id, &from) {
                log::warn!("share from {from}: {e}");
            }
        }
        UiEvent::IncomingVideo { id, from } => {
            // Taken off the event loop: taking a stream waits on the node.
            std::thread::spawn(move || commands::take_video(id, &from));
        }
        UiEvent::InviteDecided(what) => {
            announce(
                app,
                node,
                Kind::InvitationDecided,
                Notice {
                    kind: "inviteDecided",
                    title: what.clone(),
                    body: String::new(),
                    key: None,
                },
            );
        }
        UiEvent::HandOver => {
            if remotesync_core::enroll::state().enabled {
                log::info!("RemoteSync's service is starting: handing over to it");
                crate::update::restart(app, node);
            }
        }
        UiEvent::TransferFinished { title, body, place } => {
            // In front, the Transfers view and its badge say it all.
            if shown(app, node, &Kind::TransferFinished).system {
                let action = place.map_or(Action::Transfers, Action::Reveal);
                alert(app, node, &title, &body, action, None);
            }
        }
    }
}

/// How `kind` alerts now (`notifications.rs`).
fn shown(app: &AppHandle, node: &Node, kind: &Kind) -> Shown {
    node.config
        .locked()
        .notifications
        .shown(kind, in_front(app), remotesync_core::chat::now_ms())
}

/// A notice: its in-app pop-up and its system notification, as the
/// notification settings say.
fn announce(app: &AppHandle, node: &Node, kind: Kind, notice: Notice) {
    let shown = shown(app, node, &kind);
    if shown.system {
        alert(app, node, &notice.title, &notice.body, Action::Show, None);
    }
    if shown.in_app {
        let _ = app.emit("notice", notice);
    }
}

fn chat_arrived(app: &AppHandle, node: &Node, chat: Todo) {
    let Todo::Chat {
        peer,
        name,
        preview,
        convo,
        own,
    } = chat
    else {
        return;
    };
    let kind = Kind::Message { convo: &convo, own };
    let shown = shown(app, node, &kind);
    let preview = if node.config.locked().notifications.show_text {
        preview
    } else {
        "New message".to_string()
    };
    if shown.system {
        alert(
            app,
            node,
            &name,
            &preview,
            Action::Chat(peer.clone()),
            Some(&peer),
        );
    }
    if shown.in_app && in_front(app) {
        // The frontend shows a pop-up unless that chat is open.
        let _ = app.emit(
            "chat-message",
            ChatEvent {
                peer,
                name,
                preview,
            },
        );
    }
}

/// An incoming offer needs an answer within two minutes:
/// notify when the window isn't in front (or pop it if the OS can't).
fn prompt_arrived(app: &AppHandle, node: &Node, title: &str, body: &str) {
    if !shown(app, node, &Kind::Offer).system {
        return; // in front, the dialog itself shows
    }
    if notify::available() {
        notify::send(node, title, body, Action::Show, None);
    } else {
        show_window(app);
    }
}

/// The prompts that appeared on this app's own node.
fn announce_prompts(app: &AppHandle, node: &Node, seen: &mut HashSet<u64>) {
    let prompts: Vec<_> = node
        .prompts
        .locked()
        .iter()
        .map(|p| (p.id, p.kind.clone()))
        .collect();
    seen.retain(|id| prompts.iter().any(|(p, _)| p == id));
    for (id, kind) in prompts {
        if seen.insert(id) {
            let (title, body) = events::prompt_text(&kind);
            prompt_arrived(app, node, &title, &body);
        }
    }
}

#[cfg(test)]
mod tray_tests {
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
