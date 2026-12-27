//! Records as bytes: in batches, and in the segments on disk.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result};

use super::Rec;
use crate::stream::Clock;

pub(super) fn clock_byte(c: Clock) -> u8 {
    match c {
        Clock::Network => 1,
        Clock::Gps => 2,
        Clock::Unknown => 0,
    }
}

pub(in crate::stream) fn clock_of(b: u8) -> Clock {
    match b {
        1 => Clock::Network,
        2 => Clock::Gps,
        _ => Clock::Unknown,
    }
}

pub(super) fn read_segment(path: &Path) -> Result<Vec<Rec>> {
    let mut buf = Vec::new();
    File::open(path)?.read_to_end(&mut buf)?;
    decode_records(&buf, true).with_context(|| path.display().to_string())
}

/// Records as encoded in segments (`numbered`) and in batches: [number
/// u64,] time i64, clock u8, length u32 (little-endian), data.
pub(in crate::stream) fn decode_records(mut buf: &[u8], numbered: bool) -> Result<Vec<Rec>> {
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
        let clock = clock_of(take(&mut buf, 1)?.first().copied().unwrap_or_default());
        let len = u32::from_le_bytes(take(&mut buf, 4)?.try_into().unwrap_or_default()) as usize;
        anyhow::ensure!(
            len <= crate::stream::records::RECORD_MAX,
            "a record of {len} bytes"
        );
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
pub(in crate::stream) fn encode_records(recs: &[Rec]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in recs {
        out.extend_from_slice(&r.time_ms.to_le_bytes());
        out.push(clock_byte(r.clock));
        out.extend_from_slice(&(r.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&r.data);
    }
    out
}

pub(super) fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
