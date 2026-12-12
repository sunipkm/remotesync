//! Chat: text (with clickable URLs) and attachments (images, videos,
//! documents: any file). Conversations with collaborators are copied
//! between the account's own devices (see `Node::copy_chat`), so each of
//! them shows the whole history.
//!
//! History is stored in `<home>/chat/chat.redb` (redb: pure Rust, crash-safe
//! transactions), one row per message, written as it changes; each
//! conversation is read once into memory. Received attachments are saved
//! under `<home>/chat/media/<id>/`; sent ones are referenced at their
//! original location (no copy). Histories from before (JSON lines,
//! `<home>/chat/<id>.jsonl`) are imported on first use and kept in
//! `<home>/chat/imported/`.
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
    /// Going out now.
    Sending,
    /// The recipient's device is offline: goes automatically when it's
    /// back (shown as "Sent").
    Waiting,
    /// On the recipient's device (it confirmed). Stored as "Sent" before
    /// there was a waiting state; read back as this.
    #[serde(alias = "Sent")]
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
/// Message rows: `<device ID>/<message ID>` -> the message as JSON.
const MESSAGES: redb::TableDefinition<'static, &'static str, &'static [u8]> =
    redb::TableDefinition::new("messages");

fn row_key(peer: &str, id: &str) -> String {
    format!("{peer}/{id}")
}

/// The keys of one conversation: `<peer>/` up to `<peer>0` ('0' follows
/// '/'; device IDs are hex).
fn peer_range(peer: &str) -> (String, String) {
    (format!("{peer}/"), format!("{peer}0"))
}

pub struct Store {
    dir: PathBuf,
    /// Opened on first use: redb lets one process at a time have it, and a
    /// one-shot CLI command (which never chats) shouldn't take it from the
    /// running app.
    db: Option<redb::Database>,
    convos: HashMap<String, Vec<Message>>,
    pub unread: HashMap<String, usize>,
}

impl Store {
    pub fn new(home: &Path) -> Store {
        Store {
            dir: home.join("chat"),
            db: None,
            convos: HashMap::new(),
            unread: HashMap::new(),
        }
    }

    pub fn media_dir(&self, peer: &str) -> PathBuf {
        self.dir.join("media").join(peer)
    }

