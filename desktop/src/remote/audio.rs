//! The host's sound, on Linux: what the default output plays, from its
//! monitor (PipeWire or PulseAudio, through GStreamer's `pulsesrc`), as
//! Opus or uncompressed; and the output muted while a session takes it.
//!
//! PipeWire's monitor is taken before the output's volume and mute, so
//! the session still hears what the host's speakers no longer play.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::wire::AudioCodec;

/// The sample rate and channels sent.
pub const RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;

/// The default output's sound, encoded.
pub struct AudioCapture {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
}

/// The codec this host sends for a viewer that plays `wanted` (preferred
/// first): Opus or uncompressed, whatever the route.
pub fn choose(wanted: &[AudioCodec], _relayed: bool) -> Option<AudioCodec> {
    wanted
        .iter()
        .copied()
        .find(|c| matches!(c, AudioCodec::Opus | AudioCodec::Pcm))
}

impl AudioCapture {
    pub fn start(codec: AudioCodec, kbps: u32) -> Result<AudioCapture> {
        gst::init().context("GStreamer")?;
        let src = format!(
            "pulsesrc device=@DEFAULT_MONITOR@ buffer-time=40000 latency-time=10000 \
             ! audioconvert ! audioresample \
             ! audio/x-raw,format=S16LE,layout=interleaved,rate={RATE},channels={CHANNELS}"
        );
        let launch = match codec {
            AudioCodec::Opus => format!(
                "{src} ! opusenc bitrate={} frame-size=20 \
                 ! appsink name=sink sync=false max-buffers=100",
                u64::from(kbps) * 1000
            ),
            AudioCodec::Pcm => format!("{src} ! appsink name=sink sync=false max-buffers=100"),
            AudioCodec::Aac => bail!("this computer sends Opus or uncompressed sound"),
        };
        let pipeline = gst::parse::launch(&launch)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .context("no appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        pipeline.set_state(gst::State::Playing)?;
        let bus = pipeline.bus().context("no bus")?;
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(300),
            &[gst::MessageType::Error],
        ) && let gst::MessageView::Error(err) = msg.view()
        {
            let _ = pipeline.set_state(gst::State::Null);
            bail!("sound capture: {}", err.error());
        }
        Ok(AudioCapture { pipeline, sink })
    }

    /// The codec's configuration: none for Opus and samples.
    pub fn config(&self) -> Vec<u8> {
        Vec::new()
    }

