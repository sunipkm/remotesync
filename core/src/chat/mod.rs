//! Chat: text (with clickable URLs) and attachments (images, videos,
//! documents: any file). Conversations with collaborators are copied
//! between the account's own devices (see `Node::copy_chat`), so each of
//! them shows the whole history.
//!
//! History is stored in `<home>/chat/chat.redb` (redb: pure Rust, crash-safe
//! transactions), one row per message, written as it changes; each
//! conversation is read once into memory. Received attachments are saved
//! under `<home>/chat/media/<id>/`; sent ones are referenced at their
//! original location (no copy).
//!
//! Delivery: each message carries a random ID. The receiver stores it
//! once (retries after a lost acknowledgement don't duplicate it) and
//! acknowledges; failed messages are retried on demand and automatically
//! when the device reappears on the network.

mod links;
mod store;

pub use links::split_links;
pub use store::Store;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Document,
}

impl FileKind {
    pub fn of(name: &str) -> FileKind {
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic" | "heif" | "tif" | "tiff" => {
                FileKind::Image
            }
            "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "wmv" => FileKind::Video,
            "mp3" | "m4a" | "aac" | "wav" | "flac" | "ogg" | "opus" => FileKind::Audio,
            _ => FileKind::Document,
        }
    }

    /// Whether the bundled decoders can show an inline preview.
    pub fn previewable(name: &str) -> bool {
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Body {
    Text(String),
    File {
        name: String,
        size: u64,
        kind: FileKind,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Status {
    /// Going out now.
    Sending,
    /// The recipient's device is offline: goes automatically when it's
    /// back (shown as "Sent").
    Waiting,
    /// On the recipient's device (it confirmed).
    Delivered,
    /// Outgoing: the recipient has seen it (a read receipt). Incoming: seen
    /// here.
    Read,
    /// Reached the device but refused or broken; retried by hand.
    Failed(String),
    Received,
    /// Outgoing attachment the receiver (a contact) hasn't accepted yet.
    Awaiting,
    /// Incoming attachment from a contact, not downloaded until accepted.
    Offered,
    /// Being downloaded after it was accepted.
    Receiving,
    /// Turned down by the receiver.
    Declined,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    /// Milliseconds since the Unix epoch, from the sender's clock.
    pub ts: i64,
    pub outgoing: bool,
    pub body: Body,
    pub status: Status,
    /// For attachments: the sender's original file, or where the receiver
    /// saved it.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Incoming, seen here: the sender has been told (read receipt).
    /// Always written: messages also travel as postcard, which has no
    /// field names to skip by.
    #[serde(default)]
    pub receipt: bool,
}

impl Message {
    pub fn preview(&self) -> String {
        match &self.body {
            Body::Text(t) => t.lines().next().unwrap_or("").to_string(),
            Body::File { name, kind, .. } => match kind {
                FileKind::Image => format!("Photo · {name}"),
                FileKind::Video => format!("Video · {name}"),
                FileKind::Audio => format!("Audio · {name}"),
                FileKind::Document => name.clone(),
            },
        }
    }
}

/// Attachments from a contact up to this size arrive on their own (so
/// photos show inline); larger ones wait until the user accepts them.
pub const CONTACT_AUTO_ACCEPT: u64 = 10 * 1024 * 1024;

/// The most a pasted item may hold (it passes through memory whole).
pub const PASTE_MAX: u64 = 64 * 1024 * 1024;

/// Attachments up to this size travel with a message copied to the
/// account's other devices; larger ones are fetched when first opened.
pub const COPY_MEDIA_MAX: u64 = 2 * 1024 * 1024;

/// How settled a status is: a copy from another device only moves a
/// message forward (an offer becomes received, never the reverse).
fn settledness(s: &Status) -> u8 {
    match s {
        Status::Sending | Status::Waiting | Status::Failed(_) => 0,
        Status::Awaiting | Status::Offered | Status::Receiving => 1,
        Status::Delivered | Status::Received | Status::Declined => 2,
        Status::Read => 3,
    }
}

/// Whether a message is settled enough to copy to another device (not on
/// its way, nor failed: those are this device's own business).
pub fn copyable(s: &Status) -> bool {
    settledness(s) > 0
}

/// Whether `d` deletes `m`.
fn covers(d: &Deletion, m: &Message) -> bool {
    match d {
        Deletion::Message { id, .. } => &m.id == id,
        Deletion::Range { from, to, .. } => *from <= m.ts && m.ts < *to,
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    )
}

/// A deletion: kept, so copies from the account's other devices can't bring
/// the messages back, and passed on to them so they delete them too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Deletion {
    /// One message.
    Message { peer: String, id: String, at: i64 },
    /// Every message with `from <= ts < to` (the sender's clock): a date
    /// range, everything older than a date, or a whole chat.
    Range {
        peer: String,
        from: i64,
        to: i64,
        at: i64,
    },
}

impl Deletion {
    pub fn peer(&self) -> &str {
        match self {
            Deletion::Message { peer, .. } | Deletion::Range { peer, .. } => peer,
        }
    }

    fn at(&self) -> i64 {
        match self {
            Deletion::Message { at, .. } | Deletion::Range { at, .. } => *at,
        }
    }

    /// The same deletion, in the conversation with `peer`.
    pub fn for_peer(self, peer: &str) -> Deletion {
        match self {
            Deletion::Message { id, at, .. } => Deletion::Message {
                peer: peer.into(),
                id,
                at,
            },
            Deletion::Range { from, to, at, .. } => Deletion::Range {
                peer: peer.into(),
                from,
                to,
                at,
            },
        }
    }
}

#[cfg(test)]
mod tests;
