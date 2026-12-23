//! The rsync-style transfer engine, shared by push (local sender, remote
//! receiver) and pull (remote sender, local receiver).
//!
//! 1. The sender streams a manifest (paths, sizes, mtimes, modes).
//! 2. The receiver quick-checks each file against its own copy (same size
//!    and mtime → skip, like rsync's default) and, *concurrently with
//!    receiving data*, sends one "need" per out-of-date file:
//!    - `NeedFull` when it has no copy;
//!    - `NeedDelta` with an rsync signature (rolling checksum + MD4 per
//!      block, via `fast_rsync`) for files up to [`DELTA_MAX`], so
//!      insertions and deletions anywhere in the file are cheap;
//!    - `NeedBlocks` with per-block BLAKE3 hashes for larger files, which
//!      can be done streaming in constant memory (catches in-place edits
//!      and appends, the common case for big files).
//! 3. The sender answers each need in order. Every file ends with the
//!    BLAKE3 of the sender's full content; the receiver verifies it
//!    before atomically renaming its temp file into place. (`fast_rsync`'s
//!    MD4 alone is not collision-safe, so this check is what makes delta
//!    transfers trustworthy.)
//! 4. Directory mtimes/modes are applied last, then the optional
//!    `--delete` pass removes receiver files missing from the manifest,
//!    scoped to the transferred top-level directories only.

use crate::Locked;
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::fsutil::{self, Manifest};
use crate::protocol::{CHUNK, EntryKind, FileEntry, Msg, Summary, XferMode, expect_msg, write_msg};

/// Files up to this size use rolling-checksum deltas (held in memory).
pub const DELTA_MAX: u64 = 128 * 1024 * 1024;
const MANIFEST_BATCH: usize = 512;

/// Why a transfer stopped early, as opposed to failing.
#[derive(Debug, thiserror::Error)]
pub enum Abort {
    #[error("cancelled")]
    Local,
    #[error("cancelled by the other device")]
    Remote,
}

/// Reads the next message, returning early if the user cancels and
/// turning the peer's `Cancelled` into [`Abort::Remote`].
pub async fn recv<R: AsyncRead + Unpin>(r: &mut R, prog: &Progress) -> Result<Msg> {
    tokio::select! {
        m = expect_msg(r) => match m? {
            Msg::Cancelled => Err(Abort::Remote.into()),
            m => Ok(m),
        },
        _ = prog.wait_cancelled() => Err(Abort::Local.into()),
    }
}

/// Best effort: tell the peer we cancelled, so it can say so instead of
/// reporting a dropped connection.
async fn notify_cancel<W: AsyncWrite + Unpin>(w: &mut W) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        write_msg(w, &Msg::Cancelled),
    )
    .await;
}

/// Live progress for one transfer, shared with the UI.
#[derive(Default)]
pub struct Progress {
    pub total_files: AtomicU64,
    pub total_bytes: AtomicU64,
    pub done_files: AtomicU64,
    pub done_bytes: AtomicU64,
    pub current: Mutex<String>,
    pub cancelled: AtomicBool,
    /// When data started flowing, and when the transfer ended.
    span: Mutex<(Option<Instant>, Option<Instant>)>,
    /// Recent (time, done_bytes) samples for the live rate.
    samples: Mutex<VecDeque<(Instant, u64)>>,
}

/// Window for the live transfer rate: long enough to smooth over bursts
/// (per-file setup, delta computation), short enough to track changes.
const RATE_WINDOW: Duration = Duration::from_secs(3);

impl Progress {
    pub fn mark_started(&self) {
        let mut span = self.span.locked();
        if span.0.is_none() {
            span.0 = Some(Instant::now());
        }
    }

    pub fn mark_ended(&self) {
        self.span.locked().1 = Some(Instant::now());
    }

    /// Current rate in bytes/s over the last few seconds. `None` until
    /// there's enough history to say. Call it regularly (each UI frame or
    /// progress tick): calls are what record the samples.
    pub fn rate(&self) -> Option<f64> {
        let now = Instant::now();
        let done = self.done_bytes.load(Ordering::Relaxed);
        let mut q = self.samples.locked();
        if q.back()
            .is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(200))
        {
            q.push_back((now, done));
        }
        while q.len() > 2
            && q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
        {
            q.pop_front();
        }
        let (t0, b0) = *q.front()?;
        let dt = now.duration_since(t0).as_secs_f64();
        if dt < 0.5 {
            return None;
        }
        Some(done.saturating_sub(b0) as f64 / dt)
    }

    /// Estimated time left at the current rate.
    pub fn eta(&self) -> Option<Duration> {
        let rate = self.rate()?;
        if rate < 1.0 {
            return None;
        }
        let left = self
            .total_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(self.done_bytes.load(Ordering::Relaxed));
        Some(Duration::from_secs_f64(left as f64 / rate))
    }

    /// Average rate over the whole transfer, once it has ended.
    pub fn average_rate(&self) -> Option<f64> {
        let (Some(start), Some(end)) = *self.span.locked() else {
            return None;
        };
        let secs = end.duration_since(start).as_secs_f64();
        (secs > 0.05).then(|| self.done_bytes.load(Ordering::Relaxed) as f64 / secs)
    }

    /// How long data was flowing (start to end, or to now).
    pub fn elapsed(&self) -> Option<Duration> {
        let (start, end) = *self.span.locked();
        Some(end.unwrap_or_else(Instant::now).duration_since(start?))
    }

    fn set_current(&self, s: &str) {
        *self.current.locked() = s.to_string();
    }
    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(Abort::Local.into());
        }
        Ok(())
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    async fn wait_cancelled(&self) {
        while !self.is_cancelled() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    pub fn fraction(&self) -> f32 {
        let total = self.total_bytes.load(Ordering::Relaxed);
        if total == 0 {
            let tf = self.total_files.load(Ordering::Relaxed);
            if tf == 0 {
                return 0.0;
            }
            return self.done_files.load(Ordering::Relaxed) as f32 / tf as f32;
        }
        (self.done_bytes.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32
    }
}

// ───────────────────────────── sender ─────────────────────────────

/// Borrows the stream so the caller can close it gracefully afterwards,
/// whatever the outcome.
pub async fn send<S>(stream: &mut S, manifest: Manifest, prog: Arc<Progress>) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let res = send_inner(stream, manifest, &prog).await;
    if res.is_err() && prog.is_cancelled() {
        notify_cancel(stream).await;
    }
    res
}

