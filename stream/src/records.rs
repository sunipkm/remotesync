//! The receiver's writer for streams of records, in the `datastor` layout
//! (so the tools that read `datastor` files read these):
//!
//! - binary (`.bin`): frames of `FRME`, the frame's size (u32 LE: 4 + the
//!   data + its padding), the data's size (u32 LE), the data, and 1 to 4
//!   bytes of `0xFF` padding to a 4-byte boundary; the first frame is the
//!   header text;
//! - JSONL (`.json`): the line `{"header":"…"}`, then one record per line;
//! - raw (`.raw`): the records' bytes, one after another.
//!
//! Files are named by their period: `YYYYMMDD/YYYYMMDDHH0000.ext` (hourly),
//! `YYYYMMDD/YYYYMMDD000000.ext` (daily), or by their first record's time
//! (`YYYYMMDD/YYYYMMDDHHMMSS.nnnnnnnnn.ext`) for files ended by a count, a
//! size, or one per record. A file is written in staging and moved into
//! the stream's folder when it ends: at its boundary, when a record of
//! another period arrives, or a while after its period has passed. A
//! record for a period whose file has already moved starts another file
//! for that period (`~1` beside the first); a moved file is never opened
//! again. With packing, a day's files wait in staging until the day ends,
//! and move as `YYYYMMDD.tar.gz`.
//!
//! The stream's staging folder mirrors its folder in the repository: the
//! file that will be `<stream>/X` is written at `<staging>/X` while open,
//! so a reader finds the data still arriving by the same relative path.
//! Each batch of records reaches the open file as it arrives (`flush`);
//! it is synced to disk before it is acknowledged (`sync`).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::proto::{Boundary, Format};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};

/// How long after its period a file waits for late records.
pub const GRACE_MS: i64 = 60_000;
/// Largest record.
pub const RECORD_MAX: usize = crate::proto::RECORD_MAX as usize;

const PAD: [u8; 4] = [0xff; 4];

fn utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

fn extension(format: Format) -> &'static str {
    match format {
        Format::Binary => "bin",
        Format::Jsonl => "json",
        Format::Raw => "raw",
    }
}

/// Writes one binary frame.
pub fn write_frame(w: &mut impl Write, data: &[u8]) -> Result<()> {
    let len = u32::try_from(data.len()).context("a record over 4 GiB")?;
    let pad = 4 - (len % 4);
    let frame = len.checked_add(4 + pad).context("a record over 4 GiB")?;
    w.write_all(b"FRME")?;
    w.write_all(&frame.to_le_bytes())?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(data)?;
    w.write_all(PAD.get(..pad as usize).unwrap_or_default())?;
    Ok(())
}

/// The file open now.
struct Open {
    /// Its period key (hour or day); none for count and size boundaries.
    period: Option<String>,
    /// The day it belongs to (`YYYYMMDD`).
    day: String,
    /// Relative to the stream's folder.
    rel: PathBuf,
    /// In staging.
    path: PathBuf,
    out: BufWriter<File>,
    records: u64,
    bytes: u64,
    /// The end of its period (Unix ms), for hourly and daily files.
    ends_ms: Option<i64>,
}

/// One stream's writer.
pub struct Writer {
    /// The stream's folder in the repository.
    dir: PathBuf,
    /// Its staging folder (one per stream), organized as `dir`.
    staging: PathBuf,
    format: Format,
    boundary: Boundary,
    pack: bool,
    header: String,
    open: Option<Open>,
    /// Files moved, or packed, since created.
    pub closed: u64,
}

impl Writer {
    pub fn new(
        dir: PathBuf,
        staging: PathBuf,
        format: Format,
        boundary: Boundary,
        pack: bool,
        header: String,
    ) -> Result<Writer> {
        std::fs::create_dir_all(&staging)?;
        if let Boundary::Records(0) | Boundary::Bytes(0) = boundary {
            bail!("a file boundary of 0");
        }
        Ok(Writer {
            dir,
            staging,
            format,
            boundary,
            pack,
            header,
            open: None,
            closed: 0,
        })
    }