    fn db(&mut self) -> Result<&redb::Database> {
        if self.db.is_none() {
            self.db = Some(open(&self.dir)?);
        }
        self.db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("chat history isn't open"))
    }

    /// One conversation, oldest first, from the database.
    fn load(&mut self, peer: &str) -> Result<Vec<Message>> {
        use redb::{ReadableDatabase, ReadableTable};
        let tx = self.db()?.begin_read()?;
        let table = tx.open_table(MESSAGES)?;
        let (from, to) = peer_range(peer);
        let mut msgs = Vec::new();
        for row in table.range(from.as_str()..to.as_str())? {
            let (_, v) = row?;
            match serde_json::from_slice::<Message>(v.value()) {
                Ok(m) => msgs.push(m),
                Err(e) => log::warn!("unreadable chat message with {peer}: {e}"),
            }
        }
        msgs.sort_by_key(|m| m.ts);
        Ok(msgs)
    }

    pub fn messages(&mut self, peer: &str) -> &mut Vec<Message> {
        let loaded = if self.convos.contains_key(peer) {
            None
        } else {
            let mut msgs = self.load(peer).unwrap_or_else(|e| {
                log::warn!("chat history: {e:#}");
                Vec::new()
            });
            // A message still "Sending" when the app last exited never
            // finished: it goes again when the device is next seen.
            for m in &mut msgs {
                match m.status {
                    Status::Sending => m.status = Status::Waiting,
                    // A download that was cut off can simply be accepted again.
                    Status::Receiving => m.status = Status::Offered,
                    _ => {}
                }
            }
            Some(msgs)
        };
        self.convos
            .entry(peer.to_string())
            .or_insert_with(|| loaded.unwrap_or_default())
    }

    /// Saves one message (its row only).
    fn put(&mut self, peer: &str, msg: &Message) -> Result<()> {
        let value = serde_json::to_vec(msg)?;
        let tx = self.db()?.begin_write()?;
        tx.open_table(MESSAGES)?
            .insert(row_key(peer, &msg.id).as_str(), value.as_slice())?;
        tx.commit().context("saving chat history")?;
        Ok(())
    }

    fn put_by_id(&mut self, peer: &str, id: &str) -> Result<()> {
        match self.messages(peer).iter().find(|m| m.id == id).cloned() {
            Some(m) => self.put(peer, &m),
            None => Ok(()),
        }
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
        self.put_by_id(peer, id)
    }

    pub fn contains(&mut self, peer: &str, id: &str) -> bool {
        self.messages(peer).iter().any(|m| m.id == id)
    }

    pub fn add(&mut self, peer: &str, msg: Message) -> Result<()> {
        // Loaded before the new row exists, so it isn't read back twice.
        let _ = self.messages(peer);
        self.put(peer, &msg)?;
        let msgs = self.messages(peer);
        match msgs.iter_mut().find(|m| m.id == msg.id) {
            Some(m) => *m = msg,
            None => msgs.push(msg),
        }
        msgs.sort_by_key(|m| m.ts);
        Ok(())
    }

    pub fn set_status(&mut self, peer: &str, id: &str, status: Status) -> Result<()> {
        self.update(peer, id, |m| m.status = status)
    }

    pub fn delete(&mut self, peer: &str, id: &str) -> Result<()> {
        self.messages(peer).retain(|m| m.id != id);
        let tx = self.db()?.begin_write()?;
        tx.open_table(MESSAGES)?
            .remove(row_key(peer, id).as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets the whole conversation: its history and the attachments
    /// received in it. Files sent from this device are left where they are.
    pub fn delete_chat(&mut self, peer: &str) -> Result<()> {
        use redb::ReadableTable;
        self.convos.remove(peer);
        self.unread.remove(peer);
        let tx = self.db()?.begin_write()?;
        {
            let mut table = tx.open_table(MESSAGES)?;
            let (from, to) = peer_range(peer);
            let keys: Vec<String> = table
                .range(from.as_str()..to.as_str())?
                .filter_map(|r| r.ok().map(|(k, _)| k.value().to_string()))
                .collect();
            for k in keys {
                table.remove(k.as_str())?;
            }
        }
        tx.commit().context("deleting chat history")?;
        match std::fs::remove_dir_all(self.media_dir(peer)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).context("deleting chat attachments")
            }
            _ => Ok(()),
        }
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
            self.put_by_id(peer, &msg.id)?;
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

    /// Outgoing messages waiting for `peer` to come back.
    pub fn waiting(&mut self, peer: &str) -> Vec<Message> {
        self.messages(peer)
            .iter()
            .filter(|m| m.outgoing && m.status == Status::Waiting)
            .cloned()
            .collect()
    }

    /// The user saw the conversation with `peer`: its received messages
    /// become read. Returns the IDs whose sender hasn't been told yet.
    pub fn mark_seen(&mut self, peer: &str) -> Result<Vec<String>> {
        let seen: Vec<String> = self
            .messages(peer)
            .iter_mut()
            .filter(|m| !m.outgoing && m.status == Status::Received)
            .map(|m| {
                m.status = Status::Read;
                m.id.clone()
            })
            .collect();
        for id in &seen {
            self.put_by_id(peer, id)?;
        }
        Ok(self.receipts_due(peer))
    }

    /// Read messages from `peer` whose sender hasn't been told.
    pub fn receipts_due(&mut self, peer: &str) -> Vec<String> {
        self.messages(peer)
            .iter()
            .filter(|m| !m.outgoing && m.status == Status::Read && !m.receipt)
            .map(|m| m.id.clone())
            .collect()
    }

    /// The sender confirmed it got the read receipt for `ids`.
    pub fn receipts_sent(&mut self, peer: &str, ids: &[String]) -> Result<()> {
        for id in ids {
            if let Some(m) = self.messages(peer).iter_mut().find(|m| &m.id == id) {
                m.receipt = true;
            }
            self.put_by_id(peer, id)?;
        }
        Ok(())
    }

    /// `peer` has read `ids` (messages this device sent it). Returns the
    /// ones that changed.
    pub fn read_by_peer(&mut self, peer: &str, ids: &[String]) -> Result<Vec<String>> {
        let changed: Vec<String> = self
            .messages(peer)
            .iter_mut()
            .filter(|m| {
                m.outgoing
                    && ids.contains(&m.id)
                    && matches!(
                        m.status,
                        Status::Delivered | Status::Waiting | Status::Sending
                    )
            })
            .map(|m| {
                m.status = Status::Read;
                m.id.clone()
            })
            .collect();
        for id in &changed {
            self.put_by_id(peer, id)?;
        }
        Ok(changed)
    }
}

/// Opens (or creates) the chat database, importing JSON-lines histories
/// from before.
fn open(dir: &Path) -> Result<redb::Database> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("chat.redb");
    let db = match redb::Database::create(&path) {
        Ok(db) => db,
        Err(redb::DatabaseError::DatabaseAlreadyOpen) => {
            anyhow::bail!("chat history is in use by the running RemoteSync")
        }
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let tx = db.begin_write()?;
    tx.open_table(MESSAGES)?;
    tx.commit()?;
    import_jsonl(dir, &db)?;
    Ok(db)
}

