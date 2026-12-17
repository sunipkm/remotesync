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

use super::wire::{self, Content, Down, Offer, Up};
use super::{Clock, SERVICE, Watch};
use crate::Locked;
use crate::node::Node;
use crate::service::Flow;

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

/// A complete file in a watched folder.
#[derive(Debug, Clone)]
struct Waiting {
    abs: PathBuf,
    /// `/`-separated, relative to the folder.
    rel: String,
    size: u64,
    mtime_ms: i64,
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
                for w in watches {
                    if running.contains_key(&w.name) {
                        continue;
                    }
                    let task = node.rt.spawn(node.clone().run_watch(w.clone()));
                    running.insert(w.name.clone(), (w, task.abort_handle()));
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
            if files.is_empty() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let result = self
                .deliver_stream(&w, files, &mut hashes, &mut skipped)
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
    ) -> Result<()> {
        let mut s = self.open_service(&w.device, SERVICE, Flow::Any).await?;
        wire::write(
            &mut s,
            &Up::Open {
                name: w.name.clone(),
                content: Content::Files,
                every: w.every,
            },
        )
        .await?;
        match wire::read::<_, Down>(&mut s).await? {
            Down::Opened => {}
            Down::Refused { why } => bail!("refused: {why}"),
            other => bail!("unexpected {other:?}"),
        }
        update(&self.home, &w.name, |s| {
            s.connected = true;
            s.last_error = None;
        });
        let clock = Clock::here(w.gps_clock);
        for f in files.into_iter().take(BATCH) {
            // Changed since the scan: next time.
            let Ok(m) = std::fs::metadata(&f.abs) else {
                continue;
            };
            if m.len() != f.size || mtime_ms(&m) != f.mtime_ms {
                continue;
            }
            let hash = match hashes.get(&f.abs) {
                Some((size, mtime, h)) if (*size, *mtime) == (f.size, f.mtime_ms) => h.clone(),
                _ => {
                    let abs = f.abs.clone();
                    let h = tokio::task::spawn_blocking(move || super::receive::hash_file(&abs))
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
                clock,
                hash,
            };
            wire::write(&mut s, &Up::Offer(offer)).await?;
            let reply = match wire::read::<_, Down>(&mut s).await? {
                Down::From { offset } if offset <= f.size => {
                    let mut file = tokio::fs::File::open(&f.abs).await?;
                    file.seek(std::io::SeekFrom::Start(offset)).await?;
                    let sent = tokio::io::copy(&mut file.take(f.size - offset), &mut s).await?;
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
                    self.sent(w, &f)?;
                    update(&self.home, &w.name, |s| {
                        s.delivered += 1;
                        s.last_delivery_ms = chrono::Utc::now().timestamp_millis();
                        s.backlog_files = s.backlog_files.saturating_sub(1);
                        s.backlog_bytes = s.backlog_bytes.saturating_sub(f.size);
                    });
                }
                Down::Fail { why, retry: false } => {
                    log::warn!("stream {}: {} refused: {why}", w.name, f.rel);
                    skipped.insert((f.abs.clone(), f.size, f.mtime_ms));
                }
                Down::Fail { why, retry: true } => bail!("{}: {why}", f.rel),
                other => bail!("unexpected {other:?}"),
            }
        }
        wire::write(&mut s, &Up::Done).await?;
        s.finish().await;
        Ok(())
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

fn mtime_ms(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// The folder's complete files, oldest first: not hidden (a leading dot,
/// as rsync's temporary files), unchanged for `settle_seconds`, outside
/// the folder of sent files.
fn scan(w: &Watch) -> Vec<Waiting> {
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
