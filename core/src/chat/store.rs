//! Where chats are kept: a database per device, and the received media beside
//! it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{Deletion, Message, Status, copyable, covers, now_ms, settledness};

/// All conversations, loaded lazily per device.
/// Message rows: `<device ID>/<message ID>` -> the message as JSON.
const MESSAGES: redb::TableDefinition<'static, &'static str, &'static [u8]> =
    redb::TableDefinition::new("messages");

/// Deleted messages: `<device ID>/<message ID>` -> when (ms), so a copy
/// from another of the account's devices can't bring one back.
const DELETED: redb::TableDefinition<'static, &'static str, &'static [u8]> =
    redb::TableDefinition::new("deleted");
/// Deleted time ranges: `<device ID>/<from>/<to>` -> [`RangeRec`].
const RANGES: redb::TableDefinition<'static, &'static str, &'static [u8]> =
    redb::TableDefinition::new("deleted_ranges");
/// `caught_up/<device ID>` -> ms: how far the catch-up with another of the
/// account's devices got.
const META: redb::TableDefinition<'static, &'static str, &'static [u8]> =
    redb::TableDefinition::new("meta");

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct RangeRec {
    from: i64,
    to: i64,
    at: i64,
    /// Passed on to the account's other devices (not a retention limit,
    /// which is each device's own).
    shared: bool,
}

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
    /// The database could not be opened when it was wanted, and that it is
    /// open now has not been told yet (see [`Store::open_again`]): another
    /// RemoteSync still has it, as while one version replaces another.
    held_elsewhere: bool,
    /// What a conversation that could not be read shows meanwhile: nothing.
    unread_yet: Vec<Message>,
    pub unread: HashMap<String, usize>,
}

impl Store {
    pub fn new(home: &Path) -> Store {
        Store {
            dir: home.join("chat"),
            db: None,
            convos: HashMap::new(),
            held_elsewhere: false,
            unread_yet: Vec::new(),
            unread: HashMap::new(),
        }
    }

    /// Space chat takes on this device: (the history database, received
    /// attachments), in bytes. Sent attachments stay where they were and
    /// aren't counted.
    pub fn usage(&self) -> (u64, u64) {
        fn tree(p: &Path) -> u64 {
            let Ok(md) = std::fs::symlink_metadata(p) else {
                return 0;
            };
            if md.is_dir() {
                std::fs::read_dir(p)
                    .map(|d| d.flatten().map(|e| tree(&e.path())).sum())
                    .unwrap_or(0)
            } else {
                md.len()
            }
        }
        let db = std::fs::metadata(self.dir.join("chat.redb")).map_or(0, |m| m.len());
        (db, tree(&self.dir.join("media")))
    }

    pub fn media_dir(&self, peer: &str) -> PathBuf {
        self.dir.join("media").join(peer)
    }

