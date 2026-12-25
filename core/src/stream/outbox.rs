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

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bytes::Bytes;
use remotesync_stream::proto::{Content, Open};

use super::Clock;
use crate::Locked;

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

/// A file's contents in memory.
#[derive(Debug, Clone)]
pub enum FileData {
    /// A file a program handed over, which may still change: it is read.
    Fd(Arc<File>),
    /// Memory that does not change: the program's, shared, or a copy.
    Bytes(Bytes),
}

impl FileData {
    /// The contents of a file that a program handed over: its memory, if
    /// the file is sealed.
    pub fn of(file: File) -> Result<FileData> {
        #[cfg(target_os = "linux")]
        if let Some(m) = remotesync_stream::shared::Shared::map(&file)? {
            return Ok(FileData::Bytes(Bytes::from_owner(m)));
        }
        Ok(FileData::Fd(Arc::new(file)))
    }

    /// Its bytes from `offset`, `len` of them, or fewer at its end. Shared
    /// memory is not copied.
    pub fn read_at(&self, offset: u64, len: usize) -> Result<Bytes> {
        match self {
            FileData::Bytes(b) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX).min(b.len());
                Ok(b.slice(start..start.saturating_add(len).min(b.len())))
            }
            FileData::Fd(f) => {
                #[cfg(unix)]
                use std::os::unix::fs::FileExt;
                #[cfg(windows)]
                use std::os::windows::fs::FileExt;
                let mut out = vec![0; len];
                let mut got = 0;
                while let Some(rest) = out.get_mut(got..).filter(|r| !r.is_empty()) {
                    #[cfg(unix)]
                    let n = f.read_at(rest, offset + got as u64)?;
                    #[cfg(windows)]
                    let n = f.seek_read(rest, offset + got as u64)?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                out.truncate(got);
                Ok(out.into())
            }
        }
    }

    /// BLAKE3 of the first `len` bytes, hex.
    pub fn hash(&self, len: u64) -> Result<String> {
        let mut h = blake3::Hasher::new();
        let mut at = 0;
        while at < len {
            let chunk = self.read_at(at, (len - at).min(1 << 20) as usize)?;
            if chunk.is_empty() {
                break;
            }
            at += chunk.len() as u64;
            h.update(&chunk);
        }
        Ok(h.finalize().to_hex().to_string())
    }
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

fn clock_byte(c: Clock) -> u8 {
    match c {
        Clock::Network => 1,
        Clock::Gps => 2,
        Clock::Unknown => 0,
    }
}

pub(super) fn clock_of(b: u8) -> Clock {
    match b {
        1 => Clock::Network,
        2 => Clock::Gps,
        _ => Clock::Unknown,
    }
}

fn read_segment(path: &Path) -> Result<Vec<Rec>> {
    let mut buf = Vec::new();
    File::open(path)?.read_to_end(&mut buf)?;
    decode_records(&buf, true).with_context(|| path.display().to_string())
}

/// Records as encoded in segments (`numbered`) and in batches: [number
/// u64,] time i64, clock u8, length u32 (little-endian), data.
pub(super) fn decode_records(mut buf: &[u8], numbered: bool) -> Result<Vec<Rec>> {
    let mut out = Vec::new();
    let take = |buf: &mut &[u8], n: usize| -> Result<Vec<u8>> {
        anyhow::ensure!(buf.len() >= n, "truncated records");
        let (a, b) = buf.split_at(n);
        *buf = b;
        Ok(a.to_vec())
    };
    while !buf.is_empty() {
        let seq = if numbered {
            u64::from_le_bytes(take(&mut buf, 8)?.try_into().unwrap_or_default())
        } else {
            0
        };
        let time_ms = i64::from_le_bytes(take(&mut buf, 8)?.try_into().unwrap_or_default());
        let clock = clock_of(take(&mut buf, 1)?[0]);
        let len = u32::from_le_bytes(take(&mut buf, 4)?.try_into().unwrap_or_default()) as usize;
        anyhow::ensure!(len <= super::records::RECORD_MAX, "a record of {len} bytes");
        let data = take(&mut buf, len)?;
        out.push(Rec {
            seq,
            time_ms,
            clock,
            data,
        });
    }
    Ok(out)
}

