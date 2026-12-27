//! The host's sound, on Linux: what the default output plays, from its
//! monitor (PipeWire or PulseAudio, through GStreamer's `pulsesrc`), as
//! Opus or uncompressed; and muting the output (see `mute`).
//!
//! PipeWire's monitor is taken before the output's volume and mute, so
//! the session still hears what the host's speakers no longer play.

use std::process::Command;
use std::time::Duration;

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

/// Mutes the default output (PipeWire's `wpctl`): its name if this muted
/// it, None if it was muted already, or stays on because its monitor, which
/// the session hears, would be muted with it.
pub fn mute_output() -> Result<Option<String>> {
    let (id, name, inspect) = default_output()?;
    if monitor_is_muted_along(&inspect) {
        log::info!("desktop: the output stays on: muting it would mute the session's sound");
        return Ok(None);
    }
    if wpctl(&["get-volume", &id])?.contains("[MUTED]") {
        return Ok(None);
    }
    wpctl(&["set-mute", &id, "1"])?;
    Ok(Some(name))
}

/// Unmutes the output of this name: an error while it is unplugged (it comes
/// back as it was, muted, with another ID).
pub fn unmute_output(name: &str) -> Result<()> {
    let status = wpctl(&["status", "--name"])?;
    let id = id_named(&status, name).context("the output is not connected")?;
    wpctl(&["set-mute", id, "0"])?;
    Ok(())
}

/// The default output's name.
pub fn current_output() -> Result<String> {
    default_output().map(|(_, name, _)| name)
}

/// The default output: its ID, its name, and what `wpctl inspect` prints of
/// it.
fn default_output() -> Result<(String, String, String)> {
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
    let name = property(&inspect, "node.name")
        .context("an output without a name")?
        .to_string();
    Ok((id, name, inspect))
}

/// The ID of the node named `name` in what `wpctl status --name` prints:
/// ` │  *   46. alsa_output.pci-0000.hdmi-stereo   [vol: 0.40 MUTED]`.
fn id_named<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status.lines().find_map(|l| {
        let (id, rest) = l
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .split_once(". ")?;
        (id.chars().all(|c| c.is_ascii_digit()) && rest.split_whitespace().next() == Some(name))
            .then_some(id)
    })
}

/// A property's value in what `wpctl inspect` prints: `  * node.name = "x"`.
fn property<'a>(inspect: &'a str, key: &str) -> Option<&'a str> {
    inspect
        .lines()
        .filter_map(|l| l.split_once(" = "))
        .find(|(k, _)| k.trim().trim_start_matches("* ") == key)
        .map(|(_, v)| v.trim().trim_matches('"'))
}

/// Whether an output (as `wpctl inspect` prints it) applies its volume and
/// mute to its monitor too: PipeWire's placeholder for a computer without an
/// output ("Dummy Output") and other virtual outputs, which no speaker plays.
fn monitor_is_muted_along(inspect: &str) -> bool {
    property(inspect, "monitor.channel-volumes") == Some("true")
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
    fn an_output_is_found_by_its_name() {
        let status = "PipeWire 'pipewire-0' [1.0.5, u@h, cookie:1]\n \
                      ├─ Sinks:\n \
                      │  *   46. alsa_output.hdmi                    [vol: 0.40 MUTED]\n \
                      │      7. alsa_output.hdmi-2                  [vol: 1.00]\n";
        assert_eq!(id_named(status, "alsa_output.hdmi"), Some("46"));
        assert_eq!(id_named(status, "alsa_output.hdmi-2"), Some("7"));
        assert_eq!(id_named(status, "alsa_output"), None);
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
