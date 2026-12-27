//! The sending end of streams: one task per watched folder. It offers the
//! folder's complete files, oldest first, and deletes each (or moves it to
//! the folder of sent files) once the receiver has it. After a failure it
//! waits, longer each time up to a minute, and offers again; the folder is
//! the backlog.

mod files;
mod records;
mod status;

pub use files::Uploaded;
pub(super) use files::is_sending;
pub(super) use status::note_lost;
pub use status::{Status, status};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_stream::proto::Open;

use super::Watch;
use super::outbox::{FileItem, Outbox};
use super::wire::Content;
use crate::Locked;
use crate::node::Node;
use files::From;
use status::{STATUS, update};

/// The longest wait between attempts.
const BACKOFF_MAX: u64 = 60;

/// Keeps a session within a rate (bytes per second), if it has one.
struct Pace {
    rate: Option<u64>,
    start: std::time::Instant,
    sent: u64,
}

impl Pace {
    fn new(rate_kib: Option<u64>) -> Pace {
        Pace {
            rate: rate_kib.filter(|&k| k > 0).map(|k| k << 10),
            start: std::time::Instant::now(),
            sent: 0,
        }
    }

    /// After `n` bytes: waits until they fit the rate.
    async fn after(&mut self, n: u64) {
        let Some(rate) = self.rate else { return };
        self.sent += n;
        let due = Duration::from_secs_f64(self.sent as f64 / rate as f64);
        let elapsed = self.start.elapsed();
        if due > elapsed {
            tokio::time::sleep(due - elapsed).await;
        } else if elapsed > due + Duration::from_secs(1) {
            // Idle a while: no credit saved for a burst.
            (self.start, self.sent) = (std::time::Instant::now(), 0);
        }
    }
}

/// A complete file waiting: in a folder, or in an outbox's memory.
#[derive(Debug, Clone)]
pub(super) struct Waiting {
    pub abs: PathBuf,
    /// `/`-separated, relative to the folder.
    pub rel: String,
    pub size: u64,
    pub mtime_ms: i64,
    /// In memory (a program handed it over), not at `abs`.
    mem: Option<FileItem>,
}

impl Waiting {
    fn in_memory(f: FileItem) -> Waiting {
        Waiting {
            abs: PathBuf::new(),
            rel: f.path.clone(),
            size: f.len,
            mtime_ms: f.time_ms,
            mem: Some(f),
        }
    }
}

/// Program streams' outboxes, by node home and stream name.
static OUTBOXES: Mutex<BTreeMap<PathBuf, BTreeMap<String, Arc<Outbox>>>> =
    Mutex::new(BTreeMap::new());

/// The program streams' outboxes of the node at `home`.
pub(super) fn outboxes(home: &Path) -> Vec<Arc<Outbox>> {
    OUTBOXES
        .locked()
        .get(home)
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default()
}

/// A stream's rate limit (KiB/s), if it has one.
fn rate_of(node: &Node, name: &str) -> Option<u64> {
    node.config
        .locked()
        .streams
        .options
        .get(name)
        .and_then(|o| o.rate_kib)
}

