//! Commands on chats.

use std::path::PathBuf;
use std::sync::Arc;

use super::dto::MessageDto;
use super::{Res, dto, on_node, plain};
use crate::Locked;
use crate::node::{Node, progress_key};

/// A conversation: a device ID, or `person:<id>` for every device of a
/// person (see `config::Person`).
const PERSON: &str = "person:";

/// The devices a conversation goes to.
fn devices_of(node: &Node, conv: &str) -> Vec<String> {
    let cfg = node.config.locked();
    match conv.strip_prefix(PERSON) {
        Some(id) => cfg
            .people
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.devices.clone())
            .unwrap_or_default(),
        None => vec![conv.to_string()],
    }
}

/// How far along an outgoing message is, for merging the copies sent to
/// each of a person's devices: read or delivered once any device has it,
/// failed only if every copy failed.
fn rank(status: &str) -> u8 {
    match status {
        "read" => 7,
        "delivered" => 6,
        "awaiting" => 5,
        "declined" => 4,
        "sending" => 3,
        "waiting" => 2,
        _ => 1,
    }
}

pub(super) fn chat_messages(node: &Arc<Node>, peer: String) -> Res<Vec<MessageDto>> {
    let progress = node.chat_progress.locked().clone();
    let mut out: Vec<MessageDto> = Vec::new();
    let mut outgoing: std::collections::HashMap<String, usize> = Default::default();
    for device in devices_of(node, &peer) {
        let msgs = node.chat.locked().messages(&device).clone();
        for m in &msgs {
            let p = progress.get(&progress_key(&device, &m.id));
            let dto = dto::message(m, p.map(|p| p.as_ref()), &device);
            if m.outgoing {
                if let Some(shown) = outgoing.get(&m.id).and_then(|&i| out.get_mut(i)) {
                    if rank(dto.status) > rank(shown.status) {
                        *shown = dto;
                    }
                    continue;
                }
                outgoing.insert(m.id.clone(), out.len());
            }
            out.push(dto);
        }
    }
    out.sort_by_key(|m| m.ts);
    Ok(out)
}

pub(super) fn chat_send_text(node: &Arc<Node>, peer: String, text: String) -> Res<()> {
    let text = text.trim().to_string();
    if !text.is_empty() {
        let devices = devices_of(node, &peer);
        node.chat_send_text(&devices, text);
    }
    Ok(())
}

/// How many paths were skipped (folders can't be attachments).
pub(super) fn chat_send_files(node: &Arc<Node>, peer: String, paths: Vec<String>) -> Res<usize> {
    let devices = devices_of(node, &peer);
    Ok(node.chat_send_files(&devices, paths.into_iter().map(PathBuf::from).collect()))
}

/// Sends pasted media (`data`: its bytes in base64) as an attachment.
pub(super) fn chat_send_pasted(
    node: &Arc<Node>,
    peer: String,
    name: String,
    data: String,
) -> Res<()> {
    use base64::Engine;
    // Base64 takes 4 characters for every 3 bytes.
    if data.len() as u64 / 4 * 3 > crate::chat::PASTE_MAX {
        return Err("too large to paste: attach the file instead".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|e| format!("pasted data: {e}"))?;
    let devices = devices_of(node, &peer);
    node.chat_send_pasted(&devices, &name, &bytes)
        .map_err(plain)
}

/// Retries the copies that weren't delivered.
pub(super) fn chat_retry(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    for device in devices_of(node, &peer) {
        let failed = node
            .chat
            .locked()
            .get(&device, &id)
            .is_some_and(|m| matches!(m.status, crate::chat::Status::Failed(_)));
        if failed {
            node.chat_retry(&device, &id);
        }
    }
    Ok(())
}

// Deletions apply here and on the account's other devices (see
// `Node::share_deletions`).

pub(super) fn chat_delete(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_message(&devices, &id).map_err(plain)
}

pub(super) fn chat_delete_chat(node: &Arc<Node>, peer: String) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_chat(&devices).map_err(plain)
}

/// Deletes the conversation's messages sent from `from` up to `to` (ms).
pub(super) fn chat_delete_range(node: &Arc<Node>, peer: String, from: i64, to: i64) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_range(&devices, from, to).map_err(plain)
}

pub(super) fn chat_mark_read(node: &Arc<Node>, peer: String) -> Res<()> {
    // Seen: read here, and the senders are told (read receipts).
    node.chat_seen(&devices_of(node, &peer));
    Ok(())
}

/// Mutes conversation `convo` until `until` (ms since the epoch; 0: until
/// unmuted), or unmutes it (`None`).
pub(super) fn chat_mute(node: &Arc<Node>, convo: String, until: Option<i64>) -> Res<()> {
    {
        let mut c = node.config.locked();
        match until {
            Some(t) => {
                c.notifications.muted.insert(convo, t.max(0));
            }
            None => {
                c.notifications.muted.remove(&convo);
            }
        }
        let now = crate::chat::now_ms();
        c.notifications.muted = c.notifications.live_mutes(now);
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The local file of a chat attachment: looked up by message, never taken
/// from the frontend, so the webview can only reach files chat references.
pub fn message_file(node: &Node, peer: &str, id: &str) -> Option<PathBuf> {
    node.chat
        .locked()
        .messages(peer)
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.path.clone())
        .filter(|p| p.is_file())
}

/// An attachment's file, for the app to open or show.
pub(super) fn chat_file(node: &Arc<Node>, peer: String, id: String) -> Res<String> {
    message_file(node, &peer, &id)
        .map(|p| p.display().to_string())
        .ok_or_else(|| "File not available".into())
}

/// Downloads a file a contact offered in chat.
pub(super) async fn chat_accept_file(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_accept(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(plain)
}

/// Turns down a file a contact offered in chat.
pub(super) async fn chat_decline_file(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_decline(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(plain)
}

/// Gets an attachment of a message copied from another of the account's
/// devices, from whichever of them has it.
pub(super) async fn chat_fetch_copy(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    on_node(node, "your other devices".into(), async move {
        n.chat_fetch_copy(&peer, &id).await
    })
    .await
}

/// Space chat takes on this device.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStorageDto {
    /// The history database.
    pub messages: u64,
    /// Received attachments.
    pub attachments: u64,
}

pub(super) fn chat_storage(node: &Arc<Node>) -> Res<ChatStorageDto> {
    let (messages, attachments) = node.chat.locked().usage();
    Ok(ChatStorageDto {
        messages,
        attachments,
    })
}
