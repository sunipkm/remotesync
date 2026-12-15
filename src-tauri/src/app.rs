//! The desktop app: window, tray, events to the frontend, notifications.

use remotesync_core::Locked;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_core::node::{Node, PromptKind, UiEvent};
use remotesync_core::notify::{self, Action};
use serde::Serialize;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};

use crate::commands::{self, AppState};
use crate::{dto, media};

pub fn run(node: Arc<Node>) -> anyhow::Result<()> {
    #[cfg(all(unix, not(target_os = "macos")))]
    remotesync_core::integration::spawn_desktop_registration();

    let ready = Arc::new(AtomicBool::new(false));
    let dirty = Arc::new(AtomicBool::new(true));
    {
        let dirty = dirty.clone();
        node.set_notifier(move |_| dirty.store(true, Ordering::Relaxed));
    }
    let media_node = node.clone();
    let setup_node = node.clone();
    let window_node = node.clone();
    let exit_node = node.clone();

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
            ready: ready.clone(),
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::account_sign_in,
            commands::account_sign_out,
            commands::account_open_sign_in,
            commands::account_remove,
            commands::account_rename,
            commands::account_invite,
            commands::account_answer,
            commands::account_uncontact,
            commands::account_block,
            commands::test_connection,
            commands::account_unblock,
            commands::account_create_key,
            commands::account_revoke_key,
            commands::account_clear_new_key,
            commands::chat_fetch_copy,
            commands::ui_ready,
            commands::paths_info,
            commands::send_files,
            commands::pull,
            commands::cancel_transfer,
            commands::resume_transfer,
            commands::discard_transfer,
            commands::clear_finished,
            commands::answer_prompt,
            commands::list_dir,
            commands::search,
            commands::chat_messages,
            commands::chat_send_text,
            commands::chat_send_files,
            commands::chat_retry,
            commands::chat_delete,
            commands::chat_delete_chat,
            commands::chat_delete_range,
            commands::chat_storage,
            commands::chat_accept_file,
            commands::chat_decline_file,
            commands::pick_items,
            commands::list_local,
            commands::sync_now,
            commands::show_transfer,
            commands::set_autostart,
            commands::chat_mark_read,
            commands::chat_open_file,
            commands::chat_reveal_file,
            commands::save_settings,
            commands::set_integration,
            commands::update_state,
            commands::update_check,
            commands::update_install,
            commands::set_app_icons,
            commands::place_screen,
            commands::set_keyboard_mouse,
            commands::set_tunnel_allow,
            commands::write_ssh_config,
            commands::request_input_access,
            commands::open_arrange_window,
        ])
        .register_asynchronous_uri_scheme_protocol("fsmedia", move |_ctx, req, responder| {
            let node = media_node.clone();
            // Off the main thread: files can be large.
            std::thread::spawn(move || responder.respond(media::handle(&node, &req)));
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
            }
            // Native notifications: registered on the main thread.
            if let Some(permission) = notify::init(&setup_node) {
                drive_on_main_thread(app.handle().clone(), permission);
            }
            crate::update::spawn_checks(app.handle().clone());
            start_pump(
                app.handle().clone(),
                setup_node.clone(),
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
            }
        })
        .build(tauri::generate_context!())?;

    app.run(move |app, event| {
        // Every way of quitting (tray, Cmd+Q, logout) ends here: say
        // goodbye on the network so peers show this device offline now.
        if let tauri::RunEvent::Exit = event {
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

pub fn show_window(app: &AppHandle) {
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

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, "show", "Show RemoteSync", true, None::<&str>)?,
            &MenuItem::with_id(app, "send", "Send Files…", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", "Quit RemoteSync", true, None::<&str>)?,
        ],
    )?;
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
            _ => {}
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

/// Pushes state to the frontend (on change, and continuously while
/// transfers run so progress and rates move), and turns core UI events
/// into window actions, frontend events or OS notifications.
fn start_pump(app: AppHandle, node: Arc<Node>, dirty: Arc<AtomicBool>, ready: Arc<AtomicBool>) {
    let started = std::thread::Builder::new()
        .name("ui-pump".into())
        .spawn(move || {
            let mut seen_prompts: HashSet<u64> = HashSet::new();
            let mut tick: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                tick += 1;
                let busy = node.transfers.locked().iter().any(|t| !t.is_finished());
                if dirty.swap(false, Ordering::Relaxed) || (busy && tick.is_multiple_of(2)) {
                    let _ = app.emit("state", dto::snapshot(&node));
                }
                if !ready.load(Ordering::Relaxed) {
                    continue;
                }
                let events: Vec<UiEvent> = std::mem::take(&mut *node.ui_events.locked());
                for ev in events {
                    handle_ui_event(&app, &node, ev);
                }
                announce_prompts(&app, &node, &mut seen_prompts);
            }
        });
    // The window then doesn't update; the node itself keeps working.
    if let Err(e) = started {
        log::error!("couldn't start the UI update thread: {e}");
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

fn handle_ui_event(app: &AppHandle, node: &Node, ev: UiEvent) {
    log::debug!("ui event: {ev:?}");
    match ev {
        UiEvent::Show => show_window(app),
        UiEvent::Send(paths) => {
            show_window(app);
            let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            let _ = app.emit("send-files", paths);
        }
        UiEvent::Chat(peer) => {
            let name = node.device_name(&peer).unwrap_or_default();
            let preview = node
                .chat
                .locked()
                .last(&peer)
                .map(|m| m.preview())
                .unwrap_or_default();
            if in_front(app) {
                // The frontend shows a pop-up unless that chat is open.
                let _ = app.emit(
                    "chat-message",
                    ChatEvent {
                        peer,
                        name,
                        preview,
                    },
                );
            } else {
                alert(
                    app,
                    node,
                    &name,
                    &preview,
                    Action::Chat(peer.clone()),
                    Some(&peer),
                );
            }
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
                    "Couldn't open the browser ({e}); open {url} yourself."
                ));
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
        UiEvent::NewDevice { key, name } => {
            let title = "New device on your account".to_string();
            let body = format!("\"{name}\" signed in. If it isn't yours, remove it.");
            let _ = app.emit(
                "notice",
                Notice {
                    kind: "newDevice",
                    title: title.clone(),
                    body: body.clone(),
                    key: Some(key),
                },
            );
            if !in_front(app) {
                alert(app, node, &title, &body, Action::Show, None);
            }
        }
        UiEvent::CollaboratorRequest(login) => {
            let title = format!("@{login} wants to collaborate");
            let body = "Accept or decline under Collaborators.".to_string();
            let _ = app.emit(
                "notice",
                Notice {
                    kind: "collaborator",
                    title: title.clone(),
                    body: body.clone(),
                    key: None,
                },
            );
            if !in_front(app) {
                alert(app, node, &title, &body, Action::Show, None);
            }
        }
        UiEvent::TransferFinished { title, body } => {
            // In front, the Transfers view and its badge say it all.
            if !in_front(app) {
                alert(app, node, &title, &body, Action::Transfers, None);
            }
        }
    }
}

/// An incoming offer needs an answer within two minutes:
/// notify when the window isn't in front (or pop it if the OS can't).
fn announce_prompts(app: &AppHandle, node: &Node, seen: &mut HashSet<u64>) {
    let prompts: Vec<(u64, PromptKind)> = node
        .prompts
        .locked()
        .iter()
        .map(|p| (p.id, p.kind.clone()))
        .collect();
    seen.retain(|id| prompts.iter().any(|(p, _)| p == id));
    for (id, kind) in prompts {
        if !seen.insert(id) {
            continue;
        }
        let (title, body) = match &kind {
            PromptKind::IncomingOffer {
                peer_name,
                items,
                total_bytes,
                ..
            } => (
                format!("{peer_name} wants to send you files"),
                format!(
                    "{} item{} · {}",
                    items.len(),
                    if items.len() == 1 { "" } else { "s" },
                    remotesync_core::fsutil::human_bytes(*total_bytes)
                ),
            ),
        };
        if in_front(app) {
            continue; // the dialog itself is showing
        }
        if notify::available() {
            notify::send(node, &title, &body, Action::Show, None);
        } else {
            show_window(app);
        }
    }
}
