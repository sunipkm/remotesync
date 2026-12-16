//! The link's frames: length-prefixed (u32 big-endian) postcard.

use anyhow::{Result, bail};
use remotesync_input::Event;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::*;

/// Frames larger than this are refused.
const FRAME_MAX: usize = 2 << 20;

/// From the sharing side to the receiving one.
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum ToTarget {
    /// Input is now on the receiver, entering at (x, y) from its desktop
    /// box's top-left. The sharer's clipboard text comes along.
    Enter {
        x: i32,
        y: i32,
        clipboard: Option<String>,
    },
    Input(Event),
    /// Input left the receiver: release everything.
    Leave,
}

/// From the receiving side to the sharing one.
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum ToSource {
    /// Ready, with the receiver's displays (relative to its desktop box).
    Ready {
        displays: Vec<Rect>,
    },
    Refused(String),
    /// The pointer is pushing out through `edge` of a display with nothing
    /// of the receiver's beyond, at (x, y) from its desktop box's top-left;
    /// the receiver's clipboard text, if it changed since input came. Input
    /// stays until a [`ToTarget::Leave`].
    AtEdge {
        edge: Edge,
        x: i32,
        y: i32,
        clipboard: Option<String>,
    },
    /// The receiver's own mouse was used: it let go of everything, and
    /// input belongs there now. Its clipboard text, if it changed since
    /// input came.
    TakenBack {
        clipboard: Option<String>,
    },
    /// Still here, with input on it: sent every [`ALIVE_EVERY`] while
    /// it is. A sharer that stops hearing from it takes its keyboard and
    /// mouse back (it quit, slept or lost the network).
    Alive,
}

pub(super) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    v: &T,
) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub(super) async fn read_frame<R: AsyncRead + Unpin, T: for<'a> Deserialize<'a>>(
    r: &mut R,
) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}
