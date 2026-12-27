//! A program stream's outbox on the sender: the records and files handed
//! over by programs, until the receiver acknowledges them.
//!
//! Items stay in memory within the stream's budget. Beyond it, the oldest
//! are written to disk (records into segment files, files into the
//! stream's backlog folder), or, for a stream without durability, dropped.
//! When the daemon stops, every item in memory is written to disk. The
//! disk holds records up to a limit, beyond which the oldest are dropped;
//! dropped records are reported to the receiver by their numbers.
//!
//! Records are numbered in order. Numbers are reserved on disk a block at
//! a time, so they only increase, across restarts too, without a write per
//! record.

mod data;
mod encoding;

pub use data::FileData;
pub(super) use encoding::{decode_records, encode_records};

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use remotesync_stream::proto::{Content, Open};

use super::Clock;
use crate::Locked;
use encoding::{clock_byte, read_segment, write_synced};

/// Record numbers reserved on disk at a time.
const SEQ_BLOCK: u64 = 1_000_000;
/// Records kept on disk at most, by default.
pub const DISK_RECORDS_MAX: u64 = 1 << 30;

/// A record, numbered.
#[derive(Debug, Clone, PartialEq)]
pub struct Rec {
    pub seq: u64,
    pub time_ms: i64,
    pub clock: Clock,
    pub data: Vec<u8>,
}

/// A file handed over, in memory.
#[derive(Debug, Clone)]
pub struct FileItem {
    pub id: u64,
    /// Relative, `/`-separated.
    pub path: String,
    pub time_ms: i64,
    pub clock: Clock,
    pub len: u64,
    pub data: FileData,
}

/// Records spilled to disk: numbers `first..=last`.
#[derive(Debug, Clone)]
struct Segment {
    first: u64,
    last: u64,
    path: PathBuf,
    bytes: u64,
}

/// What a stream's outbox holds, for its status.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Held {
    pub memory_items: u64,
    pub memory_bytes: u64,
    pub disk_records: u64,
    pub disk_bytes: u64,
    pub dropped: u64,
}

#[derive(Default)]
struct Inner {
    /// The next record's number, and the end of the numbers reserved.
    next_seq: u64,
    reserved: u64,
    acked: u64,
    records: VecDeque<Rec>,
    files: VecDeque<FileItem>,
    mem_bytes: u64,
    segments: Vec<Segment>,
    /// Record numbers dropped, not yet reported.
    dropped: Vec<(u64, u64)>,
    dropped_total: u64,
    next_file: u64,
    /// The segment last read, for the next batch.
    cache: Option<(PathBuf, Vec<Rec>)>,
    /// The last record sent in the current session.
    sent: u64,
}

/// One stream's outbox.
pub struct Outbox {
    pub def: Open,
    /// The receiving device's ID.
    pub device: String,
    dir: PathBuf,
    inner: Mutex<Inner>,
    /// Woken when items arrive, and when a program feeding it leaves.
    pub arrived: tokio::sync::Notify,
    disk_max: u64,
    /// The programs connected to feed it.
    feeders: std::sync::atomic::AtomicUsize,
}

/// A program connected to feed an outbox, until dropped.
pub struct Feeding(Arc<Outbox>);

impl Drop for Feeding {
    fn drop(&mut self) {
        self.0
            .feeders
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.0.arrived.notify_one();
    }
}