async fn send_inner<S>(stream: &mut S, manifest: Manifest, prog: &Progress) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for batch in manifest.entries.chunks(MANIFEST_BATCH) {
        write_msg(&mut *stream, &Msg::Entries(batch.to_vec())).await?;
    }
    write_msg(&mut *stream, &Msg::EntriesEnd).await?;

    let mut bytes_sent = 0u64;
    loop {
        prog.check()?;
        match recv(&mut *stream, prog).await? {
            Msg::Plan { files, bytes } => {
                prog.total_files.store(files, Ordering::Relaxed);
                prog.total_bytes.store(bytes, Ordering::Relaxed);
                prog.mark_started();
            }
            Msg::NeedFull { idx } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_full(&mut *stream, idx, entry, local, prog).await?;
            }
            Msg::NeedDelta { idx, signature } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_delta(&mut *stream, idx, local, signature).await?;
                finish_file(prog, entry.size);
            }
            Msg::NeedBlocks {
                idx,
                block_size,
                hashes,
            } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_blocks(
                    &mut *stream,
                    idx,
                    entry.size,
                    local,
                    block_size,
                    &hashes,
                    prog,
                )
                .await?;
            }
            Msg::NeedsEnd => break,
            other => bail!("unexpected message from receiver: {other:?}"),
        }
    }
    write_msg(&mut *stream, &Msg::Done).await?;
    match recv(&mut *stream, prog).await? {
        Msg::Summary(mut s) => {
            s.bytes_sent = s.bytes_sent.max(bytes_sent);
            Ok(s)
        }
        other => bail!("expected summary, got {other:?}"),
    }
}

fn lookup(m: &Manifest, idx: u32) -> Result<(&FileEntry, &Path)> {
    let i = idx as usize;
    match (m.entries.get(i), m.local.get(i)) {
        (Some(e), Some(l)) if e.kind == EntryKind::File => Ok((e, l.as_path())),
        _ => bail!("receiver asked for invalid entry {idx}"),
    }
}

fn finish_file(prog: &Progress, size: u64) {
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    prog.done_bytes.fetch_add(size, Ordering::Relaxed);
}

async fn send_full<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    entry: &FileEntry,
    local: &Path,
    prog: &Progress,
) -> Result<u64> {
    let mut file = match tokio::fs::File::open(local).await {
        Ok(f) => f,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            finish_file(prog, entry.size);
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Full,
        },
    )
    .await?;
    let mut hasher = blake3::Hasher::new();
    let mut sent = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        prog.check()?;
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        write_msg(stream, &Msg::Data(buf[..n].to_vec())).await?;
        sent += n as u64;
        prog.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    write_msg(
        stream,
        &Msg::FileEnd {
            hash: *hasher.finalize().as_bytes(),
        },
    )
    .await?;
    // Reconcile progress if the file changed size since the manifest.
    if entry.size > sent {
        prog.done_bytes
            .fetch_add(entry.size - sent, Ordering::Relaxed);
    }
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    Ok(sent)
}

async fn send_delta<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    local: &Path,
    signature: Vec<u8>,
) -> Result<u64> {
    let local = local.to_path_buf();
    let computed = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, [u8; 32])> {
        let data = std::fs::read(&local)?;
        let sig = fast_rsync::Signature::deserialize(signature)
            .map_err(|e| anyhow!("bad signature from receiver: {e}"))?;
        let mut delta = Vec::new();
        fast_rsync::diff(&sig.index(), &data, &mut delta)
            .map_err(|e| anyhow!("computing delta: {e}"))?;
        Ok((delta, *blake3::hash(&data).as_bytes()))
    })
    .await?;
    let (delta, hash) = match computed {
        Ok(v) => v,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Delta,
        },
    )
    .await?;
    for chunk in delta.chunks(CHUNK) {
        write_msg(stream, &Msg::Data(chunk.to_vec())).await?;
    }
    write_msg(stream, &Msg::FileEnd { hash }).await?;
    Ok(delta.len() as u64)
}

/// Sends the blocks that differ from the receiver's `hashes`. Progress
/// advances per block, sent or not: a resumed multi-GB file would
/// otherwise sit at 0% until it's done.
#[allow(clippy::too_many_arguments)]
async fn send_blocks<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    size: u64,
    local: &Path,
    block_size: u32,
    hashes: &[[u8; 32]],
    prog: &Progress,
) -> Result<u64> {
    if block_size == 0 || block_size > 64 * 1024 * 1024 {
        bail!("receiver sent an invalid block size {block_size}");
    }
    let mut file = match tokio::fs::File::open(local).await {
        Ok(f) => f,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            finish_file(prog, size);
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Blocks,
        },
    )
    .await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; block_size as usize];
    let mut offset = 0u64;
    let mut sent = 0u64;
    let mut i = 0usize;
    loop {
        prog.check()?;
        let n = read_full(&mut file, &mut buf).await?;
        if n == 0 {
            break;
        }
        let block = &buf[..n];
        hasher.update(block);
        let same = hashes
            .get(i)
            .is_some_and(|h| h == blake3::hash(block).as_bytes());
        if !same {
            for (j, piece) in block.chunks(CHUNK).enumerate() {
                write_msg(
                    stream,
                    &Msg::Block {
                        offset: offset + (j * CHUNK) as u64,
                        data: piece.to_vec(),
                    },
                )
                .await?;
            }
            sent += n as u64;
        }
        offset += n as u64;
        let counted = offset.min(size);
        prog.done_bytes
            .fetch_add(counted - (offset - n as u64).min(size), Ordering::Relaxed);
        i += 1;
        if n < buf.len() {
            break;
        }
    }
    write_msg(
        stream,
        &Msg::FileEnd {
            hash: *hasher.finalize().as_bytes(),
        },
    )
    .await?;
    // The file may have shrunk or grown since the manifest.
    prog.done_bytes
        .fetch_add(size.saturating_sub(offset), Ordering::Relaxed);
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    Ok(sent)
}

