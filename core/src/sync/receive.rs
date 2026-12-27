//! The receiving side: what is needed of the manifest, asked for while the
//! data comes in, then folder metadata and the `--delete` pass.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncWrite};

use super::file::{apply_metadata, receive_file};
use super::{DELTA_MAX, Journal, Progress, notify_cancel, partial_path, recv};
use crate::protocol::{EntryKind, FileEntry, Msg, Summary, write_msg};
use crate::{Locked, fsutil};

#[derive(Debug, Clone, Copy)]
pub(super) enum Need {
    Full,
    Delta,
    Blocks,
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
    let (mut rd, wr) = tokio::io::split(stream);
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
    let (plan, mut summary) = {
        let dest = opts.dest.clone();
        let journal = opts.journal.clone();
        tokio::task::spawn_blocking(move || plan(entries, &dest, &journal)).await??
    };
    prog.total_files
        .store(plan.needs.len() as u64, Ordering::Relaxed);
    prog.total_bytes.store(plan.bytes, Ordering::Relaxed);
    prog.mark_started();

    // Send needs concurrently with receiving data, so signature generation
    // for later files overlaps transfer of earlier ones.
    let writer = send_needs(
        wr,
        plan.needs.clone(),
        plan.entries.clone(),
        plan.bases.clone(),
        plan.bytes,
    );

    // Runs concurrently with `writer` (same task): data for early files
    // streams in while needs for later ones are still being computed.
    let reader = receive_files(&mut rd, &plan, &mut summary, &opts.journal, prog);
    let (mut wr, ()) = tokio::try_join!(writer, reader)?;

