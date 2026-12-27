//! Telling the user: pop-ups in the window and system notifications.

use remotesync_core::Locked;
use remotesync_core::api::events::{self};
use remotesync_core::node::Node;
use remotesync_core::notifications::{Kind, Shown};
use remotesync_core::notify::{self, Action};
use serde::Serialize;
use std::collections::HashSet;
use tauri::{AppHandle, Emitter, Manager};

use super::pump::Todo;
use super::show_window;
use super::window::in_front;

/// Something to tell the user in the window (a pop-up with actions).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Notice {
    /// "newDevice" (with the device's `key`, to remove it) | "collaborator"
    pub(super) kind: &'static str,
    pub(super) title: String,
    pub(super) body: String,
    pub(super) key: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ChatEvent {
    peer: String,
    name: String,
    preview: String,
}

pub(super) fn alert(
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

/// How `kind` alerts now (`notifications.rs`).
pub(super) fn shown(app: &AppHandle, node: &Node, kind: &Kind) -> Shown {
    node.config
        .locked()
        .notifications
        .shown(kind, in_front(app), remotesync_core::chat::now_ms())
}

/// A notice: its in-app pop-up and its system notification, as the
/// notification settings say.
pub(super) fn announce(app: &AppHandle, node: &Node, kind: Kind, notice: Notice) {
    let shown = shown(app, node, &kind);
    if shown.system {
        alert(app, node, &notice.title, &notice.body, Action::Show, None);
    }
    if shown.in_app {
        let _ = app.emit("notice", notice);
    }
}

pub(super) fn chat_arrived(app: &AppHandle, node: &Node, chat: Todo) {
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
pub(super) fn prompt_arrived(app: &AppHandle, node: &Node, title: &str, body: &str) {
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
pub(super) fn announce_prompts(app: &AppHandle, node: &Node, seen: &mut HashSet<u64>) {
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
