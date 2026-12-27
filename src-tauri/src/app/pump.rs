//! What keeps the frontend up to date: the state on every change, and the
//! events to tell the user.

use remotesync_core::Locked;
use remotesync_core::api::client::Remote;
use remotesync_core::api::dto::NotificationsDto;
use remotesync_core::api::events::Update;
use remotesync_core::node::{Node, UiEvent};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

use super::events::handle_ui_event;
use super::notices::{announce_prompts, chat_arrived, prompt_arrived};
use super::tray::update_tray;

/// What the daemon announced, for the app to tell the user.
pub(super) enum Todo {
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
pub(super) fn start_pump(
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
