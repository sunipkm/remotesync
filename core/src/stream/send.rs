//! The sending end of streams: one task per watched folder. It offers the
//! folder's complete files, oldest first, and deletes each (or moves it to
//! the folder of sent files) once the receiver has it. After a failure it
//! waits, longer each time up to a minute, and offers again; the folder is
//! the backlog.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::outbox::{FileItem, Outbox};
use super::wire::{self, Content, Down, Offer, Up};
use super::{Clock, SERVICE, Watch};
use crate::Locked;
use crate::node::Node;
use crate::service::Flow;
use remotesync_stream::proto::Open;

/// The receiver does not take the stream, or a file of it.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// Where the files of a session come from, which decides what happens once
/// the receiver has one.
#[derive(Clone, Copy)]
enum From<'a> {
    /// A watched folder: it is deleted, or moved.
    Folder,
    /// A program's outbox: it is released.
    Outbox(&'a Arc<Outbox>),
    /// An upload: it stays, and is noted here.
    Upload(&'a Mutex<Uploaded>),
}

/// What an upload has done.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Uploaded {
    /// The files that the receiver has, and their bytes.
    pub files: HashSet<String>,
    pub bytes: u64,
}

/// Most files offered in one session; the rest wait for the next.
const BATCH: usize = 1000;
/// The longest wait between attempts.
const BACKOFF_MAX: u64 = 60;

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
static STATUS: Mutex<BTreeMap<PathBuf, BTreeMap<String, Status>>> = Mutex::new(BTreeMap::new());

