//! `remotesync.stream/1` on the wire. Control messages are JSON, each
//! preceded by its length (u32, big-endian). After an answer to continue
//! from byte N, the sender writes the rest of the file, raw (its size less
//! N bytes), and the receiver then answers with an acknowledgement or a
//! failure.
//!
//! Sender: `Open`; receiver: `Opened` or `Refused`. Then, per file:
//! `Offer`; receiver: `Have`, `From`, or `Fail`. After the data: `Ack` or
//! `Fail`. Last, the sender's `Done`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{Clock, Every};

/// Largest control message.
const MAX: usize = 64 << 10;

/// From the sender.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Up {
    Open {
        name: String,
        content: Content,
        #[serde(default)]
        every: Every,
    },
    Offer(Offer),
    /// No more files for now.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Files,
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

/// From the receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Down {
    Opened,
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
