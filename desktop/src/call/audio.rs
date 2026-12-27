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

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use remotesync_core::config::Calls;

use super::devices::{Devices, Listed, Plan};
use super::jitter::Jitter;
use super::opus::{Decoder, Encoder, FRAME, RATE};
use super::rtp::{Packetizer, parse};

#[cfg_attr(target_os = "linux", path = "io_linux.rs")]
#[cfg_attr(target_os = "macos", path = "io_mac.rs")]
#[cfg_attr(windows, path = "io_win.rs")]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    path = "io_none.rs"
)]
mod io;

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

/// How often the devices are looked at, and how often listed anew.
const LOOK: Duration = Duration::from_millis(250);
const LIST: Duration = Duration::from_secs(2);
/// Cameras are listed with every so many lists of sound devices.
const CAMERAS_EVERY: u32 = 3;
/// After a device failed, how long until it is opened again: twice as long
/// each time, up to the most, and as at first once it lasted that long.
const AGAIN: Duration = Duration::from_millis(500);
const AGAIN_MOST: Duration = Duration::from_secs(60);

/// Which sides are wanted.
#[derive(Debug, Clone, Copy)]
pub struct Sides {
    pub microphone: bool,
    pub speakers: bool,
}

/// Keeps the microphone and speakers of the user's choice open, until
/// dropped or stopped.
pub struct Keeper {
    stop: Mutex<Option<Sender<()>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    now: Arc<Mutex<Option<Devices>>>,
}

impl Keeper {
    /// `captured` and `pull` serve every device opened in turn. `cameras`:
    /// lists them as well.
    pub fn start(
        sound: Arc<dyn Sound>,
        home: &Path,
        sides: Sides,
        cameras: bool,
        captured: impl FnMut(&[i16]) + Send + 'static,
        pull: impl FnMut(&mut [i16]) + Send + 'static,
    ) -> Result<Keeper> {
        let (stop, stopped) = mpsc::channel();
        let now = Arc::new(Mutex::new(None));
        let keeping = Keeping {
            sound,
            home: home.to_path_buf(),
            sides,
            cameras,
            captured: Arc::new(Mutex::new(captured)),
            pull: Arc::new(Mutex::new(pull)),
            now: now.clone(),
        };
        let thread = std::thread::Builder::new()
            .name("call-devices".into())
            .spawn(move || keeping.run(&stopped))?;
        Ok(Keeper {
            stop: Mutex::new(Some(stop)),
            thread: Mutex::new(Some(thread)),
            now,
        })
    }

    /// The devices, and the ones in use; `None` until they were opened.
    pub fn devices(&self) -> Option<Devices> {
        locked(&self.now).clone()
    }

    /// Closes the devices, and waits until they are. Again: nothing.
    pub fn stop(&self) {
        locked(&self.stop).take();
        if let Some(t) = locked(&self.thread).take() {
            let _ = t.join();
        }
    }
}

impl Drop for Keeper {
    /// Closed without waiting.
    fn drop(&mut self) {
        locked(&self.stop).take();
    }
}

type ToCaptured = dyn FnMut(&[i16]) + Send;
type ToPull = dyn FnMut(&mut [i16]) + Send;

struct Keeping {
    sound: Arc<dyn Sound>,
    home: PathBuf,
    sides: Sides,
    cameras: bool,
    captured: Arc<Mutex<ToCaptured>>,
    pull: Arc<Mutex<ToPull>>,
    now: Arc<Mutex<Option<Devices>>>,
}

/// What is open: which devices, since when, and which sides worked then.
struct Opened {
    plan: Plan,
    at: Instant,
    worked: (bool, bool),
    open: Box<dyn Open>,
}

impl Keeping {
    fn open(&self, plan: Plan) -> Opened {
        let (captured, pull) = (self.captured.clone(), self.pull.clone());
        let open = self.sound.open(
            &plan,
            Box::new(move |samples| (locked(&captured))(samples)),
            Box::new(move |out| (locked(&pull))(out)),
        );
        let worked = (open.microphone(), open.speakers());
        let say = |c: &Option<super::devices::Chosen>, works: bool| match c {
            None => "none".to_string(),
            Some(c) if works => c.id.clone(),
            Some(c) => format!("{} (did not open)", c.id),
        };
        log::info!(
            "call: microphone: {}, speakers: {}",
            say(&plan.microphone, worked.0),
            say(&plan.speakers, worked.1)
        );
        Opened {
            plan,
            at: Instant::now(),
            worked,
            open,
        }
    }

