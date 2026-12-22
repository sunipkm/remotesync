//! A call's sound on macOS and Windows: Opus ([`super::opus`]) in RTP
//! ([`super::rtp`]) as Linux sends it, a jitter buffer
//! ([`super::jitter`]), and each system's microphone and speakers with its
//! echo cancellation (`io`). The speakers pull 20 ms frames from the jitter
//! buffer at their own pace, so the playing follows the device's clock.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use super::jitter::Jitter;
use super::opus::{Decoder, Encoder, FRAME};
use super::rtp::{Packetizer, parse};

#[cfg_attr(target_os = "macos", path = "io_mac.rs")]
#[cfg_attr(windows, path = "io_win.rs")]
mod io;

/// What the microphone gives: 48 kHz mono samples, in any number.
pub type Captured = Box<dyn FnMut(&[i16]) + Send>;
/// What the speakers ask for: as many 48 kHz mono samples as `out` holds.
pub type Pull = Box<dyn FnMut(&mut [i16]) + Send>;

pub struct Audio {
    packets: Mutex<Receiver<Vec<u8>>>,
    jitter: Arc<Mutex<Jitter>>,
    muted: Arc<AtomicBool>,
    io: Mutex<Option<io::Io>>,
}

impl Audio {
    pub fn start() -> Result<Audio> {
        let (tx, packets) = mpsc::sync_channel::<Vec<u8>>(50);
        let muted = Arc::new(AtomicBool::new(false));
        let mut encoder = Encoder::new(32)?;
        let mut packetizer = Packetizer::new();
        let mut pending: Vec<i16> = Vec::with_capacity(FRAME * 2);
        let silent = muted.clone();
        let captured: Captured = Box::new(move |samples| {
            pending.extend_from_slice(samples);
            while pending.len() >= FRAME {
                let mut frame: Vec<i16> = pending.drain(..FRAME).collect();
                if silent.load(Ordering::Relaxed) {
                    frame.fill(0);
                }
                if let Ok(opus) = encoder.encode(&frame) {
                    // Dropped if the connection is behind.
                    let _ = tx.try_send(packetizer.wrap(&opus, FRAME as u32));
                }
            }
        });
        let jitter = Arc::new(Mutex::new(Jitter::new(Decoder::new()?)));
        let playing = jitter.clone();
        let mut ready: VecDeque<i16> = VecDeque::with_capacity(FRAME * 3);
        let pull: Pull = Box::new(move |out| {
            while ready.len() < out.len() {
                let next = playing.lock().unwrap_or_else(|e| e.into_inner()).pop();
                match next {
                    Some(pcm) => ready.extend(pcm),
                    None => break,
                }
            }
            for s in out.iter_mut() {
                *s = ready.pop_front().unwrap_or(0);
            }
        });
        let io = io::Io::open(captured, pull)?;
        Ok(Audio {
            packets: Mutex::new(packets),
            jitter,
            muted,
            io: Mutex::new(Some(io)),
        })
    }

    /// The next packet from the microphone, waiting at most `wait`.
    pub fn capture(&self, wait: Duration) -> Result<Option<Vec<u8>>> {
        let packets = self.packets.lock().unwrap_or_else(|e| e.into_inner());
        match packets.recv_timeout(wait) {
            Ok(p) => Ok(Some(p)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => anyhow::bail!("the microphone stopped"),
        }
    }

    /// A packet from the other side, to play.
    pub fn play(&self, rtp: &[u8]) {
        if let Some(p) = parse(rtp) {
            self.jitter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(p.seq, p.payload);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Stops the microphone and speakers. Again: nothing.
    pub fn stop(&self) {
        self.io.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop();
    }
}