    fn db(&mut self) -> Result<&redb::Database> {
        if self.db.is_none() {
            let opened = open(&self.dir);
            if let Err(e) = &opened
                && !self.held_elsewhere
            {
                log::warn!("chat history: {e:#}");
            }
            self.held_elsewhere |= opened.is_err();
            self.db = Some(opened?);
        }
        self.db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("chat history is not open"))
    }

    /// Tries again to open a database that could not be opened. Returns
    /// whether it is open now, so that the conversations can be shown.
    pub fn open_again(&mut self) -> bool {
        let open = self.held_elsewhere && self.db().is_ok();
        if open {
            self.held_elsewhere = false;
        }
        open
    }

    /// Whether the conversations cannot be read now, as another process has
    /// the database.
    pub fn is_held_elsewhere(&self) -> bool {
        self.held_elsewhere && self.db.is_none()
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

    /// One conversation, oldest first. Empty while it cannot be read, which
    /// is not kept: the next call reads it again.
    pub fn messages(&mut self, peer: &str) -> &mut Vec<Message> {
        match self.conversation(peer) {
            Ok(()) => self.convos.entry(peer.to_string()).or_default(),
            Err(e) => {
                log::debug!("chat history: {e:#}");
                self.unread_yet.clear();
                &mut self.unread_yet
            }
        }
    }

    /// Has the conversation with `peer` in memory, read if it is not yet.
    fn conversation(&mut self, peer: &str) -> Result<()> {
        if !self.convos.contains_key(peer) {
            let mut msgs = self.load(peer)?;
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
            self.convos.insert(peer.to_string(), msgs);
        }
        Ok(())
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
        self.conversation(peer)?;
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

    /// Removes a received attachment's file (sent ones stay where they
    /// are).
    fn remove_media(&self, peer: &str, m: &Message) {
        if let Some(p) = &m.path
            && p.starts_with(self.media_dir(peer))
        {
            let _ = std::fs::remove_file(p);
        }
    }

    fn record(&mut self, d: &Deletion, shared: bool) -> Result<()> {
        let tx = self.db()?.begin_write()?;
        match d {
            Deletion::Message { peer, id, at } => {
                tx.open_table(DELETED)?.insert(
                    row_key(peer, id).as_str(),
                    serde_json::to_vec(at)?.as_slice(),
                )?;
            }
            Deletion::Range { peer, from, to, at } => {
                let rec = RangeRec {
                    from: *from,
                    to: *to,
                    at: *at,
                    shared,
                };
                tx.open_table(RANGES)?.insert(
                    format!("{peer}/{from}/{to}").as_str(),
                    serde_json::to_vec(&rec)?.as_slice(),
                )?;
            }
        }
        tx.commit().context("saving a deletion")?;
        Ok(())
    }

    /// Deletes one message, here; the returned deletion is for the
    /// account's other devices.
    pub fn delete(&mut self, peer: &str, id: &str) -> Result<Deletion> {
        let d = Deletion::Message {
            peer: peer.into(),
            id: id.into(),
            at: now_ms(),
        };
        self.apply(&d, true)?;
        Ok(d)
    }

    /// Deletes the messages with `from <= ts < to`. `shared`: passed on to
    /// the account's other devices (not for a retention limit).
    pub fn delete_range(
        &mut self,
        peer: &str,
        from: i64,
        to: i64,
        shared: bool,
    ) -> Result<Deletion> {
        let d = Deletion::Range {
            peer: peer.into(),
            from,
            to,
            at: now_ms(),
        };
        self.apply(&d, shared)?;
        Ok(d)
    }

    /// Forgets the whole conversation: its history and the attachments
    /// received in it. Files sent from this device are left where they are.
    pub fn delete_chat(&mut self, peer: &str) -> Result<Deletion> {
        let newest = self.messages(peer).iter().map(|m| m.ts).max().unwrap_or(0);
        let d = self.delete_range(peer, i64::MIN, newest.max(now_ms()) + 1, true)?;
        self.unread.remove(peer);
        match std::fs::remove_dir_all(self.media_dir(peer)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("deleting chat attachments");
            }
            _ => {}
        }
        Ok(d)
    }

    /// Carries out a deletion (made here, or on another of the account's
    /// devices) and keeps it. Returns whether any message went.
    pub fn apply(&mut self, d: &Deletion, shared: bool) -> Result<bool> {
        let peer = d.peer().to_string();
        // Not known to be empty when it cannot be read.
        self.conversation(&peer)?;
        let doomed: Vec<Message> = self
            .messages(&peer)
            .iter()
            .filter(|m| covers(d, m))
            .cloned()
            .collect();
        self.messages(&peer).retain(|m| !covers(d, m));
        if !doomed.is_empty() {
            let tx = self.db()?.begin_write()?;
            {
                let mut table = tx.open_table(MESSAGES)?;
                for m in &doomed {
                    table.remove(row_key(&peer, &m.id).as_str())?;
                }
            }
            tx.commit().context("deleting chat messages")?;
            for m in &doomed {
                self.remove_media(&peer, m);
            }
        }
        self.record(d, shared)?;
        Ok(!doomed.is_empty())
    }

    /// Whether `msg` (in the conversation with `peer`) was deleted here.
    fn is_deleted(&mut self, peer: &str, msg: &Message) -> bool {
        use redb::{ReadableDatabase, ReadableTable};
        let Ok(db) = self.db() else { return false };
        let check = || -> Result<bool> {
            let tx = db.begin_read()?;
            if tx
                .open_table(DELETED)?
                .get(row_key(peer, &msg.id).as_str())?
                .is_some()
            {
                return Ok(true);
            }
            let ranges = tx.open_table(RANGES)?;
            let (from, to) = peer_range(peer);
            for row in ranges.range(from.as_str()..to.as_str())? {
                let (_, v) = row?;
                if let Ok(r) = serde_json::from_slice::<RangeRec>(v.value())
                    && r.from <= msg.ts
                    && msg.ts < r.to
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        check().unwrap_or(false)
    }

    /// Deletions made since `since` (ms) to pass on to the account's other
    /// devices (not retention limits).
    pub fn deletions_since(&mut self, since: i64) -> Vec<Deletion> {
        use redb::{ReadableDatabase, ReadableTable};
        let Ok(db) = self.db() else { return Vec::new() };
        let read = || -> Result<Vec<Deletion>> {
            let tx = db.begin_read()?;
            let mut out = Vec::new();
            for row in tx.open_table(DELETED)?.iter()? {
                let (k, v) = row?;
                let at: i64 = serde_json::from_slice(v.value()).unwrap_or(0);
                if at >= since
                    && let Some((peer, id)) = k.value().split_once('/')
                {
                    out.push(Deletion::Message {
                        peer: peer.into(),
                        id: id.into(),
                        at,
                    });
                }
            }
            for row in tx.open_table(RANGES)?.iter()? {
                let (k, v) = row?;
                if let (Ok(r), Some((peer, _))) = (
                    serde_json::from_slice::<RangeRec>(v.value()),
                    k.value().split_once('/'),
                ) && r.shared
                    && r.at >= since
                {
                    out.push(Deletion::Range {
                        peer: peer.into(),
                        from: r.from,
                        to: r.to,
                        at: r.at,
                    });
                }
            }
            out.sort_by_key(Deletion::at);
            Ok(out)
        };
        read().unwrap_or_else(|e| {
            log::warn!("chat deletions: {e:#}");
            Vec::new()
        })
    }

    /// The conversations with any history here.
    pub fn peers(&mut self) -> Vec<String> {
        use redb::{ReadableDatabase, ReadableTable};
        let Ok(db) = self.db() else { return Vec::new() };
        let read = || -> Result<Vec<String>> {
            let tx = db.begin_read()?;
            let mut out: Vec<String> = Vec::new();
            for row in tx.open_table(MESSAGES)?.iter()? {
                let (k, _) = row?;
                if let Some((peer, _)) = k.value().split_once('/')
                    && out.last().is_none_or(|l| l != peer)
                {
                    out.push(peer.to_string());
                }
            }
            Ok(out)
        };
        read().unwrap_or_default()
    }

    /// How far the catch-up with `device` got (ms; 0: never).
    pub fn caught_up(&mut self, device: &str) -> i64 {
        use redb::{ReadableDatabase, ReadableTable};
        let Ok(db) = self.db() else { return 0 };
        let read = || -> Result<i64> {
            let tx = db.begin_read()?;
            let table = tx.open_table(META)?;
            Ok(match table.get(format!("caught_up/{device}").as_str())? {
                Some(v) => serde_json::from_slice(v.value()).unwrap_or(0),
                None => 0,
            })
        };
        read().unwrap_or(0)
    }

    pub fn set_caught_up(&mut self, device: &str, ms: i64) -> Result<()> {
        let tx = self.db()?.begin_write()?;
        tx.open_table(META)?.insert(
            format!("caught_up/{device}").as_str(),
            serde_json::to_vec(&ms)?.as_slice(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Merges a copy of a message from another of the account's devices:
    /// adds it, or moves an existing one forward (and takes its file, if
    /// this copy has none). Returns whether anything changed.
    pub fn merge(&mut self, peer: &str, msg: Message) -> Result<bool> {
        if self.is_deleted(peer, &msg) {
            return Ok(false);
        }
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

/// Opens (or creates) the chat database.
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
    for t in [MESSAGES, DELETED, RANGES, META] {
        tx.open_table(t)?;
    }
    tx.commit()?;
    Ok(db)
}
