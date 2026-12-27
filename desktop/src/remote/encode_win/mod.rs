//! H.264 from Media Foundation: BGRx pictures in (converted to NV12 here),
//! Annex B access units out, the parameter sets before each keyframe, no
//! B-frames. A hardware encoder is used where there is one (these run
//! asynchronously, driven by their events), else Microsoft's software
//! encoder.
//!
//! Media Foundation's objects stay on one thread: the encoder runs on its
//! own, fed and read through channels.

mod choice;
mod gpu;
mod mft;
mod self_test;

use anyhow::{Context, Result, bail};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mft::Mft;

pub use self_test::self_test;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

enum Cmd {
    Frame(Arc<Vec<u8>>),
    Keyframe,
    /// A new target bitrate, in kbit/s.
    Bitrate(u32),
}

/// A running encoder (its thread).
pub struct Encoder {
    cmds: SyncSender<Cmd>,
    /// The picture handed over last (see [`Encoder::again`]).
    last: Mutex<Option<Arc<Vec<u8>>>>,
    out: Mutex<Receiver<Result<Encoded>>>,
    /// The encoder's kind and name, for the log.
    pub name: String,
}

impl Encoder {
    /// Starts an encoder for BGRx pictures of `input` size, scaled to
    /// `output`.
    pub fn start(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        let fps = fps.clamp(1, super::wire::FPS_MOST);
        let (cmds, from_session) = mpsc::sync_channel(2);
        let (to_session, out) = mpsc::sync_channel(16);
        let (ready, started) = mpsc::channel::<Result<String>>();
        std::thread::Builder::new()
            .name("desktop-encode".into())
            .spawn(move || {
                let mut mft = match Mft::open(input, output, fps, kbps) {
                    Ok(m) => {
                        let _ = ready.send(Ok(m.name.clone()));
                        m
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = mft.run(&from_session, &to_session) {
                    let _ = to_session.send(Err(e));
                }
            })?;
        let name = started.recv().context("the encoder stopped")??;
        Ok(Encoder {
            cmds,
            last: Mutex::new(None),
            out: Mutex::new(out),
            name,
        })
    }

    /// Hands over one BGRx picture (dropped if the encoder is behind).
    pub fn push(&self, bgrx: Vec<u8>) -> Result<()> {
        let picture = Arc::new(bgrx);
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture.clone());
        self.encode(picture)
    }

    /// Hands over the last picture again (nothing changed since, and the
    /// viewer needs a frame).
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    pub fn again(&self) -> Result<()> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
        last.map_or(Ok(()), |p| self.encode(p))
    }

    fn encode(&self, bgrx: Arc<Vec<u8>>) -> Result<()> {
        match self.cmds.try_send(Cmd::Frame(bgrx)) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => bail!("the encoder stopped"),
        }
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        let _ = self.cmds.send(Cmd::Keyframe);
    }

    /// Changes the target bitrate while it runs (kbit/s): a hint, which
    /// most encoders take at once.
    pub fn set_kbps(&self, kbps: u32) -> Result<()> {
        self.cmds
            .send(Cmd::Bitrate(kbps))
            .map_err(|_| anyhow::anyhow!("the encoder stopped"))
    }

    /// The next encoded frame, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Result<Option<Encoded>> {
        let out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        match out.recv_timeout(wait) {
            Ok(r) => r.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("the encoder stopped"),
        }
    }
}

/// The adapter (LUID) whose monitor is captured: its hardware encoders are
/// tried first (set by the capture, which opens before the encoder).
pub static PREFERRED_ADAPTER: AtomicU64 = AtomicU64::new(0);