impl Outbox {
    /// The outbox of stream `def` (to device `device`, an ID) in `dir`,
    /// with what an earlier run left on disk.
    pub fn open(dir: PathBuf, def: Open, device: String) -> Result<Arc<Outbox>> {
        std::fs::create_dir_all(dir.join("records"))?;
        std::fs::create_dir_all(dir.join("files"))?;
        std::fs::write(
            dir.join("stream.json"),
            serde_json::to_vec_pretty(&serde_json::json!({ "open": def, "device": device }))?,
        )?;
        let mut segments: Vec<Segment> = std::fs::read_dir(dir.join("records"))?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let (a, b) = name.strip_suffix(".seg")?.split_once('-')?;
                Some(Segment {
                    first: a.parse().ok()?,
                    last: b.parse().ok()?,
                    path: e.path(),
                    bytes: e.metadata().ok()?.len(),
                })
            })
            .collect();
        segments.sort_by_key(|s| s.first);
        let stored: u64 = std::fs::read_to_string(dir.join("seq"))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(1);
        let next_seq = stored.max(segments.last().map_or(1, |s| s.last + 1));
        let ob = Outbox {
            def,
            device,
            dir,
            inner: Mutex::new(Inner {
                next_seq,
                reserved: next_seq,
                segments,
                ..Inner::default()
            }),
            arrived: tokio::sync::Notify::new(),
            disk_max: DISK_RECORDS_MAX,
            feeders: std::sync::atomic::AtomicUsize::new(0),
        };
        Ok(Arc::new(ob))
    }

    /// A program feeds this outbox while the returned value is kept: its
    /// stream stays open meanwhile, however long between records.
    pub fn feed(self: &Arc<Self>) -> Feeding {
        self.feeders
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Feeding(self.clone())
    }

    /// Whether a program is connected to feed this outbox.
    pub fn fed(&self) -> bool {
        self.feeders.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    /// The stream's backlog folder of files.
    pub fn files_dir(&self) -> PathBuf {
        self.dir.join("files")
    }

    /// The folder of records written to disk.
    pub fn records_dir(&self) -> PathBuf {
        self.dir.join("records")
    }

    /// Records up to `seq` are sent (in this session; not yet acknowledged).
    pub fn set_sent(&self, seq: u64) {
        self.inner.locked().sent = seq;
    }

    #[cfg(test)]
    pub fn sent(&self) -> u64 {
        self.inner.locked().sent
    }

    /// Deletes the oldest records on disk not yet sent, to make room: their
    /// numbers, reported as dropped.
    pub fn drop_oldest_unsent(&self) -> Result<Option<(u64, u64)>> {
        let mut i = self.inner.locked();
        let after = i.sent.max(i.acked);
        let Some(at) = i.segments.iter().position(|s| s.first > after) else {
            return Ok(None);
        };
        let s = i.segments.remove(at);
        std::fs::remove_file(&s.path)?;
        if i.cache.as_ref().is_some_and(|(p, _)| *p == s.path) {
            i.cache = None;
        }
        drop_range(&mut i, s.first, s.last);
        Ok(Some((s.first, s.last)))
    }

    fn durable(&self) -> bool {
        self.def.durable
    }

    pub fn is_records(&self) -> bool {
        matches!(self.def.content, Content::Records { .. })
    }

    /// Takes a record.
    pub fn push_record(&self, time_ms: i64, clock: Clock, data: Vec<u8>) -> Result<()> {
        let mut i = self.inner.locked();
        if i.next_seq >= i.reserved {
            let reserved = i.next_seq + SEQ_BLOCK;
            write_synced(&self.dir.join("seq"), reserved.to_string().as_bytes())?;
            i.reserved = reserved;
        }
        let seq = i.next_seq;
        i.next_seq += 1;
        i.mem_bytes += data.len() as u64;
        i.records.push_back(Rec {
            seq,
            time_ms,
            clock,
            data,
        });
        self.keep_within(&mut i)?;
        drop(i);
        self.arrived.notify_one();
        Ok(())
    }

    /// Takes a file.
    pub fn push_file(
        &self,
        path: String,
        time_ms: i64,
        clock: Clock,
        len: u64,
        data: FileData,
    ) -> Result<()> {
        let mut i = self.inner.locked();
        let id = i.next_file;
        i.next_file += 1;
        i.mem_bytes += len;
        i.files.push_back(FileItem {
            id,
            path,
            time_ms,
            clock,
            len,
            data,
        });
        self.keep_within(&mut i)?;
        drop(i);
        self.arrived.notify_one();
        Ok(())
    }

    fn over(&self, i: &Inner) -> bool {
        let items = (i.records.len() + i.files.len()) as u64;
        let m = self.def.memory;
        m.items.is_some_and(|n| items > n) || m.bytes.is_some_and(|n| i.mem_bytes > n)
    }

    /// Keeps memory within the budget: the oldest to disk, or dropped.
    fn keep_within(&self, i: &mut Inner) -> Result<()> {
        if !self.over(i) {
            return Ok(());
        }
        if self.durable() {
            // Spill to half the budget, so segments aren't tiny.
            let target = Open {
                memory: remotesync_stream::proto::Memory {
                    items: self.def.memory.items.map(|n| n / 2),
                    bytes: self.def.memory.bytes.map(|n| n / 2),
                },
                ..self.def.clone()
            };
            let half = |i: &Inner| {
                let items = (i.records.len() + i.files.len()) as u64;
                target.memory.items.is_some_and(|n| items > n)
                    || target.memory.bytes.is_some_and(|n| i.mem_bytes > n)
            };
            let mut spill = Vec::new();
            while half(i)
                && let Some(r) = i.records.pop_front()
            {
                i.mem_bytes -= r.data.len() as u64;
                spill.push(r);
            }
            self.spill_records(i, spill)?;
            while half(i)
                && let Some(f) = i.files.pop_front()
            {
                i.mem_bytes -= f.len;
                self.spill_file(&f)?;
            }
            self.keep_disk_within(i)?;
        } else {
            while self.over(i) {
                if let Some(r) = i.records.pop_front() {
                    i.mem_bytes -= r.data.len() as u64;
                    drop_range(i, r.seq, r.seq);
                } else if let Some(f) = i.files.pop_front() {
                    i.mem_bytes -= f.len;
                    i.dropped_total += 1;
                    log::warn!("stream {}: dropped {} (memory full)", self.def.name, f.path);
                } else {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Writes `recs` (in order) as one segment.
    fn spill_records(&self, i: &mut Inner, recs: Vec<Rec>) -> Result<()> {
        let (Some(first), Some(last)) = (recs.first(), recs.last()) else {
            return Ok(());
        };
        let path = self
            .dir
            .join("records")
            .join(format!("{}-{}.seg", first.seq, last.seq));
        let mut w = BufWriter::new(File::create(&path)?);
        for r in &recs {
            w.write_all(&r.seq.to_le_bytes())?;
            w.write_all(&r.time_ms.to_le_bytes())?;
            w.write_all(&[clock_byte(r.clock)])?;
            w.write_all(&(r.data.len() as u32).to_le_bytes())?;
            w.write_all(&r.data)?;
        }
        let f = w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        let bytes = f.metadata()?.len();
        i.segments.push(Segment {
            first: first.seq,
            last: last.seq,
            path,
            bytes,
        });
        Ok(())
    }

    /// Writes a file into the backlog folder, its time as its
    /// modification time.
    fn spill_file(&self, f: &FileItem) -> Result<()> {
        let rel = super::relative_path(&f.path)?;
        let dest = super::receive::free_name(&self.files_dir().join(rel));
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        let tmp = dest.with_file_name(format!(
            ".{}.tmp",
            dest.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let mut out = File::create(&tmp)?;
        let mut at = 0;
        while at < f.len {
            let chunk = f.data.read_at(at, (f.len - at).min(1 << 20) as usize)?;
            if chunk.is_empty() {
                break;
            }
            at += chunk.len() as u64;
            out.write_all(&chunk)?;
        }
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(f.time_ms.max(0) as u64);
        let _ = out.set_modified(t);
        out.sync_all()?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    /// Drops the oldest segments beyond the disk limit.
    fn keep_disk_within(&self, i: &mut Inner) -> Result<()> {
        while i.segments.iter().map(|s| s.bytes).sum::<u64>() > self.disk_max
            && i.segments.len() > 1
        {
            let s = i.segments.remove(0);
            std::fs::remove_file(&s.path)?;
            drop_range(i, s.first, s.last);
            log::warn!(
                "stream {}: dropped records {}-{} (disk limit)",
                self.def.name,
                s.first,
                s.last
            );
        }
        Ok(())
    }

    /// Records after number `after`, oldest first (from disk, then
    /// memory): up to `max` of them and `max_bytes` of their data, but at
    /// least one if there is one.
    pub fn records_after(&self, after: u64, max: usize, max_bytes: usize) -> Result<Vec<Rec>> {
        let mut i = self.inner.locked();
        let mut out = Vec::new();
        let mut bytes = 0;
        // Takes `r` if it fits; false once the batch is full.
        let mut take = |r: &Rec, out: &mut Vec<Rec>| {
            if out.len() >= max || (!out.is_empty() && bytes + r.data.len() > max_bytes) {
                return false;
            }
            bytes += r.data.len();
            out.push(r.clone());
            true
        };
        let segs: Vec<Segment> = i
            .segments
            .iter()
            .filter(|s| s.last > after)
            .cloned()
            .collect();
        for s in segs {
            let recs = match &i.cache {
                Some((p, r)) if *p == s.path => r.clone(),
                _ => {
                    let r = read_segment(&s.path)?;
                    i.cache = Some((s.path.clone(), r.clone()));
                    r
                }
            };
            for r in recs.iter().filter(|r| r.seq > after) {
                if !take(r, &mut out) {
                    return Ok(out);
                }
            }
        }
        for r in i.records.iter().filter(|r| r.seq > after) {
            if !take(r, &mut out) {
                break;
            }
        }
        Ok(out)
    }

    /// The receiver has every record up to `through`.
    pub fn ack(&self, through: u64) -> Result<()> {
        let mut i = self.inner.locked();
        i.acked = i.acked.max(through);
        let done: Vec<Segment> = i
            .segments
            .iter()
            .filter(|s| s.last <= through)
            .cloned()
            .collect();
        for s in &done {
            let _ = std::fs::remove_file(&s.path);
        }
        i.segments.retain(|s| s.last > through);
        if i.cache
            .as_ref()
            .is_some_and(|(p, _)| done.iter().any(|s| &s.path == p))
        {
            i.cache = None;
        }
        while i.records.front().is_some_and(|r| r.seq <= through) {
            if let Some(r) = i.records.pop_front() {
                i.mem_bytes -= r.data.len() as u64;
            }
        }
        // Numbers the receiver already has are never used again.
        if i.next_seq <= through {
            i.next_seq = through + 1;
            if i.next_seq >= i.reserved {
                i.reserved = i.next_seq + SEQ_BLOCK;
                write_synced(&self.dir.join("seq"), i.reserved.to_string().as_bytes())?;
            }
        }
        Ok(())
    }

    /// Record numbers dropped since last asked, to report.
    pub fn take_dropped(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut self.inner.locked().dropped)
    }

    /// The files in memory, oldest first.
    pub fn files(&self) -> Vec<FileItem> {
        self.inner.locked().files.iter().cloned().collect()
    }

    /// The receiver has file `id`.
    pub fn remove_file(&self, id: u64) {
        let mut i = self.inner.locked();
        if let Some(pos) = i.files.iter().position(|f| f.id == id)
            && let Some(f) = i.files.remove(pos)
        {
            i.mem_bytes -= f.len;
        }
    }

    /// Whether anything waits (records after the last acknowledged, files
    /// in memory or on disk).
    pub fn waiting(&self) -> bool {
        let i = self.inner.locked();
        !i.records.is_empty()
            || !i.files.is_empty()
            || !i.segments.is_empty()
            || std::fs::read_dir(self.files_dir()).is_ok_and(|mut d| d.next().is_some())
    }

    /// Writes everything in memory to disk (the daemon stopping), if the
    /// stream is durable.
    pub fn persist(&self) -> Result<()> {
        if !self.durable() {
            return Ok(());
        }
        let mut i = self.inner.locked();
        let recs: Vec<Rec> = i.records.drain(..).collect();
        self.spill_records(&mut i, recs)?;
        let files: Vec<FileItem> = i.files.drain(..).collect();
        for f in &files {
            self.spill_file(f)?;
        }
        i.mem_bytes = 0;
        Ok(())
    }

    pub fn held(&self) -> Held {
        let i = self.inner.locked();
        Held {
            memory_items: (i.records.len() + i.files.len()) as u64,
            memory_bytes: i.mem_bytes,
            disk_records: i.segments.iter().map(|s| s.last + 1 - s.first).sum(),
            disk_bytes: i.segments.iter().map(|s| s.bytes).sum(),
            dropped: i.dropped_total,
        }
    }
}

fn drop_range(i: &mut Inner, first: u64, last: u64) {
    i.dropped_total += last + 1 - first;
    match i.dropped.last_mut() {
        Some((_, end)) if *end + 1 == first => *end = last,
        _ => i.dropped.push((first, last)),
    }
}

#[cfg(test)]
mod tests;
