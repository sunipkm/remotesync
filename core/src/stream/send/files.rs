//! Sending files, from a watched folder, a program or an upload: each is
//! offered, and let go only once the receiver has it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::status::update;
use super::{BACKOFF_MAX, Pace, Waiting, mtime_ms, rate_of, scan};
use crate::Locked;
use crate::node::Node;
use crate::service::Flow;
use crate::stream::outbox::Outbox;
use crate::stream::wire::{Content, Down, Offer, Up};
use crate::stream::{Clock, SERVICE, Watch, wire};
use crate::transport::Stream;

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
pub(super) enum From<'a> {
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

/// The files being sent now, which making room leaves alone.
static SENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(in crate::stream) fn is_sending(p: &Path) -> bool {
    SENDING.locked().iter().any(|x| x == p)
}

/// Marks a file as being sent, while it lives.
struct Sending(PathBuf);

impl Sending {
    pub(super) fn new(p: &Path) -> Sending {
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

impl Node {
    /// One session: offers `files`, oldest first.
    pub(super) async fn deliver_stream(
        &self,
        w: &Watch,
        files: Vec<Waiting>,
        hashes: &mut HashMap<PathBuf, (u64, i64, String)>,
        skipped: &mut HashSet<(PathBuf, u64, i64)>,
        from: From<'_>,
    ) -> Result<()> {
        let mut s = self.open_files(w).await?;
        let uploading = matches!(from, From::Upload(_));
        if !uploading {
            update(&self.home, &w.name, |s| {
                s.connected = true;
                s.last_error = None;
            });
        }
        // Files deleted to make room, which the receiver hasn't heard of.
        let (lists, total) = crate::stream::room::unreported(&self.home, &w.name, 200);
        if !uploading && !lists.is_empty() {
            for files in lists {
                wire::write(&mut s, &Up::Lost { files }).await?;
            }
            crate::stream::room::reported(&self.home, &w.name, total)?;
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
                let hash = hash_of(&f, hashes).await?;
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
                        send_memory(&mut s, &f, offset, &mut pace).await?;
                        wire::read::<_, Down>(&mut s).await?
                    }
                    Down::From { offset } if offset <= f.size => {
                        send_file(&mut s, &f, offset, &mut pace).await?;
                        wire::read::<_, Down>(&mut s).await?
                    }
                    other => other,
                };
                self.replied(w, &f, reply, hashes, skipped, from)?;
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

    /// Opens the stream `w` to its device, for files.
    async fn open_files(&self, w: &Watch) -> Result<Stream> {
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
        Ok(s)
    }

    /// Follows the receiver's last word on `f`: a file it has is let go (see
    /// [`From`]), one it refuses for good is not offered again.
    fn replied(
        &self,
        w: &Watch,
        f: &Waiting,
        reply: Down,
        hashes: &mut HashMap<PathBuf, (u64, i64, String)>,
        skipped: &mut HashSet<(PathBuf, u64, i64)>,
        from: From<'_>,
    ) -> Result<()> {
        match reply {
            Down::Have | Down::Ack => {
                hashes.remove(&f.abs);
                match (&f.mem, from) {
                    (Some(item), From::Outbox(ob)) => ob.remove_file(item.id),
                    (_, From::Upload(u)) => {
                        let mut u = u.locked();
                        u.files.insert(f.rel.clone());
                        u.bytes += f.size;
                        return Ok(());
                    }
                    _ => self.sent(w, f)?,
                }
                update(&self.home, &w.name, |s| {
                    s.delivered += 1;
                    s.last_delivery_ms = chrono::Utc::now().timestamp_millis();
                    s.backlog_files = s.backlog_files.saturating_sub(1);
                    s.backlog_bytes = s.backlog_bytes.saturating_sub(f.size);
                });
            }
            Down::Fail { why, retry: false } if matches!(from, From::Upload(_)) => {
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
    pub(super) fn sent(&self, w: &Watch, f: &Waiting) -> Result<()> {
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

/// A file's hash: the one computed before (`hashes`), unless it changed.
async fn hash_of(f: &Waiting, hashes: &mut HashMap<PathBuf, (u64, i64, String)>) -> Result<String> {
    Ok(match (&f.mem, hashes.get(&f.abs)) {
        (Some(item), _) => {
            let (data, len) = (item.data.clone(), item.len);
            tokio::task::spawn_blocking(move || data.hash(len)).await??
        }
        (None, Some((size, mtime, h))) if (*size, *mtime) == (f.size, f.mtime_ms) => h.clone(),
        _ => {
            let abs = f.abs.clone();
            let h = tokio::task::spawn_blocking(move || crate::stream::receive::hash_file(&abs))
                .await??;
            hashes.insert(f.abs.clone(), (f.size, f.mtime_ms, h.clone()));
            h
        }
    })
}

/// Sends a file held in memory, from `offset`.
async fn send_memory(s: &mut Stream, f: &Waiting, offset: u64, pace: &mut Pace) -> Result<()> {
    let Some(item) = &f.mem else { bail!("no data") };
    let mut at = offset;
    while at < f.size {
        let (data, n) = (item.data.clone(), (f.size - at).min(256 << 10) as usize);
        let chunk = tokio::task::spawn_blocking(move || data.read_at(at, n)).await??;
        if chunk.is_empty() {
            bail!("{} shrank while being sent", f.rel);
        }
        let n = chunk.len() as u64;
        s.write_bytes(chunk).await?;
        at += n;
        pace.after(n).await;
    }
    s.flush().await?;
    Ok(())
}

/// Sends a file of the folder, from `offset`.
async fn send_file(s: &mut Stream, f: &Waiting, offset: u64, pace: &mut Pace) -> Result<()> {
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
        s.write_all(buf.get(..n).unwrap_or_default()).await?;
        sent += n as u64;
        pace.after(n as u64).await;
    }
    if sent != f.size - offset {
        bail!("{} shrank while being sent", f.rel);
    }
    s.flush().await?;
    Ok(())
}
