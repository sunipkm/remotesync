//! `remotesync.stream/1` on the wire. Control messages are JSON, each
//! preceded by its length (u32, big-endian). After an answer to continue
//! from byte N, the sender writes the rest of the file, raw (its size less
//! N bytes), and the receiver then answers with an acknowledgement or a
//! failure.
//!
//! Sender: `Open`; receiver: `Opened` or `Refused`. Then, for files, per
//! file: `Offer`; receiver: `Have`, `From`, or `Fail`. After the data:
//! `Ack` or `Fail`. For records: `Batch` messages, each followed by its
//! deflate-compressed records, and `Dropped` for records the sender lost
//! (for files, `Lost` lists those the sender deleted to make room);
//! the receiver answers `Acked` as it writes them to disk, every so many
//! records or after a while. Last, the sender's `Done`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use remotesync_stream::proto::Content;

use super::Clock;

/// Largest control message.
const MAX: usize = 64 << 10;

/// From the sender.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Up {
    Open {
        name: String,
        content: Content,
    },
    Offer(Offer),
    /// Records numbered `first`, `first + 1`, …: `count` of them, in
    /// `bytes` of deflate data that follow (each: time i64, clock u8,
    /// length u32, little-endian, then its data).
    Batch {
        first: u64,
        count: u32,
        bytes: u32,
    },
    /// The sender lost records `from..=to` (see the outbox).
    Dropped {
        from: u64,
        to: u64,
    },
    /// The sender deleted these files, undelivered, to make room.
    Lost {
        files: Vec<LostFile>,
    },
    /// No more files for now.
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    /// Relative to the sender's folder, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Its modification time (Unix ms), kept on the receiver.
    pub mtime_ms: i64,
    /// Its time for grouping (Unix ms), by `clock`.
    pub time_ms: i64,
    pub clock: Clock,
    /// BLAKE3, hex.
    pub hash: String,
}

/// A file deleted, undelivered, to make room on the sender.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LostFile {
    /// Relative to the sender's folder, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Its time (Unix ms).
    pub time_ms: i64,
    /// BLAKE3, hex.
    pub hash: String,
}

/// From the receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Down {
    /// For records: the last record number written (none yet).
    Opened {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last: Option<u64>,
    },
    /// Records up to `through` are written to disk.
    Acked {
        through: u64,
    },
    Refused {
        why: String,
    },
    /// Already delivered, identical: the sender may delete it.
    Have,
    /// Send from this byte.
    From {
        offset: u64,
    },
    /// In the repository.
    Ack,
    /// Not taken: `retry`, a failure that may pass (try again later).
    Fail {
        why: String,
        retry: bool,
    },
}

pub async fn write<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > MAX {
        bail!("a {len}-byte stream message");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}