async fn read_full<R: AsyncRead + Unpin>(r: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

// ──────────────────────────── receiver ────────────────────────────

#[derive(Debug, Clone, Copy)]
enum Need {
    Full,
    Delta,
    Blocks,
}

/// What a transfer created on the receiving side, so an interrupted one
/// can be discarded (see [`Journal::discard`]). Files that already existed
/// and were updated are never listed: discarding never deletes them.
#[derive(Debug, Default)]
pub struct Journal {
    pub created_files: Vec<PathBuf>,
    pub created_dirs: Vec<PathBuf>,
    /// Partially received files kept for resuming.
    pub partials: Vec<PathBuf>,
    /// Top-level names used for this transfer's items when they had to be
    /// renamed (`Photos` → `Photos (2)`), so a resumed transfer continues
    /// into the same folder instead of starting a third copy.
    pub roots: std::collections::HashMap<String, String>,
    /// Every file this transfer wrote here, new or replaced (complete
    /// files only), in the order they arrived.
    pub received: Vec<PathBuf>,
}

impl Journal {
    pub fn is_empty(&self) -> bool {
        self.created_files.is_empty() && self.created_dirs.is_empty() && self.partials.is_empty()
    }

    /// Removes everything this transfer created; returns how many items
    /// were removed. Folders are only removed if empty (something else may
    /// have been put in them meanwhile).
    pub fn discard(&mut self) -> usize {
        self.roots.clear();
        let mut n = 0;
        for f in self.created_files.drain(..).chain(self.partials.drain(..)) {
            if std::fs::remove_file(&f).is_ok() {
                n += 1;
            }
        }
        for d in self.created_dirs.drain(..).rev() {
            if std::fs::remove_dir(&d).is_ok() {
                n += 1;
            }
        }
        n
    }
}

/// Where an interrupted file's data is kept until the transfer is resumed
/// (or discarded): next to its destination, hidden.
pub fn partial_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}{}", fsutil::PARTIAL_SUFFIX))
}

pub struct ReceiveOptions {
    pub dest: PathBuf,
    pub delete: bool,
    /// Records what's created, for discarding an interrupted transfer.
    pub journal: Arc<Mutex<Journal>>,
    /// AirDrop-style drops into a default folder (Downloads) must never
    /// clobber what's already there: rename incoming top-level items that
    /// collide (`photo (2).jpg`). Explicit-destination syncs leave this off
    /// to get rsync's update-in-place semantics.
    pub rename_existing_roots: bool,
    /// With `delete`: never remove files matched by `.gitignore` rules
    /// found here (rsync's `--filter=':- .gitignore'` protects them too).
    pub protect_ignored: bool,
}

/// Borrows the stream so the caller can close it gracefully afterwards,
/// whatever the outcome.
pub async fn receive<S>(
    stream: &mut S,
    opts: ReceiveOptions,
    prog: Arc<Progress>,
) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let res = receive_inner(stream, opts, &prog).await;
    if res.is_err() && prog.is_cancelled() {
        notify_cancel(stream).await;
    }
    res
}

async fn receive_inner<S>(stream: &mut S, opts: ReceiveOptions, prog: &Progress) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    std::fs::create_dir_all(&opts.dest)
        .with_context(|| format!("creating {}", opts.dest.display()))?;

    let mut entries: Vec<FileEntry> = Vec::new();
    loop {
        match recv(&mut rd, prog).await? {
            Msg::Entries(batch) => entries.extend(batch),
            Msg::EntriesEnd => break,
            other => bail!("expected manifest, got {other:?}"),
        }
    }
    if opts.rename_existing_roots {
        let mut journal = opts.journal.locked();
        rename_roots(&opts.dest, &mut entries, &mut journal.roots);
    }

    // Path checks, folder creation and the quick check touch every file:
    // slow on big trees (and on Windows, where metadata calls are costly).
    // Off the async threads, so the connection keeps being serviced.
    let (entries, targets, needs, bases, plan_bytes, mut summary) = {
        let dest = opts.dest.clone();
        let journal = opts.journal.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut summary = Summary {
                files_total: entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64,
                ..Default::default()
            };

            // Resolve every path up front; anything unsafe or invalid on this OS is
            // skipped and counted as failed rather than aborting the transfer.
            let mut targets: Vec<Option<PathBuf>> = Vec::with_capacity(entries.len());
            for e in &entries {
                match fsutil::safe_join(&dest, &e.path) {
                    Ok(p) => targets.push(Some(p)),
                    Err(err) => {
                        log::warn!("skipping {}: {err}", e.path);
                        if e.kind == EntryKind::File {
                            summary.files_failed += 1;
                        }
                        targets.push(None);
                    }
                }
            }

            // Directories first (the manifest lists parents before children).
            for (e, t) in entries.iter().zip(&targets) {
                if let (EntryKind::Dir, Some(t)) = (e.kind, t) {
                    match std::fs::symlink_metadata(t) {
                        Ok(md) if !md.is_dir() => {
                            log::warn!("{} exists and is not a directory", t.display());
                            continue;
                        }
                        Ok(_) => {}
                        Err(_) => {
                            std::fs::create_dir_all(t)
                                .with_context(|| format!("creating {}", t.display()))?;
                            journal.locked().created_dirs.push(t.clone());
                        }
                    }
                }
            }

            // Quick check, rsync style: same size and mtime means up to date.
            let mut needs: Vec<(u32, Need)> = Vec::new();
            // The local file each delta/block transfer is computed against: the
            // existing destination, or a partial file left by an interrupted run
            // (that's what makes resuming cheap).
            let mut bases: std::collections::HashMap<u32, PathBuf> = Default::default();
            let mut plan_bytes = 0u64;
            for (i, (e, t)) in entries.iter().zip(&targets).enumerate() {
                let (EntryKind::File, Some(t)) = (e.kind, t) else {
                    continue;
                };
                let pick = |base_len: u64| {
                    if base_len == 0 || e.size == 0 {
                        Need::Full
                    } else if base_len <= DELTA_MAX && e.size <= DELTA_MAX {
                        Need::Delta
                    } else {
                        Need::Blocks
                    }
                };
                let need = match std::fs::symlink_metadata(t) {
                    Ok(md) if md.is_file() => {
                        if md.len() == e.size && fsutil::mtime(&md).0 == e.mtime_s {
                            continue;
                        }
                        bases.insert(i as u32, t.clone());
                        pick(md.len())
                    }
                    Ok(_) => {
                        log::warn!("{} is in the way (not a regular file)", t.display());
                        summary.files_failed += 1;
                        continue;
                    }
                    Err(_) => {
                        let partial = partial_path(t);
                        match std::fs::metadata(&partial) {
                            Ok(md) if md.is_file() && md.len() > 0 => {
                                log::debug!("resuming {} from {} bytes", e.path, md.len());
                                bases.insert(i as u32, partial);
                                pick(md.len())
                            }
                            _ => Need::Full,
                        }
                    }
                };
                plan_bytes += e.size;
                needs.push((i as u32, need));
            }
            Ok((entries, targets, needs, bases, plan_bytes, summary))
        })
        .await??
    };
    prog.total_files
        .store(needs.len() as u64, Ordering::Relaxed);
    prog.total_bytes.store(plan_bytes, Ordering::Relaxed);
    prog.mark_started();

    // Send needs concurrently with receiving data, so signature generation
    // for later files overlaps transfer of earlier ones.
    let entries = Arc::new(entries);
    let targets = Arc::new(targets);
    let writer = {
        let entries = entries.clone();
        let needs = needs.clone();
        let bases = bases.clone();
        let files = needs.len() as u64;
        async move {
            write_msg(
                &mut wr,
                &Msg::Plan {
                    files,
                    bytes: plan_bytes,
                },
            )
            .await?;
            for (idx, need) in needs {
                let msg = match need {
                    Need::Full => Msg::NeedFull { idx },
                    Need::Delta | Need::Blocks => {
                        let path = bases[&idx].clone();
                        let size = entries[idx as usize].size;
                        tokio::task::spawn_blocking(move || need_msg(idx, need, &path, size))
                            .await?
                            .unwrap_or(Msg::NeedFull { idx })
                    }
                };
                write_msg(&mut wr, &msg).await?;
            }
            write_msg(&mut wr, &Msg::NeedsEnd).await?;
            anyhow::Ok(wr)
        }
    };

    // Runs concurrently with `writer` (same task): data for early files
    // streams in while needs for later ones are still being computed.
    let reader = async {
        loop {
            prog.check()?;
            match recv(&mut rd, prog).await? {
                Msg::FileBegin { idx, mode } => {
                    let i = idx as usize;
                    let (Some(entry), Some(Some(target))) = (entries.get(i), targets.get(i)) else {
                        bail!("sender sent unknown entry {idx}");
                    };
                    if entry.kind != EntryKind::File || !needs.iter().any(|(n, _)| *n == idx) {
                        bail!("sender sent unrequested entry {idx}");
                    }
                    prog.set_current(&entry.path);
                    let base = bases.get(&idx).map(|b| b.as_path());
                    match receive_file(&mut rd, mode, entry, target, base, &opts.journal, prog)
                        .await?
                    {
                        Ok(wire) => {
                            summary.files_transferred += 1;
                            summary.bytes_sent += wire;
                            summary.bytes_logical += entry.size;
                        }
                        Err(e) => {
                            log::warn!("{}: {e}", entry.path);
                            summary.files_failed += 1;
                        }
                    }
                }
                Msg::FileFailed { idx, reason } => {
                    let name = entries
                        .get(idx as usize)
                        .map(|e| e.path.as_str())
                        .unwrap_or("?");
                    log::warn!("sender could not read {name}: {reason}");
                    summary.files_failed += 1;
                    prog.done_files.fetch_add(1, Ordering::Relaxed);
                }
                Msg::Done => break,
                other => bail!("unexpected message from sender: {other:?}"),
            }
        }
        anyhow::Ok(())
    };
    let (mut wr, ()) = tokio::try_join!(writer, reader)?;

    // Directory metadata last (writing files into them bumped their
    // mtimes), then the delete pass: both walk the tree, so off the async
    // threads like the planning.
    summary.deleted = {
        let (dest, delete, protect) = (opts.dest.clone(), opts.delete, opts.protect_ignored);
        let entries = entries.clone();
        let targets = targets.clone();
        tokio::task::spawn_blocking(move || {
            for (e, t) in entries.iter().zip(targets.iter()).rev() {
                if let (EntryKind::Dir, Some(t)) = (e.kind, t) {
                    apply_metadata(t, e);
                }
            }
            if delete {
                delete_extraneous(&dest, &entries, protect)
            } else {
                0
            }
        })
        .await?
    };

    write_msg(&mut wr, &Msg::Summary(summary.clone())).await?;
    Ok(summary)
}