/// Moves `<dir>/<peer>.jsonl` histories into the database (once): imported
/// in one transaction, then the files moved to `<dir>/imported/`.
fn import_jsonl(dir: &Path, db: &redb::Database) -> Result<()> {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    if files.is_empty() {
        return Ok(());
    }
    let tx = db.begin_write()?;
    let mut count = 0usize;
    {
        let mut table = tx.open_table(MESSAGES)?;
        for f in &files {
            let Some(peer) = f.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let text =
                std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
            for line in text.lines() {
                // Later lines win (a message saved again after a change).
                if let Ok(m) = serde_json::from_str::<Message>(line) {
                    let value = serde_json::to_vec(&m)?;
                    table.insert(row_key(peer, &m.id).as_str(), value.as_slice())?;
                    count += 1;
                }
            }
        }
    }
    tx.commit().context("importing chat history")?;
    let kept = dir.join("imported");
    std::fs::create_dir_all(&kept)?;
    for f in &files {
        if let Some(name) = f.file_name() {
            let _ = std::fs::rename(f, kept.join(name));
        }
    }
    log::info!(
        "imported {count} chat messages from {} file(s); the files are in {}",
        files.len(),
        kept.display()
    );
    Ok(())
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
            receipt: false,
        };
        s.add("peer", m).unwrap();
        assert_eq!(s.messages("peer").len(), 1, "added once, not read back twice");
        s.set_status("peer", "a", Status::Delivered).unwrap();
        // One holder at a time: the next store opens it after this one.
        drop(s);
        let mut s2 = Store::new(dir.path());
        assert_eq!(s2.messages("peer").len(), 1);
        assert_eq!(s2.messages("peer")[0].status, Status::Delivered);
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
            receipt: false,
        };
        s.add("peer", m).unwrap();
        s.unread.insert("peer".into(), 1);
        let media = s.media_dir("peer");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("pic.png"), b"x").unwrap();

        s.delete_chat("peer").unwrap();
        assert!(!media.exists());
        assert!(!s.unread.contains_key("peer"));
        // Deleting a chat that never existed is fine.
        s.delete_chat("nobody").unwrap();
        drop(s);
        assert!(Store::new(dir.path()).messages("peer").is_empty());
    }

    #[test]
    fn old_histories_are_imported_once() {
        let dir = tempfile::tempdir().unwrap();
        let chat = dir.path().join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let line = |id: &str, ts: i64, status: &str| {
            format!(
                r#"{{"id":"{id}","ts":{ts},"outgoing":true,"body":{{"Text":"hi {id}"}},"status":"{status}"}}"#
            )
        };
        // Two versions of "a" (saved again after a change): the later wins.
        let text = [
            line("b", 2, "Sent"),
            line("a", 1, "Sending"),
            line("a", 1, "Sent"),
        ]
        .join("\n");
        std::fs::write(chat.join("abcd.jsonl"), text).unwrap();

        let mut s = Store::new(dir.path());
        let msgs = s.messages("abcd").clone();
        assert_eq!(
            msgs.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(msgs[0].status, Status::Delivered);
        assert!(!chat.join("abcd.jsonl").exists());
        assert!(chat.join("imported/abcd.jsonl").exists());
        // Changes are saved per message, and survive a restart.
        s.set_status("abcd", "b", Status::Awaiting).unwrap();
        s.delete("abcd", "a").unwrap();
        drop(s);
        let mut s = Store::new(dir.path());
        let msgs = s.messages("abcd").clone();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].status, Status::Awaiting);
        // Another conversation isn't mixed in (keys are per device).
        assert!(s.messages("abc").is_empty());
    }

    #[test]
    fn statuses_and_read_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        let msg = |id: &str, outgoing: bool, status: Status| Message {
            id: id.into(),
            ts: 1,
            outgoing,
            body: Body::Text("hi".into()),
            status,
            path: None,
            receipt: false,
        };
        // Outgoing: waiting for an offline device, then read by it.
        s.add("dev", msg("out", true, Status::Waiting)).unwrap();
        assert_eq!(s.waiting("dev").len(), 1);
        assert_eq!(
            s.read_by_peer("dev", &["out".into(), "nope".into()])
                .unwrap(),
            ["out"]
        );
        assert_eq!(s.get("dev", "out").unwrap().status, Status::Read);
        assert!(s.waiting("dev").is_empty());
        // Incoming: seen here, receipt due until the sender confirms it.
        s.add("dev", msg("in", false, Status::Received)).unwrap();
        assert_eq!(s.mark_seen("dev").unwrap(), ["in"]);
        assert_eq!(s.get("dev", "in").unwrap().status, Status::Read);
        assert_eq!(s.receipts_due("dev"), ["in"]);
        s.receipts_sent("dev", &["in".into()]).unwrap();
        assert!(s.receipts_due("dev").is_empty());
        // A copy can move a message forward to read, never back.
        assert!(!s.merge("dev", msg("out", true, Status::Delivered)).unwrap());
        drop(s);
        // All of it survives a restart; "Sent" from before reads as
        // delivered.
        let mut s = Store::new(dir.path());
        assert!(!s.get("dev", "in").unwrap().receipt.eq(&false));
        let old: Message = serde_json::from_str(
            r#"{"id":"x","ts":1,"outgoing":true,"body":{"Text":"t"},"status":"Sent"}"#,
        )
        .unwrap();
        assert_eq!(old.status, Status::Delivered);
    }
}