    fn run(&self, stopped: &Receiver<()>) {
        let mut chosen = Calls::default();
        let mut listed = Listed::default();
        let mut cameras = Vec::new();
        let mut lists = 0u32;
        let mut listed_at: Option<Instant> = None;
        let mut opened: Option<Opened> = None;
        let mut again = AGAIN;
        loop {
            // Unreadable (being written, say): as before.
            if let Some(c) = Calls::read(&self.home) {
                chosen = c;
            }
            let failed = opened.as_ref().is_some_and(|o| {
                (o.worked.0 && !o.open.microphone()) || (o.worked.1 && !o.open.speakers())
            });
            if failed || listed_at.is_none_or(|at| at.elapsed() >= LIST) {
                listed = self.sound.list();
                if self.cameras && lists.is_multiple_of(CAMERAS_EVERY) {
                    cameras = super::camera::list();
                }
                lists = lists.wrapping_add(1);
                listed_at = Some(Instant::now());
            }
            let used = opened.as_ref().map(|o| o.plan.clone()).unwrap_or_default();
            let mut plan = Plan::of(&chosen, &listed, &used);
            if !self.sides.microphone {
                plan.microphone = None;
            }
            if !self.sides.speakers {
                plan.speakers = None;
            }
            let lasted = opened.as_ref().map(|o| o.at.elapsed());
            let retry = failed && lasted.is_some_and(|l| l >= again);
            if retry {
                again = if lasted.is_some_and(|l| l >= AGAIN_MOST) {
                    AGAIN
                } else {
                    (again * 2).min(AGAIN_MOST)
                };
            }
            if retry || opened.as_ref().is_none_or(|o| o.plan != plan) {
                // The old ones first: some devices open once only.
                drop(opened.take());
                opened = Some(self.open(plan));
            }
            if let Some(o) = &opened {
                let used = |c: &Option<super::devices::Chosen>, works: bool| {
                    c.as_ref().filter(|_| works).map(|c| c.id.clone())
                };
                *locked(&self.now) = Some(Devices {
                    microphones: listed.microphones.clone(),
                    speakers: listed.speakers.clone(),
                    cameras: cameras.clone(),
                    microphone: used(&o.plan.microphone, o.open.microphone()),
                    speaker: used(&o.plan.speakers, o.open.speakers()),
                });
            }
            match stopped.recv_timeout(LOOK) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return,
            }
        }
    }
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

/// The devices of tests without people (see the module's notes).
mod testing {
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
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::super::devices::Device;
    use super::*;

    /// Devices of a test: plugged in and out, and failing.
    #[derive(Default)]
    struct Fake {
        listed: Mutex<Listed>,
        fails: Arc<AtomicBool>,
        opened: AtomicUsize,
        /// The last devices' microphone and speakers, to work them.
        ends: Mutex<Option<(Captured, Pull)>>,
    }

    struct FakeOpen(Plan, Arc<AtomicBool>);

    impl Open for FakeOpen {
        fn microphone(&self) -> bool {
            self.0.microphone.is_some() && !self.1.load(Ordering::Relaxed)
        }
        fn speakers(&self) -> bool {
            self.0.speakers.is_some()
        }
    }

    struct Shared(Arc<Fake>);

    impl Sound for Shared {
        fn list(&self) -> Listed {
            locked(&self.0.listed).clone()
        }
        fn open(&self, plan: &Plan, captured: Captured, pull: Pull) -> Box<dyn Open> {
            self.0.fails.store(false, Ordering::Relaxed);
            *locked(&self.0.ends) = Some((captured, pull));
            self.0.opened.fetch_add(1, Ordering::Relaxed);
            Box::new(FakeOpen(plan.clone(), self.0.fails.clone()))
        }
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(8);
        while !f() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn device(id: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
        }
    }