    // Directory metadata last (writing files into them bumped their
    // mtimes), then the delete pass: both walk the tree, so off the async
    // threads like the planning.
    summary.deleted = {
        let (dest, delete, protect) = (opts.dest.clone(), opts.delete, opts.protect_ignored);
        let entries = plan.entries.clone();
        let targets = plan.targets.clone();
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

/// What the receiver found by comparing the manifest with its own files.
struct Plan {
    entries: Arc<Vec<FileEntry>>,
    /// Where each entry goes; `None`: skipped (an unsafe or invalid path).
    targets: Arc<Vec<Option<PathBuf>>>,
    /// The entries whose data is needed.
    needs: Vec<(u32, Need)>,
    /// The local file each delta/block transfer is computed against: the
    /// existing destination, or a partial file left by an interrupted run
    /// (that's what makes resuming cheap).
    bases: HashMap<u32, PathBuf>,
    /// The size of the needed files.
    bytes: u64,
}

/// Checks every path, creates the folders, and finds out which files are
/// needed.
fn plan(entries: Vec<FileEntry>, dest: &Path, journal: &Mutex<Journal>) -> Result<(Plan, Summary)> {
    let mut summary = Summary {
        files_total: entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64,
        ..Default::default()
    };

    let targets = resolve_targets(&entries, dest, &mut summary);
    create_dirs(&entries, &targets, journal)?;
    // Quick check, rsync style: same size and mtime means up to date.
    let mut needs: Vec<(u32, Need)> = Vec::new();
    let mut bases: HashMap<u32, PathBuf> = Default::default();
    let mut plan_bytes = 0u64;

    for (i, (e, t)) in entries.iter().zip(&targets).enumerate() {
        let (EntryKind::File, Some(t)) = (e.kind, t) else {
            continue;
        };
        let Some((need, base)) = quick_check(e, t, &mut summary) else {
            continue;
        };
        if let Some(base) = base {
            bases.insert(i as u32, base);
        }
        plan_bytes += e.size;
        needs.push((i as u32, need));
    }
    let plan = Plan {
        entries: Arc::new(entries),
        targets: Arc::new(targets),
        needs,
        bases,
        bytes: plan_bytes,
    };
    Ok((plan, summary))
}

/// Resolves every path up front; anything unsafe or invalid on this OS is
/// skipped and counted as failed rather than aborting the transfer.
fn resolve_targets(
    entries: &[FileEntry],
    dest: &Path,
    summary: &mut Summary,
) -> Vec<Option<PathBuf>> {
    let mut targets: Vec<Option<PathBuf>> = Vec::with_capacity(entries.len());
    for e in entries {
        match fsutil::safe_join(dest, &e.path) {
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
    targets
}

/// Creates the manifest's folders (it lists parents before children).
fn create_dirs(
    entries: &[FileEntry],
    targets: &[Option<PathBuf>],
    journal: &Mutex<Journal>,
) -> Result<()> {
    for (e, t) in entries.iter().zip(targets) {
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
    Ok(())
}

/// Compares one file with the local copy: what is needed of it, and the
/// local file to compute it against, or `None` if nothing is (up to date,
/// or something else is in the way, counted as failed).
fn quick_check(e: &FileEntry, t: &Path, summary: &mut Summary) -> Option<(Need, Option<PathBuf>)> {
    let pick = |base_len: u64| {
        if base_len == 0 || e.size == 0 {
            Need::Full
        } else if base_len <= DELTA_MAX && e.size <= DELTA_MAX {
            Need::Delta
        } else {
            Need::Blocks
        }
    };
    match std::fs::symlink_metadata(t) {
        Ok(md) if md.is_file() => {
            if md.len() == e.size && fsutil::mtime(&md).0 == e.mtime_s {
                return None;
            }
            Some((pick(md.len()), Some(t.to_path_buf())))
        }
        Ok(_) => {
            log::warn!("{} is in the way (not a regular file)", t.display());
            summary.files_failed += 1;
            None
        }
        Err(_) => {
            let partial = partial_path(t);
            match std::fs::metadata(&partial) {
                Ok(md) if md.is_file() && md.len() > 0 => {
                    log::debug!("resuming {} from {} bytes", e.path, md.len());
                    Some((pick(md.len()), Some(partial)))
                }
                _ => Some((Need::Full, None)),
            }
        }
    }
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

/// Sends the plan, then one need per out-of-date file, and returns the
/// stream's sending half.
async fn send_needs<W: AsyncWrite + Unpin>(
    mut wr: W,
    needs: Vec<(u32, Need)>,
    entries: Arc<Vec<FileEntry>>,
    bases: HashMap<u32, PathBuf>,
    plan_bytes: u64,
) -> Result<W> {
    let files = needs.len() as u64;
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
                match (bases.get(&idx).cloned(), entries.get(idx as usize)) {
                    (Some(path), Some(e)) => {
                        let size = e.size;
                        tokio::task::spawn_blocking(move || need_msg(idx, need, &path, size))
                            .await?
                            .unwrap_or(Msg::NeedFull { idx })
                    }
                    _ => Msg::NeedFull { idx },
                }
            }
        };
        write_msg(&mut wr, &msg).await?;
    }
    write_msg(&mut wr, &Msg::NeedsEnd).await?;
    Ok(wr)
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

pub(super) fn need_msg(idx: u32, need: Need, path: &Path, _new_size: u64) -> Result<Msg> {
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
                hashes.push(*blake3::hash(buf.get(..n).unwrap_or_default()).as_bytes());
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
    while let Some(rest) = buf.get_mut(filled..).filter(|b| !b.is_empty()) {
        let n = f.read(rest)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Receives the files' data until the sender is done: each verified and put
/// in place, or counted as failed.
async fn receive_files<R: AsyncRead + Unpin>(
    rd: &mut R,
    plan: &Plan,
    summary: &mut Summary,
    journal: &Mutex<Journal>,
    prog: &Progress,
) -> Result<()> {
    loop {
        prog.check()?;
        match recv(rd, prog).await? {
            Msg::FileBegin { idx, mode } => {
                let i = idx as usize;
                let (Some(entry), Some(Some(target))) = (plan.entries.get(i), plan.targets.get(i))
                else {
                    bail!("sender sent unknown entry {idx}");
                };
                if entry.kind != EntryKind::File || !plan.needs.iter().any(|(n, _)| *n == idx) {
                    bail!("sender sent unrequested entry {idx}");
                }
                prog.set_current(&entry.path);
                let base = plan.bases.get(&idx).map(|b| b.as_path());
                match receive_file(rd, mode, entry, target, base, journal, prog).await? {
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
                let name = plan
                    .entries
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
    Ok(())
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
