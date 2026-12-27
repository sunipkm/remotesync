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

mod file;
mod journal;
mod progress;
mod receive;
mod send;

pub use journal::{Journal, partial_path};
pub use progress::Progress;
pub use receive::{ReceiveOptions, receive};
pub use send::send;

use std::sync::atomic::Ordering;

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::protocol::{Msg, expect_msg, write_msg};

/// Files up to this size use rolling-checksum deltas (held in memory).
pub const DELTA_MAX: u64 = 128 * 1024 * 1024;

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

fn finish_file(prog: &Progress, size: u64) {
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    prog.done_bytes.fetch_add(size, Ordering::Relaxed);
}

#[cfg(test)]
mod tests;
