//! The devices of tests without people (see the module's notes).
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::super::devices::{Chosen, Device, Listed, Plan};
use super::super::opus::{FRAME, RATE};
use super::{Captured, Open, Pull, Sound, io};

const TONE: &str = "REMOTESYNC_CALL_TONE";
const RECORD: &str = "REMOTESYNC_CALL_RECORD";
const NO_DEVICES: &str = "REMOTESYNC_CALL_NO_DEVICES";

fn set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

pub fn wanted() -> bool {
    set(TONE) || set(RECORD) || set(NO_DEVICES)
}

/// The system's sound, but for the side replaced.
pub struct Testing;

/// Every 20 ms, until dropped.
struct Every(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Every {
    fn frame(
        mut f: impl FnMut(usize) + Send + 'static,
        then: impl FnOnce() + Send + 'static,
    ) -> Every {
        let stop = Arc::new(AtomicBool::new(false));
        let halt = stop.clone();
        let thread = std::thread::Builder::new()
            .name("call-test".into())
            .spawn(move || {
                let from = Instant::now();
                for n in 0u32.. {
                    if halt.load(Ordering::Relaxed) {
                        break;
                    }
                    f(n as usize);
                    let next = from + Duration::from_millis(20) * (n + 1);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
                then();
            })
            .ok();
        Every(stop, thread)
    }
}

impl Drop for Every {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

struct Both {
    rest: Option<Box<dyn Open>>,
    tone: Option<Every>,
    record: Option<Every>,
}

impl Open for Both {
    fn microphone(&self) -> bool {
        self.tone.is_some() || self.rest.as_ref().is_some_and(|r| r.microphone())
    }
    fn speakers(&self) -> bool {
        self.record.is_some() || self.rest.as_ref().is_some_and(|r| r.speakers())
    }
}

impl Sound for Testing {
    fn list(&self) -> Listed {
        let mut listed = if set(NO_DEVICES) || (set(TONE) && set(RECORD)) {
            Listed::default()
        } else {
            io::System.list()
        };
        let one = |id: &str, name: &str| {
            let d = Device {
                id: id.into(),
                name: name.into(),
            };
            (vec![d], Some(id.to_string()))
        };
        if set(TONE) {
            (listed.microphones, listed.default_microphone) = one("tone", "Test Tone");
        }
        if set(RECORD) {
            (listed.speakers, listed.default_speakers) = one("record", "Recording");
        }
        listed
    }

    fn open(&self, plan: &Plan, mut captured: Captured, mut pull: Pull) -> Box<dyn Open> {
        let is = |c: &Option<Chosen>, id: &str| c.as_ref().is_some_and(|c| c.id == id);
        let (tone, record) = (is(&plan.microphone, "tone"), is(&plan.speakers, "record"));
        let mut rest = plan.clone();
        let mut every = Both {
            rest: None,
            tone: None,
            record: None,
        };
        let (mut to, mut from): (Captured, Pull) =
            (Box::new(|_: &[i16]| {}), Box::new(|_: &mut [i16]| {}));
        if tone {
            rest.microphone = None;
            every.tone = Some(Every::frame(
                move |n| {
                    let pcm: Vec<i16> = (0..FRAME)
                        .map(|i| {
                            let t = (n * FRAME + i) as f64 / f64::from(RATE);
                            (9800.0 * (std::f64::consts::TAU * 440.0 * t).sin()) as i16
                        })
                        .collect();
                    captured(&pcm);
                },
                || {},
            ));
        } else {
            to = captured;
        }
        if record {
            rest.speakers = None;
            let all = Arc::new(std::sync::Mutex::new(Vec::<i16>::new()));
            let kept = all.clone();
            every.record = Some(Every::frame(
                move |_| {
                    let mut out = vec![0i16; FRAME];
                    pull(&mut out);
                    super::locked(&all).extend(out);
                },
                move || {
                    if let Some(file) = std::env::var_os(RECORD)
                        && let Err(e) = std::fs::write(&file, wav(&super::locked(&kept)))
                    {
                        log::warn!("call: the recording: {e}");
                    }
                },
            ));
        } else {
            from = pull;
        }
        if rest != Plan::default() {
            every.rest = Some(io::System.open(&rest, to, from));
        }
        Box::new(every)
    }
}

/// 48 kHz mono 16-bit samples as a WAV file.
fn wav(pcm: &[i16]) -> Vec<u8> {
    let bytes = (pcm.len() * 2) as u32;
    let rate = RATE as u32;
    let mut w = Vec::with_capacity(44 + pcm.len() * 2);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + bytes).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&bytes.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}