/// Renames top-level items that would overwrite something in `dest`.
/// `map` holds names already chosen by an earlier, interrupted run of the
/// same transfer: those are reused (that's where its data is).
fn rename_roots(
    dest: &Path,
    entries: &mut [FileEntry],
    map: &mut std::collections::HashMap<String, String>,
) {
    let mut taken: HashSet<String> = map.values().cloned().collect();
    for e in entries.iter_mut() {
        let (root, rest) = match e.path.split_once('/') {
            Some((r, rest)) => (r.to_string(), Some(rest.to_string())),
            None => (e.path.clone(), None),
        };
        let new_root = map
            .entry(root.clone())
            .or_insert_with(|| {
                let mut name = root.clone();
                if dest.join(&name).exists() || taken.contains(&name) {
                    name = fsutil::unique_child(dest, &root);
                }
                taken.insert(name.clone());
                name
            })
            .clone();
        e.path = match rest {
            Some(rest) => format!("{new_root}/{rest}"),
            None => new_root,
        };
    }
}

fn delta_block_size(len: u64) -> u32 {
    let b = (len as f64).sqrt() as u32;
    (b.clamp(1024, 64 * 1024) + 7) & !7
}

fn blocks_block_size(len: u64) -> u32 {
    // Keep the hash list below ~100k entries (≈3 MB) however big the file.
    let mut bs: u64 = 1024 * 1024;
    while len / bs > 100_000 {
        bs *= 2;
    }
    bs.min(64 * 1024 * 1024) as u32
}

fn need_msg(idx: u32, need: Need, path: &Path, _new_size: u64) -> Result<Msg> {
    match need {
        Need::Full => Ok(Msg::NeedFull { idx }),
        Need::Delta => {
            let data = std::fs::read(path)?;
            let sig = fast_rsync::Signature::calculate(
                &data,
                fast_rsync::SignatureOptions {
                    block_size: delta_block_size(data.len() as u64),
                    crypto_hash_size: 8,
                },
            );
            Ok(Msg::NeedDelta {
                idx,
                signature: sig.into_serialized(),
            })
        }
        Need::Blocks => {
            let mut f = std::fs::File::open(path)?;
            let len = f.metadata()?.len();
            let bs = blocks_block_size(len);
            let mut buf = vec![0u8; bs as usize];
            let mut hashes = Vec::new();
            loop {
                let n = read_full_sync(&mut f, &mut buf)?;
                if n == 0 {
                    break;
                }
                hashes.push(*blake3::hash(&buf[..n]).as_bytes());
                if n < buf.len() {
                    break;
                }
            }
            Ok(Msg::NeedBlocks {
                idx,
                block_size: bs,
                hashes,
            })
        }
    }
}

fn read_full_sync(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = f.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn temp_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nonce: u32 = rand::random();
    target.with_file_name(format!(".{name}.{nonce:08x}.remotesync-part"))
}

/// Receives one file's data messages. The outer `Result` is a protocol or
/// connection failure (abort the transfer); the inner one is a per-file
/// failure (count it and carry on).
/// Owns a file's temp data until it's moved into place. If the transfer
/// stops first, for any reason, including the whole future being dropped
/// on cancel or disconnect (when no cleanup code after an `.await` runs),
/// the data is kept as the file's partial for resuming, and recorded in
/// the journal. Empty temp files are just removed.
struct TempGuard<'a> {
    tmp: PathBuf,
    target: PathBuf,
    journal: &'a Mutex<Journal>,
    armed: bool,
}

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match std::fs::metadata(&self.tmp) {
            Ok(md) if md.len() > 0 => {
                let partial = partial_path(&self.target);
                if std::fs::rename(&self.tmp, &partial).is_ok() {
                    let mut j = self.journal.locked();
                    if !j.partials.contains(&partial) {
                        j.partials.push(partial);
                    }
                    return;
                }
                let _ = std::fs::remove_file(&self.tmp);
            }
            _ => {
                let _ = std::fs::remove_file(&self.tmp);
            }
        }
    }
}