    /// The next packet (its capture time, its bytes), waiting at most
    /// `wait`; an error once capture failed.
    pub fn next(&self, wait: Duration) -> Result<Option<(u64, Vec<u8>)>> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(err) = msg.view()
        {
            bail!("sound capture: {}", err.error());
        }
        let Some(sample) = self
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
        else {
            return Ok(None);
        };
        let buffer = sample.buffer().context("a sample without a buffer")?;
        let map = buffer.map_readable()?;
        Ok(Some((
            buffer.pts().map_or(0, |t| t.useconds()),
            map.as_slice().to_vec(),
        )))
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Sessions taking sound now, and the output this host muted for them.
static MUTED: Mutex<(usize, Option<String>)> = Mutex::new((0, None));

/// The file that records a mute made here: if RemoteSync stops without
/// undoing it, the next start does ([`restore_after_crash`]).
fn marker(home: &Path) -> PathBuf {
    home.join("remote-desktop-muted")
}

/// Mutes the default output for a session; dropping the guard unmutes it
/// once no session takes sound. An output muted already stays as it was.
pub struct MuteGuard {
    home: PathBuf,
}

pub fn mute(home: &Path) -> MuteGuard {
    let mut m = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    m.0 += 1;
    if m.0 == 1 {
        m.1 = mute_default_output()
            .map_err(|e| log::info!("desktop: the speakers stay on: {e:#}"))
            .ok()
            .flatten();
        if let Some(id) = &m.1 {
            let _ = std::fs::write(marker(home), id);
        }
    }
    MuteGuard {
        home: home.to_path_buf(),
    }
}

impl Drop for MuteGuard {
    fn drop(&mut self) {
        let mut m = MUTED.lock().unwrap_or_else(|e| e.into_inner());
        m.0 = m.0.saturating_sub(1);
        if m.0 == 0
            && let Some(id) = m.1.take()
        {
            set_mute(&id, false);
            let _ = std::fs::remove_file(marker(&self.home));
        }
    }
}

/// Unmutes what a RemoteSync that stopped mid-session left muted.
pub fn restore_after_crash(home: &Path) {
    if let Ok(id) = std::fs::read_to_string(marker(home)) {
        let id = id.trim();
        if id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty() {
            log::info!("desktop: unmuting the speakers a session left muted");
            set_mute(id, false);
        }
        let _ = std::fs::remove_file(marker(home));
    }
}

/// As [`mute`], for sessions whose sound is captured by processes of their
/// own: they share `home`'s lock, and the last of them unmutes.
pub struct SharedMute {
    home: PathBuf,
    lock: std::fs::File,
    /// The default output as last seen, and when.
    output: Option<String>,
    looked: Instant,
}

pub fn mute_shared(home: &Path) -> Result<SharedMute> {
    use rustix::fs::{FlockOperation, flock};
    let shared = SharedMute {
        home: home.to_path_buf(),
        lock: std::fs::File::create(home.join("sound.lock"))?,
        output: default_output().ok().map(|(id, _)| id),
        looked: Instant::now(),
    };
    // Another process may be ending just now: its mute goes with it, and
    // this one's is tried again.
    for _ in 0..10 {
        let alone = flock(&shared.lock, FlockOperation::NonBlockingLockExclusive).is_ok();
        if alone {
            restore_after_crash(home);
            if let Some(id) = mute_default_output()?
                && let Err(e) = std::fs::write(marker(home), &id)
            {
                set_mute(&id, false);
                return Err(e.into());
            }
        }
        flock(&shared.lock, FlockOperation::LockShared)?;
        if alone || marker(home).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(shared)
}

impl SharedMute {
    /// How often the default output is looked at.
    const LOOK_EVERY: Duration = Duration::from_secs(1);

    /// Mutes the default output if it is another one by now (a monitor with
    /// sound that woke or was connected), and unmutes the last: to be called
    /// often, it looks once a second.
    pub fn follow(&mut self) {
        if self.looked.elapsed() < Self::LOOK_EVERY {
            return;
        }
        self.looked = Instant::now();
        // (None while outputs change.)
        let Ok((id, _)) = default_output() else {
            return;
        };
        if self.output.as_ref() == Some(&id) {
            return;
        }
        self.output = Some(id.clone());
        let marker = marker(&self.home);
        let last = std::fs::read_to_string(&marker).ok();
        // (Another session's process was first.)
        if last.as_deref().map(str::trim) == Some(id.as_str()) {
            return;
        }
        log::info!("desktop: the sound goes to another output now");
        if let Some(last) = last {
            // (It may be gone.)
            let _ = wpctl(&["set-mute", last.trim(), "0"]);
            let _ = std::fs::remove_file(&marker);
        }
        match mute_default_output() {
            Ok(Some(id)) => {
                if let Err(e) = std::fs::write(&marker, &id) {
                    log::warn!("desktop: the speakers stay on: {e}");
                    set_mute(&id, false);
                }
            }
            Ok(None) => {}
            Err(e) => log::info!("desktop: the speakers stay on: {e:#}"),
        }
    }
}

impl Drop for SharedMute {
    fn drop(&mut self) {
        use rustix::fs::{FlockOperation, flock};
        if flock(&self.lock, FlockOperation::NonBlockingLockExclusive).is_ok()
            && let Ok(id) = std::fs::read_to_string(marker(&self.home))
        {
            set_mute(id.trim(), false);
            let _ = std::fs::remove_file(marker(&self.home));
        }
    }
}

/// Mutes the default output (PipeWire's `wpctl`): its ID if this muted it,
/// None if it was muted already, or stays on because its monitor, which the
/// session hears, would be muted with it.
fn mute_default_output() -> Result<Option<String>> {
    let (id, inspect) = default_output()?;
    if monitor_is_muted_along(&inspect) {
        log::info!("desktop: the output stays on: muting it would mute the session's sound");
        return Ok(None);
    }
    if wpctl(&["get-volume", &id])?.contains("[MUTED]") {
        return Ok(None);
    }
    set_mute(&id, true);
    Ok(Some(id))
}

/// The default output: its ID, and what `wpctl inspect` prints of it.
fn default_output() -> Result<(String, String)> {
    let inspect = wpctl(&["inspect", "@DEFAULT_AUDIO_SINK@"])?;
    // "id 46, type PipeWire:Interface:Node"
    let id = inspect
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("id "))
        .and_then(|l| l.split(',').next())
        .filter(|id| id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty())
        .context("no default output")?
        .to_string();
    Ok((id, inspect))
}

/// Whether an output (as `wpctl inspect` prints it) applies its volume and
/// mute to its monitor too: PipeWire's placeholder for a computer without an
/// output ("Dummy Output") and other virtual outputs, which no speaker plays.
fn monitor_is_muted_along(inspect: &str) -> bool {
    inspect
        .lines()
        .filter_map(|l| l.split_once('='))
        .any(|(k, v)| {
            k.trim().trim_start_matches("* ") == "monitor.channel-volumes"
                && v.trim().trim_matches('"') == "true"
        })
}

fn set_mute(id: &str, mute: bool) {
    if let Err(e) = wpctl(&["set-mute", id, if mute { "1" } else { "0" }]) {
        log::warn!("desktop: muting the speakers: {e:#}");
    }
}

fn wpctl(args: &[&str]) -> Result<String> {
    let out = Command::new("wpctl")
        .args(args)
        .output()
        .context("wpctl (PipeWire)")?;
    if !out.status.success() {
        bail!(
            "wpctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_is_preferred_and_aac_isnt_sent_from_here() {
        let both = [AudioCodec::Opus, AudioCodec::Pcm];
        assert_eq!(choose(&both, false), Some(AudioCodec::Opus));
        assert_eq!(
            choose(&both, true),
            Some(AudioCodec::Opus),
            "the route does not matter"
        );
        let aac_or_pcm = [AudioCodec::Aac, AudioCodec::Pcm];
        assert_eq!(choose(&aac_or_pcm, false), Some(AudioCodec::Pcm));
        assert_eq!(choose(&[AudioCodec::Aac], false), None);
        assert_eq!(choose(&[], false), None);
    }

    #[test]
    fn an_output_whose_monitor_is_muted_along_is_known() {
        let dummy = "id 33, type PipeWire:Interface:Node\n    \
                     factory.name = \"support.null-audio-sink\"\n  \
                     * media.class = \"Audio/Sink\"\n    \
                     monitor.channel-volumes = \"true\"\n  \
                     * node.name = \"auto_null\"\n";
        assert!(monitor_is_muted_along(dummy));
        assert!(!monitor_is_muted_along(&dummy.replace("true", "false")));
        assert!(!monitor_is_muted_along(
            "id 46, type PipeWire:Interface:Node\n  * media.class = \"Audio/Sink\"\n"
        ));
    }

    /// Needs PipeWire with an unmuted output: muted for two sessions at
    /// once, unmuted when both end, and the marker is gone.
    #[test]
    #[ignore]
    fn the_speakers_are_muted_while_sessions_take_sound() {
        let home = tempfile::tempdir().unwrap();
        let muted = || {
            wpctl(&["get-volume", "@DEFAULT_AUDIO_SINK@"])
                .unwrap()
                .contains("[MUTED]")
        };
        assert!(!muted(), "needs an unmuted output");
        let a = mute(home.path());
        let b = mute(home.path());
        assert!(muted());
        assert!(marker(home.path()).exists());
        drop(a);
        assert!(muted(), "still one session");
        drop(b);
        assert!(!muted(), "restored");
        assert!(!marker(home.path()).exists());
    }

    /// Needs PipeWire with an unmuted output: as above, of two processes'
    /// (each opens the lock itself).
    #[test]
    #[ignore]
    fn the_last_process_unmutes_the_speakers() {
        let home = tempfile::tempdir().unwrap();
        let muted = || {
            wpctl(&["get-volume", "@DEFAULT_AUDIO_SINK@"])
                .unwrap()
                .contains("[MUTED]")
        };
        assert!(!muted(), "needs an unmuted output");
        let a = mute_shared(home.path()).unwrap();
        let b = mute_shared(home.path()).unwrap();
        assert!(muted());
        drop(a);
        assert!(muted(), "still one session");
        drop(b);
        assert!(!muted(), "restored");
        assert!(!marker(home.path()).exists());
    }

    /// Needs PipeWire with an output: the session's sound arrives as Opus
    /// packets.
    #[test]
    #[ignore]
    fn the_default_outputs_sound_is_captured_as_opus() {
        let a = AudioCapture::start(AudioCodec::Opus, 128).unwrap();
        let mut packets = 0;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(1) {
            if a.next(Duration::from_millis(50)).unwrap().is_some() {
                packets += 1;
            }
        }
        assert!(packets >= 40, "{packets} packets of 20 ms in a second");
    }
}