    /// This computer's own devices for `REMOTESYNC_CALL_SECONDS` (10): what
    /// is in use whenever it changes, and each second how loud the
    /// microphone is. A tone of 440 Hz plays.
    #[test]
    #[ignore = "uses this computer's microphone and speakers"]
    fn this_computers_devices_work() {
        let seconds: u64 = std::env::var("REMOTESYNC_CALL_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10);
        let home = std::env::var_os("REMOTESYNC_CALL_HOME").map(PathBuf::from);
        let audio = Audio::start(&home.unwrap_or_default()).unwrap();
        let (mut enc, mut pk) = (Encoder::new(32).unwrap(), Packetizer::new());
        let mut heard = Decoder::new().unwrap();
        let (from, mut shown) = (Instant::now(), None);
        let (mut packets, mut loudest) = (0, 0u16);
        for n in 0..seconds * 50 {
            let pcm: Vec<i16> = (0..FRAME)
                .map(|i| {
                    let t = (n as usize * FRAME + i) as f64 / f64::from(RATE);
                    (8000.0 * (std::f64::consts::TAU * 440.0 * t).sin()) as i16
                })
                .collect();
            audio.play(&pk.wrap(&enc.encode(&pcm).unwrap(), FRAME as u32));
            let next = from + Duration::from_millis(20) * (n as u32 + 1);
            while let Some(p) = audio.capture(next.saturating_duration_since(Instant::now())) {
                packets += 1;
                let pcm = heard.decode(Some(parse(&p).unwrap().payload), false);
                loudest = pcm.iter().map(|s| s.unsigned_abs()).fold(loudest, u16::max);
            }
            let now = audio.devices();
            if now != shown {
                println!("{:.2?} {now:#?}", from.elapsed());
                shown = now;
            }
            if n % 50 == 49 {
                println!(
                    "{:.1?}: {packets} packets, {loudest} loudest",
                    from.elapsed()
                );
                (packets, loudest) = (0, 0);
            }
        }
        let stopping = Instant::now();
        audio.stop();
        println!("stopped in {:.2?}", stopping.elapsed());
    }

    #[test]
    fn a_call_goes_on_as_devices_come_and_go() {
        let home = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        *locked(&fake.listed) = Listed {
            speakers: vec![device("built-in"), device("headset")],
            default_speakers: Some("built-in".into()),
            ..Default::default()
        };
        let audio = Audio::with(Arc::new(Shared(fake.clone())), home.path()).unwrap();
        let used = || {
            audio
                .devices()
                .map(|d| {
                    (
                        d.microphone.unwrap_or_default(),
                        d.speaker.unwrap_or_default(),
                    )
                })
                .unwrap_or_default()
        };
        let is = |m: &str, s: &str| used() == (m.to_string(), s.to_string());
        // No microphone: it listens.
        until("the speakers", || is("", "built-in"));
        assert_eq!(audio.capture(Duration::from_millis(20)), None);

        // A microphone is plugged in, and speaks.
        {
            let mut l = locked(&fake.listed);
            l.microphones = vec![device("usb")];
            l.default_microphone = Some("usb".into());
        }
        until("the microphone", || is("usb", "built-in"));
        let speak = |frames: usize| {
            if let Some((captured, _)) = locked(&fake.ends).as_mut() {
                captured(&vec![1000; FRAME * frames]);
            }
        };
        speak(2);
        let seq = |p: Option<Vec<u8>>| parse(&p.unwrap()).unwrap().seq;
        let first = seq(audio.capture(Duration::ZERO));
        assert_eq!(seq(audio.capture(Duration::ZERO)), first.wrapping_add(1));

        // The user chooses the headset.
        std::fs::write(
            home.path().join("config.toml"),
            "[calls.speakers]\nid = \"headset\"\nname = \"Headset\"\n",
        )
        .unwrap();
        until("the headset", || is("usb", "headset"));
        // The packets' numbers follow the pause.
        std::thread::sleep(PAUSE);
        speak(1);
        assert!(seq(audio.capture(Duration::ZERO)).wrapping_sub(first) >= 11);
        // Unplugged: the default.
        locked(&fake.listed).speakers.pop();
        until("the default", || is("usb", "built-in"));

        // The microphone fails: opened again.
        let before = fake.opened.load(Ordering::Relaxed);
        std::thread::sleep(AGAIN);
        fake.fails.store(true, Ordering::Relaxed);
        until("opened again", || {
            fake.opened.load(Ordering::Relaxed) > before && is("usb", "built-in")
        });
        // Both gone: the call goes on.
        *locked(&fake.listed) = Listed::default();
        until("none", || is("", ""));
        audio.stop();
        audio.stop();
    }
}