impl Node {
    /// Keeps one sending task per watched folder, following the settings.
    pub(super) fn start_stream_senders(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.rt.spawn(async move {
            let mut running: HashMap<String, (Watch, tokio::task::AbortHandle)> = HashMap::new();
            loop {
                let Some(node) = me.upgrade() else { return };
                let watches = node.config.locked().streams.watches.clone();
                running.retain(|name, (w, task)| {
                    if name.starts_with('\0') {
                        return !task.is_finished();
                    }
                    let keep = watches.iter().any(|x| x == w) && !task.is_finished();
                    if !keep {
                        task.abort();
                        if !watches.iter().any(|x| &x.name == name)
                            && let Some(m) = STATUS.locked().get_mut(&node.home)
                        {
                            m.remove(name);
                        }
                    }
                    keep
                });
                let outboxes = outboxes(&node.home);
                for ob in outboxes {
                    let key = format!("\0{}", ob.def.name);
                    if running.get(&key).is_some_and(|(_, t)| !t.is_finished()) {
                        continue;
                    }
                    let task = node.rt.spawn(node.clone().run_outbox(ob.clone()));
                    let w = program_watch(&ob);
                    running.insert(key, (w, task.abort_handle()));
                }
                for w in watches {
                    if running.contains_key(&w.name) {
                        continue;
                    }
                    let task = node.rt.spawn(node.clone().run_watch(w.clone()));
                    running.insert(w.name.clone(), (w, task.abort_handle()));
                }
                {
                    let node = node.clone();
                    let _ = tokio::task::spawn_blocking(move || node.make_room()).await;
                }
                drop(node);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }

    async fn run_watch(self: Arc<Self>, w: Watch) {
        let mut backoff = 1;
        let mut hashes: HashMap<PathBuf, (u64, i64, String)> = HashMap::new();
        // Refused for good (a bad path), until the file changes.
        let mut skipped: HashSet<(PathBuf, u64, i64)> = HashSet::new();
        update(&self.home, &w.name, |s| s.device = w.device.clone());
        loop {
            let files = {
                let w = w.clone();
                tokio::task::spawn_blocking(move || scan(&w))
                    .await
                    .unwrap_or_default()
            };
            let files: Vec<Waiting> = files
                .into_iter()
                .filter(|f| !skipped.contains(&(f.abs.clone(), f.size, f.mtime_ms)))
                .collect();
            update(&self.home, &w.name, |s| {
                s.backlog_files = files.len() as u64;
                s.backlog_bytes = files.iter().map(|f| f.size).sum();
                s.oldest_ms = files.first().map_or(0, |f| f.mtime_ms);
            });
            if files.is_empty() && !super::room::has_unreported(&self.home, &w.name) {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let result = self
                .deliver_stream(&w, files, &mut hashes, &mut skipped, From::Folder)
                .await;
            update(&self.home, &w.name, |s| {
                s.connected = false;
                if let Err(e) = &result {
                    s.last_error = Some(format!("{e:#}"));
                }
            });
            match result {
                Ok(()) => backoff = 1,
                Err(e) => {
                    log::info!("stream {}: {e:#}; again in {backoff} s", w.name);
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }
}

/// A program stream's files as a watched folder: its backlog folder.
pub(super) fn program_watch(ob: &Outbox) -> Watch {
    Watch {
        device: ob.device.clone(),
        name: ob.def.name.clone(),
        folder: ob.files_dir(),
        every: match ob.def.content {
            Content::Files { every } => every,
            Content::Records { .. } => Default::default(),
        },
        sent: None,
        gps_clock: ob.def.gps_clock,
        settle_seconds: 0,
    }
}

impl Node {
    /// The outbox of the program stream `def` (to device `device`, an ID):
    /// the one open already, or a new one. Refused if a watched folder, or
    /// a stream of other content or to another device, has the name.
    pub fn stream_outbox(&self, def: &Open, device: &str) -> Result<Arc<Outbox>> {
        super::check_name(&def.name)?;
        if self
            .config
            .locked()
            .streams
            .watches
            .iter()
            .any(|w| w.name == def.name)
        {
            bail!("a watched folder sends the stream {}", def.name);
        }
        // The budget asked for, within this device's limit.
        let max = self.config.locked().streams.memory_max();
        let mut def = def.clone();
        def.memory.bytes = Some(def.memory.bytes.map_or(max, |b| b.min(max)));
        let mut all = OUTBOXES.locked();
        let mine = all.entry(self.home.clone()).or_default();
        if let Some(ob) = mine.get(&def.name) {
            if ob.def.content != def.content || ob.device != device {
                bail!("the stream {} is open with other settings", def.name);
            }
            return Ok(ob.clone());
        }
        let dir = self.home.join("streams").join("out").join(&def.name);
        let ob = Outbox::open(dir, def.clone(), device.to_string())?;
        mine.insert(def.name.clone(), ob.clone());
        Ok(ob)
    }

    /// The program streams an earlier run left (their backlog is sent).
    pub(super) fn load_outboxes(&self) {
        #[derive(serde::Deserialize)]
        struct Saved {
            open: Open,
            device: String,
        }
        let dir = self.home.join("streams").join("out");
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(text) = std::fs::read_to_string(e.path().join("stream.json")) else {
                continue;
            };
            match serde_json::from_str::<Saved>(&text) {
                Ok(s) => {
                    if let Err(err) = self.stream_outbox(&s.open, &s.device) {
                        log::warn!("stream {}: {err:#}", s.open.name);
                    }
                }
                Err(err) => log::warn!("{}: {err}", e.path().display()),
            }
        }
    }

    /// Writes every program stream's memory to disk (the daemon stopping).
    pub fn persist_streams(&self) {
        let all: Vec<Arc<Outbox>> = OUTBOXES
            .locked()
            .get(&self.home)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        for ob in all {
            if let Err(e) = ob.persist() {
                log::warn!("stream {}: keeping what is in memory: {e:#}", ob.def.name);
            }
        }
    }

    /// Sends a program stream, retrying after failures.
    async fn run_outbox(self: Arc<Self>, ob: Arc<Outbox>) {
        let name = ob.def.name.clone();
        update(&self.home, &name, |s| s.device = ob.device.clone());
        let mut backoff = 1;
        let mut hashes = HashMap::new();
        let mut skipped = HashSet::new();
        let w = program_watch(&ob);
        loop {
            let held = ob.held();
            update(&self.home, &name, |s| {
                s.backlog_files = held.memory_items + held.disk_records;
                s.backlog_bytes = held.memory_bytes + held.disk_bytes;
                s.dropped = held.dropped;
            });
            let result = if ob.is_records() {
                if ob
                    .records_after(0, 1, usize::MAX)
                    .is_ok_and(|r| r.is_empty())
                {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), ob.arrived.notified()).await;
                    continue;
                }
                self.deliver_records(&ob).await
            } else {
                let w2 = w.clone();
                let mut files = tokio::task::spawn_blocking(move || scan(&w2))
                    .await
                    .unwrap_or_default();
                files.retain(|f| !skipped.contains(&(f.abs.clone(), f.size, f.mtime_ms)));
                files.extend(ob.files().into_iter().map(Waiting::in_memory));
                if files.is_empty() && !super::room::has_unreported(&self.home, &name) {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), ob.arrived.notified()).await;
                    continue;
                }
                self.deliver_stream(&w, files, &mut hashes, &mut skipped, From::Outbox(&ob))
                    .await
            };
            update(&self.home, &name, |s| {
                s.connected = false;
                if let Err(e) = &result {
                    s.last_error = Some(format!("{e:#}"));
                }
            });
            match result {
                Ok(()) => backoff = 1,
                Err(e) => {
                    log::info!("stream {name}: {e:#}; again in {backoff} s");
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }
}

fn mtime_ms(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// The folder's complete files, oldest first: not hidden (a leading dot,
/// as rsync's temporary files), unchanged for `settle_seconds`, outside
/// the folder of sent files.
pub(super) fn scan(w: &Watch) -> Vec<Waiting> {
    let now = chrono::Utc::now().timestamp_millis();
    let settled = now - (w.settle_seconds as i64) * 1000;
    let mut out = Vec::new();
    let mut dirs = vec![(w.folder.clone(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        if w.sent.as_deref() == Some(dir.as_path()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if m.is_dir() {
                dirs.push((e.path(), rel));
            } else if m.is_file() && mtime_ms(&m) <= settled {
                out.push(Waiting {
                    abs: e.path(),
                    rel,
                    size: m.len(),
                    mtime_ms: mtime_ms(&m),
                    mem: None,
                });
            }
        }
    }
    out.sort_by(|a, b| a.mtime_ms.cmp(&b.mtime_ms).then_with(|| a.rel.cmp(&b.rel)));
    out
}

#[cfg(test)]
mod tests;