/// Encodes records for a batch (unnumbered: the batch says the first).
pub(super) fn encode_records(recs: &[Rec]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in recs {
        out.extend_from_slice(&r.time_ms.to_le_bytes());
        out.push(clock_byte(r.clock));
        out.extend_from_slice(&(r.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&r.data);
    }
    out
}

fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use remotesync_stream::proto::{Boundary, Format, Memory};

    #[test]
    fn making_room_drops_records_not_yet_sent() {
        let dir = tempfile::tempdir().unwrap();
        let mut def = Open::records("nas", "gps", Format::Jsonl, Boundary::Hour);
        def.memory = Memory {
            items: Some(10),
            bytes: None,
        };
        let ob = Outbox::open(dir.path().join("gps"), def, "nas".into()).unwrap();
        for i in 0..40 {
            ob.push_record(i, Clock::Network, vec![i as u8]).unwrap();
        }
        // Records 1-6 are sent: their segment stays; the next is dropped.
        ob.set_sent(6);
        let (from, to) = ob.drop_oldest_unsent().unwrap().unwrap();
        assert!(from > 6 && to >= from, "{from}-{to}");
        assert_eq!(ob.take_dropped(), vec![(from, to)]);
        let left: Vec<u64> = ob
            .records_after(0, 100, usize::MAX)
            .unwrap()
            .iter()
            .map(|r| r.seq)
            .collect();
        assert!(left.contains(&1) && !left.contains(&from));
    }

    fn outbox(dir: &Path, durable: bool, items: u64) -> Arc<Outbox> {
        let mut def = Open::records("nas", "gps", Format::Jsonl, Boundary::Hour);
        def.durable = durable;
        def.memory = Memory {
            items: Some(items),
            bytes: None,
        };
        Outbox::open(dir.to_path_buf(), def, "id".into()).unwrap()
    }

    fn push(ob: &Outbox, n: u64) {
        for k in 0..n {
            ob.push_record(k as i64, Clock::Network, vec![k as u8])
                .unwrap();
        }
    }

    #[test]
    fn beyond_memory_records_go_to_disk_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let ob = outbox(dir.path(), true, 4);
        push(&ob, 10);
        let h = ob.held();
        assert!(h.disk_records > 0 && h.memory_items <= 4, "{h:?}");
        let got = ob.records_after(0, 100, usize::MAX).unwrap();
        assert_eq!(
            got.iter().map(|r| r.seq).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        // Acknowledged: gone, from disk too.
        ob.ack(7).unwrap();
        assert_eq!(ob.records_after(0, 100, usize::MAX).unwrap().len(), 3);
        ob.ack(10).unwrap();
        assert_eq!(ob.held().disk_records, 0);
    }

    #[test]
    fn without_durability_the_oldest_are_dropped_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let ob = outbox(dir.path(), false, 3);
        push(&ob, 6);
        assert_eq!(
            ob.records_after(0, 100, usize::MAX)
                .unwrap()
                .iter()
                .map(|r| r.seq)
                .collect::<Vec<_>>(),
            [4, 5, 6]
        );
        assert_eq!(ob.take_dropped(), [(1, 3)]);
        assert_eq!(ob.held().dropped, 3);
    }

    #[test]
    fn numbers_only_increase_across_restarts_and_what_was_held_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ob = outbox(dir.path(), true, 100);
        push(&ob, 3);
        ob.persist().unwrap();
        drop(ob);
        let ob = outbox(dir.path(), true, 100);
        assert_eq!(ob.records_after(0, 10, usize::MAX).unwrap().len(), 3);
        push(&ob, 1);
        let last = ob
            .records_after(0, 10, usize::MAX)
            .unwrap()
            .last()
            .unwrap()
            .seq;
        assert!(last > 3, "{last}");
        // A receiver ahead of the numbers (records sent from memory, then a
        // crash): new ones are numbered after it.
        ob.ack(5_000_000).unwrap();
        push(&ob, 1);
        assert!(ob.records_after(0, 10, usize::MAX).unwrap()[0].seq > 5_000_000);
    }

    #[test]
    fn files_spill_into_the_backlog_folder_with_their_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut def = Open::files("nas", "camera", remotesync_stream::proto::Every::Day);
        def.memory = Memory {
            items: Some(1),
            bytes: None,
        };
        let ob = Outbox::open(dir.path().to_path_buf(), def, "id".into()).unwrap();
        for n in ["a.fits", "b.fits", "c.fits"] {
            ob.push_file(
                n.into(),
                1_700_000_000_000,
                Clock::Network,
                3,
                FileData::Bytes(Bytes::from_static(b"abc")),
            )
            .unwrap();
        }
        let spilled = dir.path().join("files").join("a.fits");
        assert_eq!(std::fs::read(&spilled).unwrap(), b"abc");
        let m = std::fs::metadata(&spilled).unwrap().modified().unwrap();
        assert_eq!(
            m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
            1_700_000_000_000
        );
        assert_eq!(ob.files().len(), 1);
        assert_eq!(
            FileData::Bytes(Bytes::from_static(b"abc")).hash(3).unwrap(),
            blake3::hash(b"abc").to_hex().to_string()
        );
    }

    #[test]
    fn batches_encode_and_decode() {
        let recs = vec![Rec {
            seq: 0,
            time_ms: -5,
            clock: Clock::Gps,
            data: b"xyz".to_vec(),
        }];
        assert_eq!(decode_records(&encode_records(&recs), false).unwrap(), recs);
        assert!(decode_records(&encode_records(&recs)[..5], false).is_err());
    }
}