    /// The period a record of time `ms` belongs to, and when it ends.
    fn period(&self, ms: i64) -> (Option<String>, Option<i64>) {
        let t = utc(ms);
        match self.boundary {
            Boundary::Hour => {
                let start = ms - ms.rem_euclid(3_600_000);
                (
                    Some(t.format("%Y%m%d%H").to_string()),
                    Some(start + 3_600_000),
                )
            }
            Boundary::Day => {
                let start = ms - ms.rem_euclid(86_400_000);
                (
                    Some(t.format("%Y%m%d").to_string()),
                    Some(start + 86_400_000),
                )
            }
            _ => (None, None),
        }
    }

    /// Writes a record of time `ms`.
    pub fn write(&mut self, ms: i64, data: &[u8]) -> Result<()> {
        if data.len() > RECORD_MAX {
            bail!("a record of {} bytes", data.len());
        }
        let (period, ends_ms) = self.period(ms);
        let day = utc(ms).format("%Y%m%d").to_string();
        // Another period (an hour, a day; for counts and sizes, a day):
        // the open file ends.
        if let Some(o) = &self.open
            && (o.period != period || o.day != day)
        {
            self.close()?;
        }
        if self.open.is_none() {
            self.open_file(ms, period, day, ends_ms)?;
        }
        let Some(o) = self.open.as_mut() else {
            bail!("no file open");
        };
        match self.format {
            Format::Binary => write_frame(&mut o.out, data)?,
            Format::Jsonl => {
                // One JSON value per line: refused otherwise, as it would
                // break the file for every reader.
                let line = data.strip_suffix(b"\n").unwrap_or(data);
                if line.contains(&b'\n')
                    || serde_json::from_slice::<serde_json::Value>(line).is_err()
                {
                    bail!("a JSONL record that is not one line of JSON");
                }
                o.out.write_all(line)?;
                o.out.write_all(b"\n")?;
            }
            Format::Raw => o.out.write_all(data)?,
        }
        o.records += 1;
        o.bytes += data.len() as u64;
        let full = match self.boundary {
            Boundary::Each => true,
            Boundary::Records(n) => o.records >= n,
            Boundary::Bytes(n) => o.bytes >= n,
            Boundary::Hour | Boundary::Day => false,
        };
        if full {
            self.close()?;
        }
        Ok(())
    }

    fn open_file(
        &mut self,
        ms: i64,
        period: Option<String>,
        day: String,
        ends_ms: Option<i64>,
    ) -> Result<()> {
        let t = utc(ms);
        let ext = extension(self.format);
        let name = match self.boundary {
            Boundary::Hour => t.format("%Y%m%d%H0000").to_string(),
            Boundary::Day => t.format("%Y%m%d000000").to_string(),
            _ => t.format("%Y%m%d%H%M%S.%f").to_string(),
        };
        let rel = Path::new(&day).join(format!("{name}.{ext}"));
        let path = free_name(&self.staging.join(&rel));
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut out = BufWriter::new(
            File::options()
                .create_new(true)
                .write(true)
                .open(&path)
                .with_context(|| path.display().to_string())?,
        );
        match self.format {
            Format::Binary => write_frame(&mut out, self.header.as_bytes())?,
            Format::Jsonl => {
                serde_json::to_writer(&mut out, &serde_json::json!({ "header": self.header }))?;
                out.write_all(b"\n")?;
            }
            Format::Raw => {}
        }
        self.open = Some(Open {
            period,
            day,
            rel,
            path,
            out,
            records: 0,
            bytes: 0,
            ends_ms,
        });
        Ok(())
    }

    /// Hands the records so far to the open file, for readers of the data
    /// still arriving (not yet synced to disk).
    pub fn flush(&mut self) -> Result<()> {
        if let Some(o) = self.open.as_mut() {
            o.out.flush()?;
        }
        Ok(())
    }

    /// Writes everything so far to disk (before acknowledging it).
    pub fn sync(&mut self) -> Result<()> {
        if let Some(o) = self.open.as_mut() {
            o.out.flush()?;
            o.out.get_ref().sync_data()?;
        }
        Ok(())
    }

    /// Ends the open file: into the stream's folder, or (packing) it
    /// stays in its day's folder in staging until the day is packed.
    pub fn close(&mut self) -> Result<()> {
        let Some(mut o) = self.open.take() else {
            return Ok(());
        };
        o.out.flush()?;
        o.out.get_ref().sync_all()?;
        drop(o.out);
        if !self.pack {
            place(&o.path, &self.dir.join(&o.rel), None)?;
            // Its day's folder in staging, once empty.
            if let Some(p) = o.path.parent() {
                let _ = std::fs::remove_dir(p);
            }
        }
        self.closed += 1;
        Ok(())
    }