async fn receive_file<R: AsyncRead + Unpin>(
    rd: &mut R,
    mode: XferMode,
    entry: &FileEntry,
    target: &Path,
    base: Option<&Path>,
    journal: &Mutex<Journal>,
    prog: &Progress,
) -> Result<Result<u64>> {
    let mut guard = TempGuard {
        tmp: temp_path(target),
        target: target.to_path_buf(),
        journal,
        armed: true,
    };
    let base = base.unwrap_or(target);
    let wire = match receive_file_inner(rd, mode, entry, base, &guard.tmp, prog).await {
        Ok(Ok(w)) => w,
        other => return other, // the guard keeps or removes the temp data
    };
    let existed = target.exists();
    apply_metadata(&guard.tmp, entry);
    if let Err(e) = std::fs::rename(&guard.tmp, target) {
        return Ok(Err(anyhow!("moving into place: {}: {e}", target.display())));
    }
    guard.armed = false;
    // Done: any partial from an earlier attempt is no longer needed.
    let partial = partial_path(target);
    if std::fs::remove_file(&partial).is_ok() {
        journal.locked().partials.retain(|p| *p != partial);
    }
    {
        let mut j = journal.locked();
        if !existed {
            j.created_files.push(target.to_path_buf());
        }
        j.received.push(target.to_path_buf());
    }
    Ok(Ok(wire))
}

async fn receive_file_inner<R: AsyncRead + Unpin>(
    rd: &mut R,
    mode: XferMode,
    entry: &FileEntry,
    // The local file deltas/blocks apply to (destination or partial).
    base: &Path,
    tmp: &Path,
    prog: &Progress,
) -> Result<Result<u64>> {
    let mut wire = 0u64;
    match mode {
        XferMode::Full => {
            let mut out = std::fs::File::create(tmp);
            let mut hasher = blake3::Hasher::new();
            let mut counted = 0u64;
            loop {
                match recv(rd, prog).await? {
                    Msg::Data(d) => {
                        wire += d.len() as u64;
                        hasher.update(&d);
                        if let Ok(f) = out.as_mut()
                            && let Err(e) = f.write_all(&d)
                        {
                            out = Err(e);
                        }
                        let add = (d.len() as u64).min(entry.size.saturating_sub(counted));
                        counted += add;
                        prog.done_bytes.fetch_add(add, Ordering::Relaxed);
                    }
                    Msg::FileEnd { hash } => {
                        prog.done_bytes
                            .fetch_add(entry.size.saturating_sub(counted), Ordering::Relaxed);
                        prog.done_files.fetch_add(1, Ordering::Relaxed);
                        let out = match out {
                            Ok(f) => f,
                            Err(e) => return Ok(Err(anyhow!("writing {}: {e}", tmp.display()))),
                        };
                        // Flushing a multi-GB file can take many seconds
                        // (notably on Windows): never on an async thread.
                        if let Err(e) = tokio::task::spawn_blocking(move || out.sync_all()).await? {
                            return Ok(Err(e.into()));
                        }
                        if hasher.finalize().as_bytes() != &hash {
                            return Ok(Err(anyhow!("checksum mismatch")));
                        }
                        return Ok(Ok(wire));
                    }
                    other => bail!("unexpected {other:?} during file data"),
                }
            }
        }
        XferMode::Delta => {
            let mut delta = Vec::new();
            let hash = loop {
                match recv(rd, prog).await? {
                    Msg::Data(d) => {
                        if (delta.len() + d.len()) as u64 > DELTA_MAX * 2 {
                            bail!("delta too large");
                        }
                        wire += d.len() as u64;
                        delta.extend_from_slice(&d);
                    }
                    Msg::FileEnd { hash } => break hash,
                    other => bail!("unexpected {other:?} during delta"),
                }
            };
            let (base, tmp) = (base.to_path_buf(), tmp.to_path_buf());
            let size = entry.size;
            let res = tokio::task::spawn_blocking(move || -> Result<()> {
                let base = std::fs::read(&base)?;
                let mut out = Vec::with_capacity(size as usize);
                fast_rsync::apply_limited(&base, &delta, &mut out, (DELTA_MAX * 2) as usize)
                    .map_err(|e| anyhow!("applying delta: {e}"))?;
                if blake3::hash(&out).as_bytes() != &hash {
                    bail!("checksum mismatch after delta");
                }
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&out)?;
                f.sync_all()?;
                Ok(())
            })
            .await?;
            finish_file(prog, entry.size);
            Ok(res.map(|_| wire))
        }
        XferMode::Blocks => {
            // The patched copy starts as the base. A partial from an
            // interrupted run is this transfer's own data: move it (instant)
            // rather than copy it, which for a multi-GB file takes long
            // enough to stall the connection. An existing destination file
            // is copied, so it stays intact until the new one is complete.
            let (from, to, is_partial) = (
                base.to_path_buf(),
                tmp.to_path_buf(),
                base.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(fsutil::PARTIAL_SUFFIX)),
            );
            let mut out = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
                if !(is_partial && std::fs::rename(&from, &to).is_ok()) {
                    std::fs::copy(&from, &to)?;
                }
                Ok(std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&to)?)
            })
            .await?;
            // Progress: unchanged blocks aren't sent, so count up to the
            // furthest offset written.
            let mut counted = 0u64;
            let hash = loop {
                match recv(rd, prog).await? {
                    Msg::Block { offset, data } => {
                        wire += data.len() as u64;
                        let reached = (offset + data.len() as u64).min(entry.size);
                        if reached > counted {
                            prog.done_bytes
                                .fetch_add(reached - counted, Ordering::Relaxed);
                            counted = reached;
                        }
                        if let Ok(f) = out.as_mut() {
                            let r = f
                                .seek(SeekFrom::Start(offset))
                                .and_then(|_| f.write_all(&data));
                            if let Err(e) = r {
                                out = Err(e.into());
                            }
                        }
                    }
                    Msg::FileEnd { hash } => break hash,
                    other => bail!("unexpected {other:?} during block transfer"),
                }
            };
            prog.done_files.fetch_add(1, Ordering::Relaxed);
            prog.done_bytes
                .fetch_add(entry.size - counted, Ordering::Relaxed);
            let mut f = match out {
                Ok(f) => f,
                Err(e) => return Ok(Err(e)),
            };
            let size = entry.size;
            let res = tokio::task::spawn_blocking(move || -> Result<()> {
                f.set_len(size)?;
                f.sync_all()?;
                f.seek(SeekFrom::Start(0))?;
                let mut hasher = blake3::Hasher::new();
                std::io::copy(&mut f, &mut hasher)?;
                if hasher.finalize().as_bytes() != &hash {
                    bail!("checksum mismatch after block patch");
                }
                Ok(())
            })
            .await?;
            Ok(res.map(|_| wire))
        }
    }
}

