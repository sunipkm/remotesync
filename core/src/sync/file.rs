//! One received file: its data in each transfer mode, verified, then moved
//! into place.

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow, bail};
use tokio::io::AsyncRead;

use super::{DELTA_MAX, Journal, Progress, finish_file, partial_path, recv};
#[cfg(unix)]
use crate::protocol::EntryKind;
use crate::protocol::{FileEntry, Msg, XferMode};
use crate::{Locked, fsutil};

fn temp_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nonce: u32 = rand::random();
    target.with_file_name(format!(".{name}.{nonce:08x}.remotesync-part"))
}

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

/// Receives one file's data messages. The outer `Result` is a protocol or
/// connection failure (abort the transfer); the inner one is a per-file
/// failure (count it and carry on).
pub(super) async fn receive_file<R: AsyncRead + Unpin>(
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
    match mode {
        XferMode::Full => receive_full(rd, entry, tmp, prog).await,
        XferMode::Delta => receive_delta(rd, entry, base, tmp, prog).await,
        XferMode::Blocks => receive_blocks(rd, entry, base, tmp, prog).await,
    }
}

/// The whole file, as it comes.
async fn receive_full<R: AsyncRead + Unpin>(
    rd: &mut R,
    entry: &FileEntry,
    tmp: &Path,
    prog: &Progress,
) -> Result<Result<u64>> {
    let mut wire = 0u64;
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

/// A delta against `base` (see [`DELTA_MAX`]), held in memory.
async fn receive_delta<R: AsyncRead + Unpin>(
    rd: &mut R,
    entry: &FileEntry,
    base: &Path,
    tmp: &Path,
    prog: &Progress,
) -> Result<Result<u64>> {
    let mut wire = 0u64;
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

/// The blocks that differ from `base`, written into a copy of it.
async fn receive_blocks<R: AsyncRead + Unpin>(
    rd: &mut R,
    entry: &FileEntry,
    base: &Path,
    tmp: &Path,
    prog: &Progress,
) -> Result<Result<u64>> {
    let mut wire = 0u64;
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

pub(super) fn apply_metadata(path: &Path, e: &FileEntry) {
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
