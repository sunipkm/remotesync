//! Making room (an owner's setting for each stream, off by default): when
//! free space on the file system holding a stream's backlog falls below the
//! stream's threshold, its oldest undelivered data is deleted until free
//! space is restored. Streams of lower priority are reduced first. The file
//! being sent is never deleted. Each deleted file is recorded, and the list
//! is sent to the receiver; deleted records are reported as dropped.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::outbox::Outbox;
use super::send::{self, Waiting};
use super::wire::LostFile;
use crate::Locked;
use crate::node::Node;

/// An owner's settings for one stream (by name) on the sending device.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamOptions {
    /// Make room: below this much free space (MiB), the stream's oldest
    /// undelivered data is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_free_mib: Option<u64>,
    /// Streams of lower priority are reduced first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub priority: u8,
    /// The most bandwidth the stream uses (KiB/s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_kib: Option<u64>,
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// Free space for an unprivileged user on the file system holding `path`.
#[cfg(unix)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid C string; `s` is written by statvfs.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    Some(s.f_bavail as u64 * s.f_frsize as u64)
}

#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: `w` is NUL-terminated; the other outputs may be null.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            w.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Which file system holds `path`.
fn file_system(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(std::fs::metadata(path).ok()?.dev().to_string())
    }
    #[cfg(windows)]
    {
        let p = std::fs::canonicalize(path).ok()?;
        Some(
            p.components()
                .next()?
                .as_os_str()
                .to_string_lossy()
                .to_lowercase(),
        )
    }
}

/// The files a stream deleted to make room: `<home>/streams/lost/<name>`,
/// one JSON line each, and how many of them the receiver was told of.
fn lost_paths(home: &Path, name: &str) -> (PathBuf, PathBuf) {
    let dir = home.join("streams").join("lost");
    (
        dir.join(format!("{name}.jsonl")),
        dir.join(format!("{name}.reported")),
    )
}

fn record_lost(home: &Path, name: &str, f: &LostFile) -> Result<()> {
    let (log, _) = lost_paths(home, name);
    if let Some(p) = log.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    writeln!(out, "{}", serde_json::to_string(f)?)?;
    Ok(())
}

/// The files deleted to make room: all of them, and how many the receiver
/// was told of.
pub fn lost(home: &Path, name: &str) -> (Vec<LostFile>, usize) {
    let (log, reported) = lost_paths(home, name);
    let all = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let told = std::fs::read_to_string(reported)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    (all, told)
}

/// The receiver was told of the first `n` files deleted.
pub fn reported(home: &Path, name: &str, n: usize) -> Result<()> {
    std::fs::write(lost_paths(home, name).1, n.to_string())?;
    Ok(())
}

/// A stream that may make room.
struct Candidate {
    name: String,
    keep_free: u64,
    priority: u8,
    /// Its backlog folder (a watched folder, or an outbox's).
    folder: PathBuf,
    /// Its files there, oldest first (read when first needed).
    files: Option<VecDeque<Waiting>>,
    watch: super::Watch,
    outbox: Option<Arc<Outbox>>,
}

impl Node {
    /// Makes room where streams ask for it (see the module).
    pub(super) fn make_room(&self) {
        let (options, watches) = {
            let cfg = self.config.locked();
            (cfg.streams.options.clone(), cfg.streams.watches.clone())
        };
        if options.values().all(|o| o.keep_free_mib.is_none()) {
            return;
        }
        let mut groups: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        let mut add = |w: super::Watch, outbox: Option<Arc<Outbox>>| {
            let Some(o) = options.get(&w.name) else {
                return;
            };
            let Some(mib) = o.keep_free_mib else { return };
            let folder = match &outbox {
                Some(ob) if ob.is_records() => ob.records_dir(),
                _ => w.folder.clone(),
            };
            let Some(fs) = file_system(&folder) else {
                return;
            };
            groups.entry(fs).or_default().push(Candidate {
                name: w.name.clone(),
                keep_free: mib << 20,
                priority: o.priority,
                folder,
                files: None,
                watch: w,
                outbox,
            });
        };
        for w in watches {
            add(w, None);
        }
        for ob in send::outboxes(&self.home) {
            add(send::program_watch(&ob), Some(ob));
        }
        for (_, mut group) in groups {
            group.sort_by_key(|c| c.priority);
            // Bounded, so a file system that never frees up can't hold
            // this forever; the next round goes on.
            for _ in 0..10_000 {
                let Some(free) = free_space(&group[0].folder) else {
                    break;
                };
                let mut freed = false;
                for c in group.iter_mut().filter(|c| free < c.keep_free) {
                    match self.delete_oldest(c) {
                        Ok(true) => {
                            freed = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(e) => log::warn!("stream {}: making room: {e:#}", c.name),
                    }
                }
                if !freed {
                    break;
                }
            }
        }
    }

    /// Deletes `c`'s oldest undelivered item; false if it has none to
    /// delete.
    fn delete_oldest(&self, c: &mut Candidate) -> Result<bool> {
        if let Some(ob) = c.outbox.as_ref().filter(|ob| ob.is_records()) {
            return Ok(match ob.drop_oldest_unsent()? {
                Some((from, to)) => {
                    log::warn!(
                        "stream {}: deleted records {from}-{to} to make room",
                        c.name
                    );
                    true
                }
                None => false,
            });
        }
        let files = c
            .files
            .get_or_insert_with(|| send::scan(&c.watch).into_iter().collect());
        while let Some(f) = files.pop_front() {
            if send::is_sending(&f.abs) {
                continue;
            }
            let hash = match super::receive::hash_file(&f.abs) {
                Ok(h) => h,
                // Gone meanwhile (delivered, or removed).
                Err(_) => continue,
            };
            std::fs::remove_file(&f.abs)?;
            record_lost(
                &self.home,
                &c.name,
                &LostFile {
                    path: f.rel.clone(),
                    size: f.size,
                    time_ms: f.mtime_ms,
                    hash,
                },
            )?;
            log::warn!("stream {}: deleted {} to make room", c.name, f.rel);
            send::note_lost(&self.home, &c.name, f.size);
            return Ok(true);
        }
        Ok(false)
    }
}

/// Whether files were deleted that the receiver hasn't heard of.
pub fn has_unreported(home: &Path, name: &str) -> bool {
    let (log, _) = lost_paths(home, name);
    log.exists() && {
        let (all, told) = lost(home, name);
        all.len() > told
    }
}

/// The lost files not yet reported, in messages of at most `per` each.
pub fn unreported(home: &Path, name: &str, per: usize) -> (Vec<Vec<LostFile>>, usize) {
    let (all, told) = lost(home, name);
    let total = all.len();
    let rest: Vec<LostFile> = all.into_iter().skip(told).collect();
    (rest.chunks(per).map(<[LostFile]>::to_vec).collect(), total)
}

/// Options, by stream name, for `stream status`.
pub fn describe(o: &StreamOptions) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(mib) = o.keep_free_mib {
        out.push(format!(
            "makes room below {mib} MiB free (priority {})",
            o.priority
        ));
    }
    if let Some(k) = o.rate_kib {
        out.push(format!("at most {k} KiB/s"));
    }
    out
}