    /// Ends the open file once its period has passed by `now_ms` (and the
    /// grace for late records), and packs the days before `now_ms`'s.
    pub fn tick(&mut self, now_ms: i64) -> Result<()> {
        if let Some(o) = &self.open
            && o.ends_ms.is_some_and(|end| now_ms >= end + GRACE_MS)
        {
            self.close()?;
        }
        if self.pack {
            let today = utc(now_ms - GRACE_MS).format("%Y%m%d").to_string();
            self.pack_before(&today)?;
        }
        Ok(())
    }

    /// Packs every finished day before `today` into `YYYYMMDD.tar.gz` in
    /// the stream's folder.
    fn pack_before(&mut self, today: &str) -> Result<()> {
        let Ok(rd) = std::fs::read_dir(&self.staging) else {
            return Ok(());
        };
        let open_day = self.open.as_ref().map(|o| o.day.clone());
        for e in rd.flatten() {
            let day = e.file_name().to_string_lossy().into_owned();
            // Day folders only (`YYYYMMDD`).
            if day.len() != 8 || !day.bytes().all(|b| b.is_ascii_digit()) || !e.path().is_dir() {
                continue;
            }
            if day.as_str() >= today || Some(&day) == open_day.as_ref() {
                continue;
            }
            let tmp = self.staging.join(format!(".{day}.tar.gz"));
            {
                let gz = flate2::write::GzEncoder::new(
                    File::create(&tmp)?,
                    flate2::Compression::default(),
                );
                let mut tar = tar::Builder::new(gz);
                tar.append_dir_all(&day, e.path())?;
                let gz = tar.into_inner()?;
                gz.finish()?.sync_all()?;
            }
            place(&tmp, &self.dir.join(format!("{day}.tar.gz")), None)?;
            std::fs::remove_dir_all(e.path())?;
            self.closed += 1;
        }
        Ok(())
    }
}

impl Drop for Writer {
    /// A session ending (the sender gone) ends its file: records after it
    /// start another, never reopening one that moved.
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            log::warn!("stream: closing a file: {e:#}");
        }
    }
}

/// Moves the checked file `part` to `dest` (another name beside it if
/// `dest` is taken), atomically: a rename, or across file systems a copy
/// under a hidden name, written to disk, then renamed. Where it went.
pub fn place(part: &Path, dest: &Path, mtime_ms: Option<i64>) -> Result<PathBuf> {
    let parent = dest.parent().context("no folder")?;
    std::fs::create_dir_all(parent)?;
    let dest = free_name(dest);
    let time = mtime_ms
        .map(|ms| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64));
    if let (Some(t), Ok(f)) = (time, std::fs::File::options().write(true).open(part)) {
        let _ = f.set_modified(t);
    }
    if std::fs::rename(part, &dest).is_err() {
        let file = dest.file_name().context("no name")?.to_string_lossy();
        let tmp = parent.join(format!(".{file}.tmp"));
        std::fs::copy(part, &tmp)?;
        let f = std::fs::File::options().write(true).open(&tmp)?;
        if let Some(t) = time {
            let _ = f.set_modified(t);
        }
        f.sync_all()?;
        std::fs::rename(&tmp, &dest)?;
        std::fs::remove_file(part)?;
    }
    Ok(dest)
}

