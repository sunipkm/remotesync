//! What each outgoing stream has done, and what waits.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

use crate::Locked;
use crate::node::Node;

/// A stream's state on the sender, for `remotesync stream status`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub name: String,
    pub device: String,
    pub connected: bool,
    /// Complete files waiting, and their bytes.
    pub backlog_files: u64,
    pub backlog_bytes: u64,
    /// The oldest waiting file's time (Unix ms); 0: none.
    pub oldest_ms: i64,
    pub delivered: u64,
    pub last_delivery_ms: i64,
    /// Records dropped (memory or disk full), and files deleted to make
    /// room.
    pub dropped: u64,
    pub lost: u64,
    pub last_error: Option<String>,
}

/// Each node's (by home) streams' state, by name.
pub(super) static STATUS: Mutex<BTreeMap<PathBuf, BTreeMap<String, Status>>> =
    Mutex::new(BTreeMap::new());

pub(super) fn update(home: &Path, name: &str, f: impl FnOnce(&mut Status)) {
    let mut all = STATUS.locked();
    let s = all
        .entry(home.to_path_buf())
        .or_default()
        .entry(name.to_string())
        .or_default();
    s.name = name.to_string();
    f(s);
}

/// The state of this node's outgoing streams.
pub fn status(node: &Node) -> Vec<Status> {
    STATUS
        .locked()
        .get(&node.home)
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default()
}

/// A file deleted to make room (see `room`).
pub(in crate::stream) fn note_lost(home: &Path, name: &str, size: u64) {
    update(home, name, |s| {
        s.lost += 1;
        s.backlog_files = s.backlog_files.saturating_sub(1);
        s.backlog_bytes = s.backlog_bytes.saturating_sub(size);
    });
}