fn update(home: &Path, name: &str, f: impl FnOnce(&mut Status)) {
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
pub(super) fn note_lost(home: &Path, name: &str, size: u64) {
    update(home, name, |s| {
        s.lost += 1;
        s.backlog_files = s.backlog_files.saturating_sub(1);
        s.backlog_bytes = s.backlog_bytes.saturating_sub(size);
    });
}

/// The files being sent now, which making room leaves alone.
static SENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(super) fn is_sending(p: &Path) -> bool {
    SENDING.locked().iter().any(|x| x == p)
}

/// Marks a file as being sent, while it lives.
struct Sending(PathBuf);

impl Sending {
    fn new(p: &Path) -> Sending {
        SENDING.locked().push(p.to_path_buf());
        Sending(p.to_path_buf())
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let mut all = SENDING.locked();
        if let Some(at) = all.iter().position(|x| *x == self.0) {
            all.swap_remove(at);
        }
    }
}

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

/// A batch of records ends at whichever comes first: this many records,
/// this many bytes of them (a larger record goes alone), or this long
/// waiting for more.
const BATCH_RECORDS: usize = 1000;
const BATCH_BYTES: usize = 1 << 20;
const BATCH_WAIT: Duration = Duration::from_millis(50);

/// How long a stream stays open with nothing to send, once everything sent
/// is acknowledged and no program is connected to feed it. While a program
/// is connected, it stays open however long between records.
const IDLE_CLOSE: Duration = Duration::from_secs(30);
/// Records sent and not acknowledged at most, by number and by bytes,
/// before waiting.
const WINDOW: u64 = 100_000;
const WINDOW_BYTES: u64 = 64 << 20;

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

    /// One session: offers `files`, oldest first.
    async fn deliver_stream(
        &self,
        w: &Watch,
        files: Vec<Waiting>,
        hashes: &mut HashMap<PathBuf, (u64, i64, String)>,
        skipped: &mut HashSet<(PathBuf, u64, i64)>,
        from: From<'_>,
    ) -> Result<()> {
        let mut s = self.open_service(&w.device, SERVICE, Flow::Any).await?;
        wire::write(
            &mut s,
            &Up::Open {
                name: w.name.clone(),
                content: Content::Files { every: w.every },
            },
        )
        .await?;
        match wire::read::<_, Down>(&mut s).await? {
            Down::Opened { .. } => {}
            Down::Refused { why } => return Err(Refused(why).into()),
            other => bail!("unexpected {other:?}"),
        }
        let uploading = matches!(from, From::Upload(_));
        if !uploading {
            update(&self.home, &w.name, |s| {
                s.connected = true;
                s.last_error = None;
            });
        }
        // Files deleted to make room, which the receiver hasn't heard of.
        let (lists, total) = super::room::unreported(&self.home, &w.name, 200);
        if !uploading && !lists.is_empty() {
            for files in lists {
                wire::write(&mut s, &Up::Lost { files }).await?;
            }
            super::room::reported(&self.home, &w.name, total)?;
        }
        let mut pace = Pace::new(rate_of(self, &w.name));
        let clock = Clock::here(w.gps_clock);
        let mut files = files;
        loop {
            for f in std::mem::take(&mut files).into_iter().take(BATCH) {
                let _sending = f.mem.is_none().then(|| Sending::new(&f.abs));
                // Changed since the scan: next time.
                if f.mem.is_none() {
                    let Ok(m) = std::fs::metadata(&f.abs) else {
                        continue;
                    };
                    if m.len() != f.size || mtime_ms(&m) != f.mtime_ms {
                        continue;
                    }
                }
                let hash = match (&f.mem, hashes.get(&f.abs)) {
                    (Some(item), _) => {
                        let (data, len) = (item.data.clone(), item.len);
                        tokio::task::spawn_blocking(move || data.hash(len)).await??
                    }
                    (None, Some((size, mtime, h))) if (*size, *mtime) == (f.size, f.mtime_ms) => {
                        h.clone()
                    }
                    _ => {
                        let abs = f.abs.clone();
                        let h =
                            tokio::task::spawn_blocking(move || super::receive::hash_file(&abs))
                                .await??;
                        hashes.insert(f.abs.clone(), (f.size, f.mtime_ms, h.clone()));
                        h
                    }
                };
                let offer = Offer {
                    path: f.rel.clone(),
                    size: f.size,
                    mtime_ms: f.mtime_ms,
                    time_ms: f.mtime_ms,
                    clock: f.mem.as_ref().map_or(clock, |m| m.clock),
                    hash,
                };
                wire::write(&mut s, &Up::Offer(offer)).await?;
                let reply = match wire::read::<_, Down>(&mut s).await? {
                    Down::From { offset } if offset <= f.size && f.mem.is_some() => {
                        let Some(item) = &f.mem else { bail!("no data") };
                        let mut at = offset;
                        while at < f.size {
                            let (data, n) =
                                (item.data.clone(), (f.size - at).min(256 << 10) as usize);
                            let chunk =
                                tokio::task::spawn_blocking(move || data.read_at(at, n)).await??;
                            if chunk.is_empty() {
                                bail!("{} shrank while being sent", f.rel);
                            }
                            let n = chunk.len() as u64;
                            s.write_bytes(chunk).await?;
                            at += n;
                            pace.after(n).await;
                        }
                        s.flush().await?;
                        wire::read::<_, Down>(&mut s).await?
                    }
                    Down::From { offset } if offset <= f.size => {
                        let mut file = tokio::fs::File::open(&f.abs).await?;
                        file.seek(std::io::SeekFrom::Start(offset)).await?;
                        let mut file = file.take(f.size - offset);
                        let mut buf = vec![0; 256 << 10];
                        let mut sent = 0;
                        loop {
                            let n = file.read(&mut buf).await?;
                            if n == 0 {
                                break;
                            }
                            s.write_all(&buf[..n]).await?;
                            sent += n as u64;
                            pace.after(n as u64).await;
                        }
                        if sent != f.size - offset {
                            bail!("{} shrank while being sent", f.rel);
                        }
                        s.flush().await?;
                        wire::read::<_, Down>(&mut s).await?
                    }
                    other => other,
                };
                match reply {
                    Down::Have | Down::Ack => {
                        hashes.remove(&f.abs);
                        match (&f.mem, from) {
                            (Some(item), From::Outbox(ob)) => ob.remove_file(item.id),
                            (_, From::Upload(u)) => {
                                let mut u = u.locked();
                                u.files.insert(f.rel.clone());
                                u.bytes += f.size;
                                continue;
                            }
                            _ => self.sent(w, &f)?,
                        }
                        update(&self.home, &w.name, |s| {
                            s.delivered += 1;
                            s.last_delivery_ms = chrono::Utc::now().timestamp_millis();
                            s.backlog_files = s.backlog_files.saturating_sub(1);
                            s.backlog_bytes = s.backlog_bytes.saturating_sub(f.size);
                        });
                    }
                    Down::Fail { why, retry: false } if uploading => {
                        return Err(Refused(format!("{}: {why}", f.rel)).into());
                    }
                    Down::Fail { why, retry: false } => {
                        log::warn!("stream {}: {} refused: {why}", w.name, f.rel);
                        match (&f.mem, from) {
                            (Some(item), From::Outbox(ob)) => ob.remove_file(item.id),
                            _ => {
                                skipped.insert((f.abs.clone(), f.size, f.mtime_ms));
                            }
                        }
                    }
                    Down::Fail { why, retry: true } => bail!("{}: {why}", f.rel),
                    other => bail!("unexpected {other:?}"),
                }
            }
            // A program's stream stays open for its next files while the
            // program is connected (see `deliver_records`).
            let From::Outbox(ob) = from else { break };
            while ob.fed() && files.is_empty() {
                let _ = tokio::time::timeout(Duration::from_secs(2), ob.arrived.notified()).await;
                let w2 = w.clone();
                files = tokio::task::spawn_blocking(move || scan(&w2))
                    .await
                    .unwrap_or_default();
                files.retain(|f| !skipped.contains(&(f.abs.clone(), f.size, f.mtime_ms)));
                files.extend(ob.files().into_iter().map(Waiting::in_memory));
            }
            if files.is_empty() {
                break;
            }
        }
        wire::write(&mut s, &Up::Done).await?;
        s.finish().await;
        Ok(())
    }

    /// Sends the files of `w`'s folder once, and keeps them: every file is
    /// confirmed by the receiver when this returns. It goes on after a lost
    /// connection, and ends when the receiver refuses the stream or a file.
    /// `progress` is told what has been done, of how many files and bytes.
    pub async fn upload(
        &self,
        w: &Watch,
        mut progress: impl FnMut(&Uploaded, u64, u64),
    ) -> Result<Uploaded> {
        let files = {
            let w = w.clone();
            tokio::task::spawn_blocking(move || scan(&w)).await?
        };
        if files.is_empty() {
            bail!("{} has no files", w.folder.display());
        }
        let bytes = files.iter().map(|f| f.size).sum();
        let count = files.len() as u64;
        let done = Mutex::new(Uploaded::default());
        let (mut hashes, mut skipped) = (HashMap::new(), HashSet::new());
        let mut backoff = 1;
        loop {
            let before = done.locked().files.len();
            let left: Vec<Waiting> = {
                let u = done.locked();
                let all = files.iter().filter(|f| !u.files.contains(&f.rel));
                all.cloned().collect()
            };
            if left.is_empty() {
                return Ok(done.locked().clone());
            }
            let mut session = std::pin::pin!(self.deliver_stream(
                w,
                left,
                &mut hashes,
                &mut skipped,
                From::Upload(&done)
            ));
            let result = loop {
                tokio::select! {
                    r = &mut session => break r,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {
                        progress(&done.locked().clone(), count, bytes);
                    }
                }
            };
            progress(&done.locked().clone(), count, bytes);
            match result {
                // A file that changed since it was listed is never offered.
                Ok(()) if done.locked().files.len() == before => {
                    bail!("files in {} are changing", w.folder.display());
                }
                Ok(()) => backoff = 1,
                Err(e) if e.is::<Refused>() => return Err(e),
                Err(e) => {
                    log::info!("upload {}: {e:#}; again in {backoff} s", w.name);
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }

    /// The receiver has `f`: deleted, or moved to the folder of sent files.
    fn sent(&self, w: &Watch, f: &Waiting) -> Result<()> {
        match &w.sent {
            None => std::fs::remove_file(&f.abs)?,
            Some(dir) => {
                let dest = dir.join(f.rel.split('/').collect::<PathBuf>());
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                if std::fs::rename(&f.abs, &dest).is_err() {
                    std::fs::copy(&f.abs, &dest)?;
                    std::fs::remove_file(&f.abs)?;
                }
            }
        }
        Ok(())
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

    /// One session of records: batches out, acknowledgements in. It ends
    /// once everything is acknowledged and nothing new came for a while.
    async fn deliver_records(&self, ob: &Arc<Outbox>) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let name = ob.def.name.clone();
        let mut s = self.open_service(&ob.device, SERVICE, Flow::Any).await?;
        wire::write(
            &mut s,
            &Up::Open {
                name: name.clone(),
                content: ob.def.content.clone(),
            },
        )
        .await?;
        let last = match wire::read::<_, Down>(&mut s).await? {
            Down::Opened { last } => last.unwrap_or(0),
            Down::Refused { why } => bail!("refused: {why}"),
            other => bail!("unexpected {other:?}"),
        };
        ob.ack(last)?;
        update(&self.home, &name, |s| {
            s.connected = true;
            s.last_error = None;
        });
        let acked = Arc::new(AtomicU64::new(last));
        let (mut rd, mut wr) = tokio::io::split(s);
        // Acknowledgements, as they come.
        let reader = {
            let (ob, acked, home, name) =
                (ob.clone(), acked.clone(), self.home.clone(), name.clone());
            tokio::spawn(async move {
                loop {
                    match wire::read::<_, Down>(&mut rd).await {
                        Ok(Down::Acked { through }) => {
                            acked.fetch_max(through, Ordering::Relaxed);
                            if let Err(e) = ob.ack(through) {
                                return (rd, Err::<(), anyhow::Error>(e));
                            }
                            // What still waits, as it shrinks (not only as the
                            // connection began: a backlog showed as waiting
                            // after it was delivered).
                            let held = ob.held();
                            update(&home, &name, |s| {
                                s.delivered = through;
                                s.last_delivery_ms = chrono::Utc::now().timestamp_millis();
                                s.backlog_files = held.memory_items + held.disk_records;
                                s.backlog_bytes = held.memory_bytes + held.disk_bytes;
                                s.dropped = held.dropped;
                            });
                            ob.arrived.notify_one();
                        }
                        Ok(other) => return (rd, Err(anyhow::anyhow!("unexpected {other:?}"))),
                        Err(e) => return (rd, Err(e)),
                    }
                }
            })
        };
        let mut sent = last;
        ob.set_sent(sent);
        let mut pace = Pace::new(rate_of(self, &name));
        // Records in flight: (last number of a batch, its bytes).
        let mut flight: std::collections::VecDeque<(u64, u64)> = Default::default();
        let mut flight_bytes = 0u64;
        let mut idle_since = std::time::Instant::now();
        let result: Result<()> = loop {
            if reader.is_finished() {
                break Err(anyhow::anyhow!("the receiver disconnected"));
            }
            for (from, to) in ob.take_dropped() {
                wire::write(&mut wr, &Up::Dropped { from, to }).await?;
            }
            let acked_now = acked.load(Ordering::Relaxed);
            while flight.front().is_some_and(|&(last, _)| last <= acked_now) {
                flight_bytes -= flight.pop_front().map_or(0, |(_, b)| b);
            }
            if sent.saturating_sub(acked_now) >= WINDOW || flight_bytes >= WINDOW_BYTES {
                let _ = tokio::time::timeout(Duration::from_secs(1), ob.arrived.notified()).await;
                continue;
            }
            let mut batch = ob.records_after(sent, BATCH_RECORDS, BATCH_BYTES)?;
            if batch.is_empty() {
                // Everything sent: done once acknowledged, quiet, and no
                // program is connected to feed more.
                if acked_now >= sent && !ob.fed() && idle_since.elapsed() > IDLE_CLOSE {
                    break Ok(());
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), ob.arrived.notified()).await;
                continue;
            }
            let size = |b: &[super::outbox::Rec]| b.iter().map(|r| r.data.len()).sum::<usize>();
            if batch.len() < BATCH_RECORDS && size(&batch) < BATCH_BYTES {
                // A moment for more, so records travel together.
                tokio::time::sleep(BATCH_WAIT).await;
                batch = ob.records_after(sent, BATCH_RECORDS, BATCH_BYTES)?;
            }
            idle_since = std::time::Instant::now();
            // Numbers in a row (a dropped range ends a batch).
            let first = batch[0].seq;
            let run: Vec<_> = batch
                .iter()
                .enumerate()
                .take_while(|(i, r)| r.seq == first + *i as u64)
                .map(|(_, r)| r.clone())
                .collect();
            let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut z, &super::outbox::encode_records(&run))?;
            let z = z.finish()?;
            wire::write(
                &mut wr,
                &Up::Batch {
                    first,
                    count: run.len() as u32,
                    bytes: z.len() as u32,
                },
            )
            .await?;
            wr.write_all(&z).await?;
            wr.flush().await?;
            sent = run.last().map_or(sent, |r| r.seq);
            ob.set_sent(sent);
            pace.after(z.len() as u64).await;
            let bytes = size(&run) as u64;
            flight.push_back((sent, bytes));
            flight_bytes += bytes;
        };
        wire::write(&mut wr, &Up::Done).await.ok();
        // The last acknowledgements before closing.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while acked.load(Ordering::Relaxed) < sent && !reader.is_finished() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        reader.abort();
        // Unacknowledged records are no longer in flight.
        ob.set_sent(0);
        if let Ok((rd, _)) = reader.await {
            rd.unsplit(wr).finish().await;
        }
        result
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
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_rate_limit_paces_what_is_sent() {
        let start = std::time::Instant::now();
        let mut pace = Pace::new(Some(1000));
        for _ in 0..4 {
            pace.after(128 << 10).await;
        }
        // 512 KiB at 1000 KiB/s: about half a second.
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(500), "{took:?}");
        assert!(took < Duration::from_millis(900), "{took:?}");
        let mut none = Pace::new(None);
        none.after(1 << 30).await;
    }

    #[test]
    fn scanning_takes_complete_visible_files_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path();
        std::fs::create_dir_all(f.join("sub")).unwrap();
        std::fs::create_dir_all(f.join("sent")).unwrap();
        let at = |p: &str, ms: u64| {
            std::fs::write(f.join(p), p).unwrap();
            let t = std::time::UNIX_EPOCH + Duration::from_millis(ms);
            std::fs::File::options()
                .write(true)
                .open(f.join(p))
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        at("b.fits", 2_000);
        at("sub/a.fits", 1_000);
        at(".b.fits.tmp", 500);
        at("sent/old.fits", 100);
        std::fs::write(f.join("fresh.fits"), b"x").unwrap();
        let w = Watch {
            device: "d".into(),
            name: "camera".into(),
            folder: f.to_path_buf(),
            every: Default::default(),
            sent: Some(f.join("sent")),
            gps_clock: false,
            settle_seconds: 5,
        };
        let rels: Vec<String> = scan(&w).into_iter().map(|x| x.rel).collect();
        assert_eq!(rels, ["sub/a.fits", "b.fits"]);
    }
}
