use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::super::devices::Device;
use super::keeper::AGAIN;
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