/// `dest`, or `name~1.ext`, `name~2.ext`, … if taken.
pub fn free_name(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = dest
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|i| dest.with_file_name(format!("{stem}~{i}{ext}")))
        .find(|p| !p.exists())
        .unwrap_or_else(|| dest.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;
    /// 2026-12-17 13:00:00 UTC.
    const T: i64 = 1_797_512_400_000;

    fn writer(format: Format, boundary: Boundary, pack: bool) -> (tempfile::TempDir, Writer) {
        let dir = tempfile::tempdir().unwrap();
        let w = Writer::new(
            dir.path().join("out"),
            dir.path().join("staging"),
            format,
            boundary,
            pack,
            "test".into(),
        )
        .unwrap();
        (dir, w)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = walk(dir)
            .into_iter()
            .map(|p| {
                p.strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        out.sort();
        out
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                out.extend(walk(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[test]
    fn binary_frames_are_datastors() {
        let mut v = Vec::new();
        write_frame(&mut v, b"abcd").unwrap();
        // Aligned data still gets 4 bytes of padding, as datastor writes.
        assert_eq!(v, b"FRME\x0c\0\0\0\x04\0\0\0abcd\xff\xff\xff\xff");
        let mut v = Vec::new();
        write_frame(&mut v, b"abcde").unwrap();
        assert_eq!(&v[4..8], &12u32.to_le_bytes());
        assert_eq!(v.len(), 12 + 5 + 3);
    }

    #[test]
    fn hourly_files_end_with_their_hour_and_late_records_start_another() {
        let (d, mut w) = writer(Format::Jsonl, Boundary::Hour, false);
        w.write(T + 10, b"{\"a\":1}").unwrap();
        w.write(T + 20, b"{\"a\":2}\n").unwrap();
        // The next hour: the first file moves.
        w.write(T + H, b"{\"a\":3}").unwrap();
        // A late record of the first hour: another file for that hour.
        w.write(T + 30, b"{\"a\":4}").unwrap();
        w.tick(T + 3 * H).unwrap();
        let out = d.path().join("out");
        assert_eq!(
            files(&out),
            [
                "20261217/20261217130000.json",
                "20261217/20261217130000~1.json",
                "20261217/20261217140000.json"
            ]
        );
        let first = std::fs::read_to_string(out.join("20261217/20261217130000.json")).unwrap();
        assert_eq!(first, "{\"header\":\"test\"}\n{\"a\":1}\n{\"a\":2}\n");
        assert!(w.write(T, b"not json").is_err());
        assert!(w.write(T, b"{}\n{}").is_err());
    }

    #[test]
    fn counts_sizes_and_single_records_end_files() {
        let (d, mut w) = writer(Format::Raw, Boundary::Records(2), false);
        for i in 0..5 {
            w.write(T + i, b"xy").unwrap();
        }
        drop(w);
        // Two, two, and the last one when the session ended.
        assert_eq!(files(&d.path().join("out")).len(), 3);
        let (d, mut w) = writer(Format::Binary, Boundary::Each, false);
        w.write(T, b"a").unwrap();
        w.write(T, b"b").unwrap();
        // Same millisecond: the second beside the first.
        assert_eq!(
            files(&d.path().join("out")),
            [
                "20261217/20261217130000.000000000.bin",
                "20261217/20261217130000.000000000~1.bin"
            ]
        );
    }

    #[test]
    fn the_open_file_is_at_its_final_relative_path_in_staging() {
        let (d, mut w) = writer(Format::Jsonl, Boundary::Hour, false);
        w.write(T, br#"{"i":1}"#).unwrap();
        // Not yet flushed: the header alone may be buffered.
        w.flush().unwrap();
        let open = d.path().join("staging/20261217/20261217130000.json");
        let text = std::fs::read_to_string(&open).unwrap();
        assert!(text.ends_with("{\"i\":1}\n"), "{text}");
        assert!(files(&d.path().join("out")).is_empty());
        // Closed: moved to the same relative path; staging left empty.
        w.close().unwrap();
        assert_eq!(
            files(&d.path().join("out")),
            ["20261217/20261217130000.json"]
        );
        assert!(files(&d.path().join("staging")).is_empty());
        assert!(!d.path().join("staging/20261217").exists());
    }

    #[test]
    fn packed_days_move_as_tarballs_when_over() {
        let (d, mut w) = writer(Format::Binary, Boundary::Hour, true);
        w.write(T, b"a").unwrap();
        w.write(T + H, b"b").unwrap();
        w.tick(T + 2 * H).unwrap();
        // Still the same day: nothing in the stream's folder yet.
        assert!(files(&d.path().join("out")).is_empty());
        w.tick(T + 24 * H).unwrap();
        assert_eq!(files(&d.path().join("out")), ["20261217.tar.gz"]);
        let gz = File::open(d.path().join("out/20261217.tar.gz")).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(gz));
        let mut names: Vec<String> = tar
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".bin"))
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["20261217/20261217130000.bin", "20261217/20261217140000.bin"]
        );
    }
}
