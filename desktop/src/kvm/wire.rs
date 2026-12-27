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
pub(crate) enum ToTarget {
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
pub(crate) enum ToSource {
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

pub(crate) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    v: &T,
) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin, T: for<'a> Deserialize<'a>>(
    r: &mut R,
) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)
        .await
        .map_err(remotesync_core::protocol::closed)?;
    Ok(postcard::from_bytes(&buf)?)
}

/// Pointer motion is combined over this long into one message: a mouse
/// reports up to 1000 times a second, each a packet of its own otherwise.
pub(crate) const MOTION_EVERY: std::time::Duration = std::time::Duration::from_millis(4);

/// Writes a link's messages from `rx` to `w` until either ends. Motion
/// after a pause goes at once and opens a window of [`MOTION_EVERY`];
/// motion within it is added up and goes as one message as it ends (which
/// opens the next, while the pointer moves). Any other message sends the
/// motion pending first, so order holds: a click lands where the pointer
/// was.
pub(crate) async fn write_link<W: AsyncWrite + Unpin>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ToTarget>,
    w: &mut W,
) -> Result<()> {
    use tokio::time::Instant;
    let mut pending: Option<(i32, i32)> = None;
    let mut window: Option<Instant> = None;
    loop {
        let m = tokio::select! {
            m = rx.recv() => m,
            _ = tokio::time::sleep_until(window.unwrap_or_else(Instant::now)), if window.is_some() => {
                match pending.take() {
                    Some((dx, dy)) => {
                        write_frame(w, &ToTarget::Input(Event::Motion { dx, dy })).await?;
                        window = Some(Instant::now() + MOTION_EVERY);
                    }
                    None => window = None,
                }
                continue;
            }
        };
        let Some(m) = m else {
            if let Some((dx, dy)) = pending.take() {
                write_frame(w, &ToTarget::Input(Event::Motion { dx, dy })).await?;
            }
            return Ok(());
        };
        match m {
            ToTarget::Input(Event::Motion { dx, dy }) if window.is_some() => {
                let p = pending.get_or_insert((0, 0));
                p.0 += dx;
                p.1 += dy;
            }
            ToTarget::Input(Event::Motion { .. }) => {
                write_frame(w, &m).await?;
                window = Some(Instant::now() + MOTION_EVERY);
            }
            m => {
                if let Some((dx, dy)) = pending.take() {
                    write_frame(w, &ToTarget::Input(Event::Motion { dx, dy })).await?;
                }
                write_frame(w, &m).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remotesync_input::Button;

    async fn read_all(r: &mut (impl AsyncRead + Unpin)) -> Vec<ToTarget> {
        let mut out = Vec::new();
        while let Ok(m) = read_frame::<_, ToTarget>(r).await {
            out.push(m);
        }
        out
    }

    fn motion(m: &ToTarget) -> Option<(i32, i32)> {
        match m {
            ToTarget::Input(Event::Motion { dx, dy }) => Some((*dx, *dy)),
            _ => None,
        }
    }

    /// A burst of motion goes as its first event, then sums; nothing is
    /// lost, and a click comes after all the motion before it.
    #[tokio::test(start_paused = true)]
    async fn motion_is_combined_in_order() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        let writer = tokio::spawn(async move { write_link(&mut rx, &mut a).await });
        // 20 moves 1 ms apart (a 1000 Hz mouse), then a click at once.
        for _ in 0..20 {
            tx.send(ToTarget::Input(Event::Motion { dx: 1, dy: 2 }))
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        tx.send(ToTarget::Input(Event::Button {
            button: Button::Left,
            down: true,
        }))
        .unwrap();
        drop(tx);
        writer.await.unwrap().unwrap();
        let got = read_all(&mut b).await;
        let moves: Vec<(i32, i32)> = got.iter().filter_map(motion).collect();
        // All of it arrives: 20 by 40.
        let sum = moves.iter().fold((0, 0), |s, m| (s.0 + m.0, s.1 + m.1));
        assert_eq!(sum, (20, 40));
        // The first at once, then about one per 4 ms: far fewer than 20.
        assert_eq!(moves[0], (1, 2));
        assert!(moves.len() <= 7, "{} messages: {moves:?}", moves.len());
        // The click last, after every move.
        assert!(matches!(
            got.last(),
            Some(ToTarget::Input(Event::Button { down: true, .. }))
        ));
    }

    /// Motion after a pause isn't held back.
    #[tokio::test(start_paused = true)]
    async fn motion_after_a_pause_goes_at_once() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move { write_link(&mut rx, &mut a).await });
        tx.send(ToTarget::Input(Event::Motion { dx: 3, dy: 0 }))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx.send(ToTarget::Input(Event::Motion { dx: 5, dy: 0 }))
            .unwrap();
        // Each arrives without waiting for a window.
        let first = read_frame::<_, ToTarget>(&mut b).await.unwrap();
        assert_eq!(motion(&first), Some((3, 0)));
        let second = tokio::time::timeout(
            std::time::Duration::from_micros(10),
            read_frame::<_, ToTarget>(&mut b),
        )
        .await
        .expect("sent at once")
        .unwrap();
        assert_eq!(motion(&second), Some((5, 0)));
    }
}
