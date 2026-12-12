//! Chat: text (with clickable URLs) and attachments (images, videos,
//! documents: any file). Conversations with collaborators are copied
//! between the account's own devices (see `Node::copy_chat`), so each of
//! them shows the whole history.
//!
//! History is stored per device as JSON lines in `<home>/chat/<id>.jsonl`.
//! Received attachments are saved under `<home>/chat/media/<id>/`; sent
//! ones are referenced at their original location (no copy).
//!
//! Delivery: each message carries a random ID. The receiver stores it
//! once (retries after a lost acknowledgement don't duplicate it) and
//! acknowledges; failed messages are retried on demand and automatically
//! when the device reappears on the network.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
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
    Sending,
    Sent,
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

/// Attachments up to this size travel with a message copied to the
/// account's other devices; larger ones are fetched when first opened.
pub const COPY_MEDIA_MAX: u64 = 2 * 1024 * 1024;

/// How settled a status is: a copy from another device only moves a
/// message forward (an offer becomes received, never the reverse).
fn settledness(s: &Status) -> u8 {
    match s {
        Status::Sending | Status::Failed(_) => 0,
        Status::Awaiting | Status::Offered | Status::Receiving => 1,
        Status::Sent | Status::Received | Status::Declined => 2,
    }
}

/// Whether a message is settled enough to copy to another device (not on
/// its way, nor failed: those are this device's own business).
pub fn copyable(s: &Status) -> bool {
    settledness(s) > 0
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

/// Splits text into plain runs and URLs, for rendering links.
pub fn split_links(text: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = ["https://", "http://"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        if start > 0 {
            out.push((false, &rest[..start]));
        }
        let tail = &rest[start..];
        let mut end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .unwrap_or(tail.len());
        // Trailing punctuation is almost never part of the URL.
        while end > 0
            && matches!(
                tail.as_bytes()[end - 1],
                b'.' | b',' | b')' | b'!' | b'?' | b';' | b':' | b'\''
            )
        {
            end -= 1;
        }
        let scheme_len = if tail.starts_with("https://") { 8 } else { 7 };
        if end <= scheme_len {
            out.push((false, &tail[..scheme_len]));
            rest = &tail[scheme_len..];
            continue;
        }
        out.push((true, &tail[..end]));
        rest = &tail[end..];
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    out
}

/// All conversations, loaded lazily per device.
pub struct Store {
    dir: PathBuf,
    convos: HashMap<String, Vec<Message>>,
    pub unread: HashMap<String, usize>,
}

impl Store {
    pub fn new(home: &Path) -> Store {
        Store {
            dir: home.join("chat"),
            convos: HashMap::new(),
            unread: HashMap::new(),
        }
    }

    fn file(&self, peer: &str) -> PathBuf {
        self.dir.join(format!("{peer}.jsonl"))
    }

    pub fn media_dir(&self, peer: &str) -> PathBuf {
        self.dir.join("media").join(peer)
    }

    pub fn messages(&mut self, peer: &str) -> &mut Vec<Message> {
        if !self.convos.contains_key(peer) {
            let mut msgs: Vec<Message> = std::fs::read_to_string(self.file(peer))
                .map(|t| {
                    t.lines()
                        .filter_map(|l| serde_json::from_str(l).ok())
                        .collect()
                })
                .unwrap_or_default();
            // A message still "Sending" when the app last exited never
            // finished.
            for m in &mut msgs {
                match m.status {
                    Status::Sending => m.status = Status::Failed("Interrupted".into()),
                    // A download that was cut off can simply be accepted again.
                    Status::Receiving => m.status = Status::Offered,
                    _ => {}
                }
            }
            self.convos.insert(peer.to_string(), msgs);
        }
        self.convos.get_mut(peer).unwrap()
    }

    pub fn last(&mut self, peer: &str) -> Option<Message> {
        self.messages(peer).last().cloned()
    }

    pub fn get(&mut self, peer: &str, id: &str) -> Option<Message> {
        self.messages(peer).iter().find(|m| m.id == id).cloned()
    }

    /// Changes one message (status, saved path) and saves.
    pub fn update(&mut self, peer: &str, id: &str, f: impl FnOnce(&mut Message)) -> Result<()> {
        if let Some(m) = self.messages(peer).iter_mut().find(|m| m.id == id) {
            f(m);
        }
        self.rewrite(peer)
    }

    pub fn contains(&mut self, peer: &str, id: &str) -> bool {
        self.messages(peer).iter().any(|m| m.id == id)
    }

    pub fn add(&mut self, peer: &str, msg: Message) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let line = serde_json::to_string(&msg)? + "\n";
        let msgs = self.messages(peer);
        msgs.push(msg);
        msgs.sort_by_key(|m| m.ts);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.file(peer))
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .context("saving chat history")
    }

    pub fn set_status(&mut self, peer: &str, id: &str, status: Status) -> Result<()> {
        if let Some(m) = self.messages(peer).iter_mut().find(|m| m.id == id) {
            m.status = status;
        }
        self.rewrite(peer)
    }

    pub fn delete(&mut self, peer: &str, id: &str) -> Result<()> {
        self.messages(peer).retain(|m| m.id != id);
        self.rewrite(peer)
    }

    /// Forgets the whole conversation: its history and the attachments
    /// received in it. Files sent from this device are left where they are.
    pub fn delete_chat(&mut self, peer: &str) -> Result<()> {
        self.convos.remove(peer);
        self.unread.remove(peer);
        match std::fs::remove_file(self.file(peer)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("deleting chat history");
            }
            _ => {}
        }
        match std::fs::remove_dir_all(self.media_dir(peer)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).context("deleting chat attachments")
            }
            _ => Ok(()),
        }
    }

    fn rewrite(&mut self, peer: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut text = String::new();
        for m in self.messages(peer).iter() {
            text += &serde_json::to_string(m)?;
            text.push('\n');
        }
        let path = self.file(peer);
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Merges a copy of a message from another of the account's devices:
    /// adds it, or moves an existing one forward (and takes its file, if
    /// this copy has none). Returns whether anything changed.
    pub fn merge(&mut self, peer: &str, msg: Message) -> Result<bool> {
        let Some(m) = self.messages(peer).iter_mut().find(|m| m.id == msg.id) else {
            self.add(peer, msg)?;
            return Ok(true);
        };
        let mut changed = false;
        if settledness(&msg.status) > settledness(&m.status) {
            m.status = msg.status;
            changed = true;
        }
        if m.path.as_ref().is_none_or(|p| !p.exists()) && msg.path.is_some() {
            m.path = msg.path;
            changed = true;
        }
        if changed {
            self.rewrite(peer)?;
        }
        Ok(changed)
    }

    /// Settled messages with `peer` since `since` (ms), without their
    /// local paths: what another of the account's devices may be missing.
    pub fn since(&mut self, peer: &str, since: i64) -> Vec<Message> {
        self.messages(peer)
            .iter()
            .filter(|m| m.ts >= since && copyable(&m.status))
            .map(|m| Message {
                path: None,
                ..m.clone()
            })
            .collect()
    }

    pub fn failed(&mut self, peer: &str) -> Vec<Message> {
        self.messages(peer)
            .iter()
            .filter(|m| m.outgoing && matches!(m.status, Status::Failed(_)))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_links() {
        let parts = split_links("see https://example.com/a?b=1, and http://x.io.");
        assert_eq!(
            parts,
            vec![
                (false, "see "),
                (true, "https://example.com/a?b=1"),
                (false, ", and "),
                (true, "http://x.io"),
                (false, "."),
            ]
        );
        assert_eq!(split_links("no links"), vec![(false, "no links")]);
        assert_eq!(split_links("https://"), vec![(false, "https://")]);
    }

    #[test]
    fn store_roundtrip_and_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        let m = Message {
            id: "a".into(),
            ts: 1,
            outgoing: true,
            body: Body::Text("hi".into()),
            status: Status::Sending,
            path: None,
        };
        s.add("peer", m).unwrap();
        s.set_status("peer", "a", Status::Sent).unwrap();
        let mut s2 = Store::new(dir.path());
        assert_eq!(s2.messages("peer").len(), 1);
        assert_eq!(s2.messages("peer")[0].status, Status::Sent);
        assert!(s2.contains("peer", "a"));
    }

    #[test]
    fn delete_chat_removes_history_and_media() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        let m = Message {
            id: "a".into(),
            ts: 1,
            outgoing: false,
            body: Body::Text("hi".into()),
            status: Status::Received,
            path: None,
        };
        s.add("peer", m).unwrap();
        s.unread.insert("peer".into(), 1);
        let media = s.media_dir("peer");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("pic.png"), b"x").unwrap();

        s.delete_chat("peer").unwrap();
        assert!(!media.exists());
        assert!(!s.unread.contains_key("peer"));
        assert!(Store::new(dir.path()).messages("peer").is_empty());
        // Deleting a chat that never existed is fine.
        s.delete_chat("nobody").unwrap();
    }
}
