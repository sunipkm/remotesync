//! The node's UI events: window actions, frontend events or notifications.

use crate::commands::{self};
use remotesync_core::Locked;
use remotesync_core::api::events::{self};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::notifications::Kind;
use remotesync_core::notify::Action;
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

use super::notices::{Notice, alert, announce, chat_arrived, shown};
use super::pump::Todo;
use super::show_window;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Navigate {
    view: &'static str,
    peer: Option<String>,
}

pub(super) fn handle_ui_event(app: &AppHandle, node: &Arc<Node>, ev: UiEvent) {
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
        UiEvent::DeviceWaiting { key, name } => device_waiting(app, node, key, &name),
        UiEvent::NewDevice { key, name } => new_device(app, node, key, &name),
        UiEvent::CollaboratorRequest(login) => collaborator_request(app, node, &login),
        UiEvent::InviteRequest { org, from, invitee } => {
            invite_request(app, node, &org, &from, &invitee)
        }
        UiEvent::IncomingCall { id, from } => incoming_call(app, node, id, from),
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

/// A device waits for approval to join the account.
fn device_waiting(app: &AppHandle, node: &Node, key: String, name: &str) {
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

/// A device joined the account.
fn new_device(app: &AppHandle, node: &Node, key: String, name: &str) {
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

/// Someone asks to collaborate.
fn collaborator_request(app: &AppHandle, node: &Node, login: &str) {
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

/// A member asks for an invitation to be approved.
fn invite_request(app: &AppHandle, node: &Node, org: &str, from: &str, invitee: &str) {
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

/// A call rings here.
fn incoming_call(app: &AppHandle, node: &Node, id: u64, from: String) {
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