fn apply_metadata(path: &Path, e: &FileEntry) {
    #[cfg(unix)]
    if e.mode != 0 {
        use std::os::unix::fs::PermissionsExt;
        let mut mode = e.mode & 0o7777;
        if e.kind == EntryKind::Dir {
            mode |= 0o700; // never lock ourselves out of a received directory
        } else {
            mode |= 0o600;
        }
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    let t = if e.mtime_s >= 0 {
        std::time::UNIX_EPOCH + std::time::Duration::new(e.mtime_s as u64, e.mtime_ns)
    } else {
        std::time::UNIX_EPOCH - std::time::Duration::from_secs(e.mtime_s.unsigned_abs())
    };
    if let Err(err) = std::fs::set_times(path, std::fs::FileTimes::new().set_modified(t)) {
        log::debug!("setting mtime on {}: {err}", path.display());
    }
}

/// `rsync --delete`, scoped to the transferred top-level directories.
/// With `protect_ignored`, files `.gitignore` rules match are kept, and so
/// is any folder that still holds such a file (rsync's "cannot delete
/// non-empty directory"). Partial files of interrupted transfers are kept
/// too, so those can still resume.
fn delete_extraneous(dest: &Path, entries: &[FileEntry], protect_ignored: bool) -> u64 {
    let keep: HashSet<PathBuf> = entries
        .iter()
        .filter_map(|e| fsutil::validate_rel(&e.path).ok())
        .collect();
    let roots: Vec<&FileEntry> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::Dir && !e.path.contains('/'))
        .collect();
    let mut deleted = 0;
    for root in roots {
        let Ok(rel) = fsutil::validate_rel(&root.path) else {
            continue;
        };
        // The walker skips ignored files and folders (and partial files),
        // so they're never candidates. Contents of a doomed folder are
        // visited one by one for the same reason.
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for item in fsutil::walker(&dest.join(&rel), protect_ignored).flatten() {
            let Ok(r) = item.path().strip_prefix(dest) else {
                continue;
            };
            if keep.contains(r) {
                continue;
            }
            if item.file_type().is_some_and(|t| t.is_dir()) {
                dirs.push(item.path().to_path_buf());
            } else {
                files.push(item.path().to_path_buf());
            }
        }
        for f in files {
            match std::fs::remove_file(&f) {
                Ok(()) => deleted += 1,
                Err(e) => log::warn!("deleting {}: {e}", f.display()),
            }
        }
        // Deepest first; a folder still holding protected files stays.
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            match std::fs::remove_dir(&d) {
                Ok(()) => deleted += 1,
                Err(e) if d.read_dir().is_ok_and(|mut it| it.next().is_some()) => {
                    log::info!("keeping {}: it holds ignored files", d.display());
                    let _ = e;
                }
                Err(e) => log::warn!("deleting {}: {e}", d.display()),
            }
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a full sender/receiver exchange over an in-memory duplex pipe.
    async fn sync_dirs(src: &[PathBuf], dest: &Path, delete: bool) -> Summary {
        sync_into(src, dest, delete, false, Default::default()).await
    }

    async fn sync_into(
        src: &[PathBuf],
        dest: &Path,
        delete: bool,
        rename: bool,
        journal: Arc<Mutex<Journal>>,
    ) -> Summary {
        sync_full(src, dest, delete, rename, journal, true).await
    }

    /// `gitignore`: apply ignore rules on both ends (send side and
    /// `delete` protection), as with the setting on and no override.
    async fn sync_full(
        src: &[PathBuf],
        dest: &Path,
        delete: bool,
        rename: bool,
        journal: Arc<Mutex<Journal>>,
        gitignore: bool,
    ) -> Summary {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let manifest = fsutil::build_manifest(src, gitignore).unwrap();
        let send_prog = Arc::new(Progress::default());
        let recv_prog = Arc::new(Progress::default());
        let sp = send_prog.clone();
        let send = tokio::spawn(async move { send(&mut a, manifest, sp).await });
        let recv = receive(
            &mut b,
            ReceiveOptions {
                dest: dest.to_path_buf(),
                delete,
                journal,
                rename_existing_roots: rename,
                protect_ignored: gitignore,
            },
            recv_prog.clone(),
        )
        .await
        .unwrap();
        let sent = send.await.unwrap().unwrap();
        assert_eq!(sent.files_transferred, recv.files_transferred);
        // Progress ends at exactly 100% on both sides, whatever the mode.
        for (side, p) in [("sender", &send_prog), ("receiver", &recv_prog)] {
            assert_eq!(
                p.done_bytes.load(Ordering::Relaxed),
                p.total_bytes.load(Ordering::Relaxed),
                "{side} progress bytes"
            );
            assert_eq!(
                p.done_files.load(Ordering::Relaxed),
                p.total_files.load(Ordering::Relaxed),
                "{side} progress files"
            );
        }
        recv
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[tokio::test]
    async fn full_then_noop_then_delta_then_delete() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let proj = src.path().join("proj");
        std::fs::create_dir_all(proj.join("sub/empty")).unwrap();
        let big = pseudo_random(300_000, 1);
        std::fs::write(proj.join("sub/data.bin"), &big).unwrap();
        std::fs::write(proj.join("readme.txt"), b"hello").unwrap();
        std::fs::write(proj.join("zero"), b"").unwrap();

        let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
        assert_eq!(
            (s.files_total, s.files_transferred, s.files_failed),
            (3, 3, 0)
        );
        let out = dst.path().join("proj");
        assert_eq!(std::fs::read(out.join("sub/data.bin")).unwrap(), big);
        assert!(out.join("sub/empty").is_dir());
        assert_eq!(std::fs::read(out.join("zero")).unwrap(), b"");

        // Unchanged: quick check skips everything.
        let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
        assert_eq!(s.files_transferred, 0);

        // Insert bytes near the start: a delta should carry far less than
        // the whole file.
        let mut edited = big.clone();
        edited.splice(1000..1000, b"INSERTED".iter().copied());
        std::fs::write(proj.join("sub/data.bin"), &edited).unwrap();
        let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
        assert_eq!(s.files_transferred, 1);
        assert!(s.bytes_sent < 20_000, "delta too big: {}", s.bytes_sent);
        assert_eq!(std::fs::read(out.join("sub/data.bin")).unwrap(), edited);

        // Extraneous receiver file is removed only with delete.
        std::fs::write(out.join("stale.txt"), b"x").unwrap();
        sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
        assert!(out.join("stale.txt").exists());
        let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), true).await;
        assert_eq!(s.deleted, 1);
        assert!(!out.join("stale.txt").exists());
        assert!(out.join("readme.txt").exists());
    }

    /// Runs a transfer that the receiver cancels once `after` bytes have
    /// arrived. Returns the receiver's journal.
    async fn cancelled_run(src: &Path, dest: &Path, after: u64) -> Arc<Mutex<Journal>> {
        cancelled_run_into(src, dest, after, false, Default::default()).await
    }

    async fn cancelled_run_into(
        src: &Path,
        dest: &Path,
        after: u64,
        rename: bool,
        journal: Arc<Mutex<Journal>>,
    ) -> Arc<Mutex<Journal>> {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let manifest = fsutil::build_manifest(&[src.to_path_buf()], true).unwrap();
        let sender = tokio::spawn(async move {
            let _ = send(&mut a, manifest, Arc::new(Progress::default())).await;
        });
        let prog = Arc::new(Progress::default());
        let p2 = prog.clone();
        let watcher = tokio::spawn(async move {
            while p2.done_bytes.load(Ordering::Relaxed) < after {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            p2.cancelled.store(true, Ordering::Relaxed);
        });
        let res = receive(
            &mut b,
            ReceiveOptions {
                dest: dest.to_path_buf(),
                delete: false,
                journal: journal.clone(),
                rename_existing_roots: rename,
                protect_ignored: true,
            },
            prog,
        )
        .await;
        assert!(res.is_err(), "transfer should have been cancelled");
        watcher.abort();
        drop(b);
        let _ = sender.await;
        journal
    }

    /// `.gitignore` rules, rsync `--filter=':- .gitignore'` style: ignored
    /// files aren't sent, and `delete` doesn't remove ignored files (or
    /// folders still holding them) at the destination. The override sends
    /// and mirrors everything.
    #[tokio::test]
    async fn gitignore_rules_and_override() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let p = src.path().join("proj");
        let w = |rel: &str, data: &[u8]| {
            let f = p.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, data).unwrap();
        };
        w(".gitignore", b"target/\n*.log\n!keep.log\n");
        w("src/main.rs", b"fn main() {}");
        w("target/debug/app", b"binary");
        w("build.log", b"noise");
        w("keep.log", b"kept by negation");
        w("web/.gitignore", b"node_modules/\n");
        w("web/node_modules/x/index.js", b"dep");
        w("web/app.js", b"app");
        w(".hidden", b"hidden files are not ignored");
        w(".app.bin.remotesync-partial", b"never sent");

        let s = sync_full(
            std::slice::from_ref(&p),
            dst.path(),
            false,
            false,
            Default::default(),
            true,
        )
        .await;
        let out = dst.path().join("proj");
        for kept in [
            ".gitignore",
            "src/main.rs",
            "keep.log",
            "web/.gitignore",
            "web/app.js",
            ".hidden",
        ] {
            assert!(out.join(kept).exists(), "{kept} should be sent");
        }
        for ignored in [
            "target",
            "build.log",
            "web/node_modules",
            ".app.bin.remotesync-partial",
        ] {
            assert!(!out.join(ignored).exists(), "{ignored} should be ignored");
        }
        assert_eq!(s.files_total, 6);

        // Destination-only files: ignored ones survive --delete, the rest go.
        let dw = |rel: &str| {
            let f = out.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"local").unwrap();
        };
        dw("target/release/app");
        dw("debug.log");
        dw("stale.txt");
        dw("old/notes.txt");
        dw("old/cache.log");
        dw(".x.remotesync-partial");
        let s = sync_full(
            std::slice::from_ref(&p),
            dst.path(),
            true,
            false,
            Default::default(),
            true,
        )
        .await;
        assert!(out.join("target/release/app").exists());
        assert!(out.join("debug.log").exists());
        assert!(
            out.join("old/cache.log").exists(),
            "ignored file in a doomed folder"
        );
        assert!(!out.join("old/notes.txt").exists());
        assert!(!out.join("stale.txt").exists());
        assert!(
            out.join(".x.remotesync-partial").exists(),
            "partials are never deleted"
        );
        assert_eq!(s.deleted, 2);

        // Override: everything is sent, and --delete mirrors exactly.
        sync_full(
            std::slice::from_ref(&p),
            dst.path(),
            true,
            false,
            Default::default(),
            false,
        )
        .await;
        assert_eq!(
            std::fs::read(out.join("target/debug/app")).unwrap(),
            b"binary"
        );
        assert!(out.join("web/node_modules/x/index.js").exists());
        assert!(out.join("build.log").exists());
        assert!(!out.join("target/release").exists());
        assert!(!out.join("debug.log").exists());
        assert!(!out.join("old").exists());
        assert!(
            !out.join(".app.bin.remotesync-partial").exists(),
            "partials are never sent"
        );
    }

    /// A drop into Downloads where the folder name was taken gets renamed
    /// (`set (2)`); resuming it must continue there, not start `set (3)`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_drop_continues_into_renamed_folder() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let dir = src.path().join("set");
        std::fs::create_dir_all(&dir).unwrap();
        let data = pseudo_random(20 * 1024 * 1024, 5);
        std::fs::write(dir.join("big.bin"), &data).unwrap();
        std::fs::write(dir.join("small.txt"), b"hello").unwrap();
        std::fs::create_dir_all(dst.path().join("set")).unwrap();

        let journal =
            cancelled_run_into(&dir, dst.path(), 2 * 1024 * 1024, true, Default::default()).await;
        assert_eq!(journal.locked().roots["set"], "set (2)");
        let target = dst.path().join("set (2)/big.bin");
        let kept = std::fs::metadata(partial_path(&target)).unwrap().len();

        let s = sync_into(std::slice::from_ref(&dir), dst.path(), false, true, journal).await;
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(
            !dst.path().join("set (3)").exists(),
            "resume started a new copy"
        );
        assert!(
            s.bytes_sent < data.len() as u64 - kept + 1024 * 1024,
            "resume re-sent {} bytes",
            s.bytes_sent
        );
    }

    /// Files over `DELTA_MAX` resume in block mode: the partial is taken
    /// over (renamed, not copied) and only the missing part is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_file_resumes_in_block_mode() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let dir = src.path().join("set");
        std::fs::create_dir_all(&dir).unwrap();
        let data = pseudo_random((DELTA_MAX + 12 * 1024 * 1024) as usize, 9);
        std::fs::write(dir.join("huge.bin"), &data).unwrap();
        std::fs::write(dir.join("small.txt"), b"small").unwrap();

        cancelled_run(&dir, dst.path(), 40 * 1024 * 1024).await;
        let target = dst.path().join("set/huge.bin");
        let kept = std::fs::metadata(partial_path(&target)).unwrap().len();
        assert!(kept > 0 && kept < data.len() as u64);

        let s = sync_dirs(std::slice::from_ref(&dir), dst.path(), false).await;
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(!partial_path(&target).exists());
        let remaining = data.len() as u64 - kept;
        assert!(
            s.bytes_sent < remaining + 2 * 1024 * 1024,
            "block resume sent {} bytes for {remaining} missing",
            s.bytes_sent
        );
        let leftovers: Vec<_> = std::fs::read_dir(dst.path().join("set"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_transfer_resumes_from_partial() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let dir = src.path().join("set");
        std::fs::create_dir_all(&dir).unwrap();
        let data = pseudo_random(20 * 1024 * 1024, 3);
        std::fs::write(dir.join("big.bin"), &data).unwrap();

        let journal = cancelled_run(&dir, dst.path(), 2 * 1024 * 1024).await;
        let target = dst.path().join("set/big.bin");
        let partial = partial_path(&target);
        assert!(
            !target.exists(),
            "an incomplete file is never moved into place"
        );
        let kept = std::fs::metadata(&partial).expect("partial kept").len();
        assert!(
            kept > 0 && kept < data.len() as u64,
            "partial has {kept} bytes"
        );
        {
            let j = journal.locked();
            assert_eq!(j.partials, vec![partial.clone()]);
            assert_eq!(j.created_dirs, vec![dst.path().join("set")]);
        }

        // Resume: only (roughly) the missing part is sent.
        let s = sync_dirs(std::slice::from_ref(&dir), dst.path(), false).await;
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(!partial.exists(), "partial removed once complete");
        let remaining = data.len() as u64 - kept;
        assert!(
            s.bytes_sent < remaining + 1024 * 1024,
            "resume sent {} bytes for {remaining} missing",
            s.bytes_sent
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_transfer_keeps_partial() {
        // The whole receive future dropped mid-file (disconnect, or the
        // cancel watchdog giving up): no code after an await runs, so only
        // the drop guard can keep the data.
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let file = src.path().join("big.bin");
        std::fs::write(&file, pseudo_random(20 * 1024 * 1024, 5)).unwrap();
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let manifest = fsutil::build_manifest(std::slice::from_ref(&file), true).unwrap();
        let sender = tokio::spawn(async move {
            let _ = send(&mut a, manifest, Arc::new(Progress::default())).await;
        });
        let prog = Arc::new(Progress::default());
        let journal: Arc<Mutex<Journal>> = Default::default();
        let fut = receive(
            &mut b,
            ReceiveOptions {
                dest: dst.path().to_path_buf(),
                delete: false,
                journal: journal.clone(),
                rename_existing_roots: false,
                protect_ignored: true,
            },
            prog.clone(),
        );
        let p2 = prog.clone();
        tokio::select! {
            _ = fut => panic!("should not finish"),
            _ = async { while p2.done_bytes.load(Ordering::Relaxed) < 2 << 20 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await; } } => {}
        }
        drop(b);
        let _ = sender.await;
        let partial = partial_path(&dst.path().join("big.bin"));
        assert!(std::fs::metadata(&partial).unwrap().len() > 0);
        assert_eq!(journal.locked().partials, vec![partial]);
        // No stray temp files.
        let names: Vec<String> = std::fs::read_dir(dst.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![".big.bin.remotesync-partial".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discard_removes_only_what_the_transfer_created() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let dir = src.path().join("set");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a-small.txt"), b"small").unwrap();
        std::fs::write(dir.join("keep.txt"), b"new version").unwrap();
        std::fs::write(dir.join("sub/z-big.bin"), pseudo_random(20 << 20, 9)).unwrap();
        // A file the receiver already had: an update must never be undone.
        std::fs::create_dir_all(dst.path().join("set")).unwrap();
        std::fs::write(dst.path().join("set/keep.txt"), b"old").unwrap();

        let journal = cancelled_run(&dir, dst.path(), 2 << 20).await;
        assert!(dst.path().join("set/a-small.txt").exists());
        let removed = journal.locked().discard();
        assert!(removed >= 3, "removed {removed}");
        assert!(!dst.path().join("set/a-small.txt").exists());
        assert!(!dst.path().join("set/sub").exists());
        assert!(!partial_path(&dst.path().join("set/sub/z-big.bin")).exists());
        assert!(
            dst.path().join("set/keep.txt").exists(),
            "pre-existing file kept"
        );
        assert!(journal.locked().is_empty());
    }

    #[test]
    fn block_mode_patches_in_place() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            let f = src.path().join("big.bin");
            let dst_f = dst.path().join("big.bin");
            let mut data = pseudo_random(3 * 1024 * 1024 + 123, 7);
            std::fs::write(&dst_f, &data).unwrap();
            data[1_500_000] ^= 0xff;
            data.extend_from_slice(b"tail");
            std::fs::write(&f, &data).unwrap();

            // Drive the block path directly (the receiver only picks it for
            // files over DELTA_MAX, too big for a unit test).
            let Msg::NeedBlocks {
                block_size, hashes, ..
            } = need_msg(0, Need::Blocks, &dst_f, 0).unwrap()
            else {
                panic!()
            };
            let (mut a, mut b) = tokio::io::duplex(1 << 20);
            let entry = fsutil::build_manifest(std::slice::from_ref(&f), true)
                .unwrap()
                .entries
                .remove(0);
            let prog = Progress::default();
            let sender = {
                let f = f.clone();
                tokio::spawn(async move {
                    let p = Progress::default();
                    send_blocks(&mut a, 0, entry.size, &f, block_size, &hashes, &p)
                        .await
                        .unwrap()
                })
            };
            let Msg::FileBegin { mode, .. } = expect_msg(&mut b).await.unwrap() else {
                panic!()
            };
            let journal = Mutex::new(Journal::default());
            let wire = receive_file(&mut b, mode, &entry, &dst_f, None, &journal, &prog)
                .await
                .unwrap()
                .unwrap();
            let sent = sender.await.unwrap();
            assert_eq!(wire, sent);
            assert!(sent <= 2 * 1024 * 1024, "sent {sent}");
            assert_eq!(std::fs::read(&dst_f).unwrap(), data);
        });
    }
}
