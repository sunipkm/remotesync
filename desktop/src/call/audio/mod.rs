//! A call's sound: the microphone to Opus RTP packets ([`super::opus`],
//! [`super::rtp`]), and the other side's packets through a jitter buffer
//! ([`super::jitter`]) to the speakers. The speakers pull 20 ms frames from
//! the jitter buffer at their own pace, so the playing follows the device's
//! clock.
//!
//! Each system's microphone and speakers, with its echo cancellation, are
//! its [`Sound`]. Either may be missing: a call then only listens, or only
//! speaks. A [`Keeper`] opens them on a thread of its own, and again when
//! the user chooses another device, the system's default changes, or one is
//! unplugged or fails.
//!
//! For tests without people: `REMOTESYNC_CALL_TONE=1` sends a tone instead
//! of the microphone, and `REMOTESYNC_CALL_RECORD=<file.wav>` records what
//! arrives instead of playing it; `REMOTESYNC_CALL_NO_DEVICES=1`: this
//! computer has neither microphone nor speakers.

mod keeper;
mod testing;
#[cfg(test)]
mod tests;

use super::devices::{Devices, Listed, Plan};
use super::jitter::Jitter;
use super::opus::{Decoder, Encoder, FRAME, RATE};
use super::rtp::{Packetizer, parse};
use anyhow::Result;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg_attr(target_os = "linux", path = "../io_linux.rs")]
#[cfg_attr(target_os = "macos", path = "../io_mac.rs")]
#[cfg_attr(windows, path = "../io_win.rs")]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    path = "../io_none.rs"
)]
mod io;

pub use keeper::{Keeper, Sides};

/// What the microphone gives: 48 kHz mono samples, in any number.
pub type Captured = Box<dyn FnMut(&[i16]) + Send>;
/// What the speakers ask for: as many 48 kHz mono samples as `out` holds.
pub type Pull = Box<dyn FnMut(&mut [i16]) + Send>;

/// A system's sound devices.
pub trait Sound: Send + Sync {
    fn list(&self) -> Listed;
    /// Opens what `plan` names, each side on its own: one that does not
    /// open leaves the other working.
    fn open(&self, plan: &Plan, captured: Captured, pull: Pull) -> Box<dyn Open>;
}

/// Open devices, closed when dropped.
pub trait Open {
    /// Whether the microphone works (now: it may have failed since).
    fn microphone(&self) -> bool;
    fn speakers(&self) -> bool;
}

/// This system's sound.
pub fn system() -> Arc<dyn Sound> {
    if testing::wanted() {
        Arc::new(testing::Testing)
    } else {
        Arc::new(io::System)
    }
}

fn locked<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The microphone's samples to packets.
struct Voice {
    encoder: Encoder,
    packetizer: Packetizer,
    pending: Vec<i16>,
    muted: bool,
    /// When samples last came, once some did.
    last: Option<Instant>,
    to: SyncSender<Vec<u8>>,
}

/// A pause in the microphone's samples from which on the packets' numbers
/// jump by its length (another microphone was opened).
const PAUSE: Duration = Duration::from_millis(200);

impl Voice {
    fn captured(&mut self, samples: &[i16], now: Instant) {
        // The numbers follow the time: a receiver that played on in the
        // meantime would take packets numbered as if nothing was missing for
        // late ones, and drop them.
        if let Some(paused) = self.last.map(|l| now.saturating_duration_since(l))
            && paused >= PAUSE
        {
            self.pending.clear();
            let frames = paused.as_millis() / 20;
            self.packetizer
                .skip(u32::try_from(frames).unwrap_or(u32::MAX), FRAME as u32);
        }
        self.last = Some(now);
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME {
            let mut frame: Vec<i16> = self.pending.drain(..FRAME).collect();
            if self.muted {
                frame.fill(0);
            }
            if let Ok(opus) = self.encoder.encode(&frame) {
                // Dropped if the connection is behind.
                let _ = self.to.try_send(self.packetizer.wrap(&opus, FRAME as u32));
            }
        }
    }
}

/// A call's sound.
pub struct Audio {
    packets: Mutex<Receiver<Vec<u8>>>,
    voice: Arc<Mutex<Voice>>,
    jitter: Arc<Mutex<Jitter>>,
    keeper: Keeper,
}

impl Audio {
    /// Opens the devices chosen in `home`'s settings, on a thread of their
    /// own (see [`Audio::devices`]).
    pub fn start(home: &Path) -> Result<Audio> {
        Audio::with(system(), home)
    }

    fn with(sound: Arc<dyn Sound>, home: &Path) -> Result<Audio> {
        let (to, packets) = mpsc::sync_channel(50);
        let voice = Arc::new(Mutex::new(Voice {
            encoder: Encoder::new(32)?,
            packetizer: Packetizer::new(),
            pending: Vec::with_capacity(FRAME * 2),
            muted: false,
            last: None,
            to,
        }));
        let jitter = Arc::new(Mutex::new(Jitter::new(Decoder::new()?)));
        let (speaking, playing) = (voice.clone(), jitter.clone());
        let mut ready: VecDeque<i16> = VecDeque::with_capacity(FRAME * 3);
        let keeper = Keeper::start(
            sound,
            home,
            Sides {
                microphone: true,
                speakers: true,
            },
            true,
            move |samples: &[i16]| locked(&speaking).captured(samples, Instant::now()),
            move |out: &mut [i16]| {
                while ready.len() < out.len() {
                    let next = locked(&playing).pop();
                    match next {
                        Some(pcm) => ready.extend(pcm),
                        None => break,
                    }
                }
                for s in out.iter_mut() {
                    *s = ready.pop_front().unwrap_or(0);
                }
            },
        )?;
        Ok(Audio {
            packets: Mutex::new(packets),
            voice,
            jitter,
            keeper,
        })
    }

    /// The devices, and the ones in use; `None` until they were opened.
    pub fn devices(&self) -> Option<Devices> {
        self.keeper.devices()
    }

    /// The next packet from the microphone, waiting at most `wait` (none
    /// comes without a microphone).
    pub fn capture(&self, wait: Duration) -> Option<Vec<u8>> {
        locked(&self.packets).recv_timeout(wait).ok()
    }

    /// A packet from the other side, to play.
    pub fn play(&self, rtp: &[u8]) {
        if let Some(p) = parse(rtp) {
            locked(&self.jitter).push(p.seq, p.payload);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        locked(&self.voice).muted = muted;
    }

    /// Closes the microphone and speakers. Again: nothing.
    pub fn stop(&self) {
        self.keeper.stop();
    }
}

/// The microphone's level, for its test under Settings → Calls, while it is
/// kept.
pub struct Meter {
    _keeper: Keeper,
}

impl Meter {
    /// Tells `level` the loudest sample of every 50 ms, from 0 to 1.
    pub fn start(home: &Path, mut level: impl FnMut(f32) + Send + 'static) -> Result<Meter> {
        let (mut loudest, mut counted) = (0u16, 0usize);
        let keeper = Keeper::start(
            system(),
            home,
            Sides {
                microphone: true,
                speakers: false,
            },
            false,
            move |samples: &[i16]| {
                for s in samples {
                    loudest = loudest.max(s.unsigned_abs());
                    counted += 1;
                    if counted >= RATE as usize / 20 {
                        level(f32::from(loudest) / 32768.0);
                        (loudest, counted) = (0, 0);
                    }
                }
            },
            |out: &mut [i16]| out.fill(0),
        )?;
        Ok(Meter { _keeper: keeper })
    }
}
