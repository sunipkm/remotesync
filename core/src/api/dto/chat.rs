//! Chats and their messages.

use serde::Serialize;

use crate::config::Config;
use crate::node::Node;
use crate::{Locked, chat};

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub peer: String,
    pub unread: usize,
    pub last: Option<LastMessage>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LastMessage {
    pub preview: String,
    pub ts: i64,
    pub outgoing: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MessageDto {
    pub id: String,
    /// The device this copy is with: where an incoming message came from
    /// (its attachment is fetched, opened and accepted there).
    pub device: String,
    pub ts: i64,
    pub outgoing: bool,
    pub text: Option<String>,
    pub file: Option<FileDto>,
    /// "sending" | "waiting" | "delivered" | "read" | "failed" |
    /// "received" | "awaiting" | "offered" | "receiving" | "declined"
    pub status: &'static str,
    pub error: Option<String>,
    /// Upload progress of an attachment being sent.
    pub progress: Option<f32>,
    pub rate: Option<f64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FileDto {
    pub name: String,
    pub size: u64,
    /// "image" | "video" | "audio" | "document"
    pub kind: &'static str,
    /// The file is on disk here (can be shown, opened, revealed).
    pub available: bool,
}

/// Each device's chat: its unread messages and its last one.
pub(super) fn chats(node: &Node, cfg: &Config) -> Vec<ChatSummary> {
    let mut store = node.chat.locked();
    cfg.peers
        .iter()
        .map(|p| ChatSummary {
            peer: p.id.clone(),
            unread: store.unread.get(&p.id).copied().unwrap_or(0),
            last: store.last(&p.id).map(|m| LastMessage {
                preview: m.preview(),
                ts: m.ts,
                outgoing: m.outgoing,
            }),
        })
        .collect()
}

pub fn message(
    m: &chat::Message,
    progress: Option<&crate::sync::Progress>,
    device: &str,
) -> MessageDto {
    let (status, error) = match &m.status {
        chat::Status::Sending => ("sending", None),
        chat::Status::Waiting => ("waiting", None),
        chat::Status::Delivered => ("delivered", None),
        chat::Status::Read => ("read", None),
        chat::Status::Failed(e) => ("failed", Some(e.clone())),
        chat::Status::Received => ("received", None),
        chat::Status::Awaiting => ("awaiting", None),
        chat::Status::Offered => ("offered", None),
        chat::Status::Receiving => ("receiving", None),
        chat::Status::Declined => ("declined", None),
    };
    let (text, file) = match &m.body {
        chat::Body::Text(t) => (Some(t.clone()), None),
        chat::Body::File { name, size, kind } => (
            None,
            Some(FileDto {
                name: name.clone(),
                size: *size,
                kind: match kind {
                    chat::FileKind::Image => "image",
                    chat::FileKind::Video => "video",
                    chat::FileKind::Audio => "audio",
                    chat::FileKind::Document => "document",
                },
                available: m.path.as_ref().is_some_and(|p| p.exists()),
            }),
        ),
    };
    let sending = matches!(m.status, chat::Status::Sending | chat::Status::Receiving);
    MessageDto {
        id: m.id.clone(),
        device: device.to_string(),
        ts: m.ts,
        outgoing: m.outgoing,
        text,
        file,
        status,
        error,
        progress: progress.filter(|_| sending).map(|p| p.fraction()),
        rate: progress.filter(|_| sending).and_then(|p| p.rate()),
    }
}
