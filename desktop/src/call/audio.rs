//! A call's sound: the microphone to Opus RTP packets, and the other side's
//! packets through a jitter buffer to the speakers.
//!
//! On Linux, GStreamer, with PipeWire's echo canceller (WebRTC's audio
//! processing, `module-echo-cancel` through PipeWire's PulseAudio server)
//! loaded for the call: without it, each side hears itself back through
//! the other's speakers. macOS and Windows: [`super::native`].
//!
//! For tests without people: `REMOTESYNC_CALL_TONE=1` sends a tone instead
//! of the microphone, and `REMOTESYNC_CALL_RECORD=<file.wav>` records what
//! arrives instead of playing it.

#[cfg(target_os = "linux")]
pub use linux::Audio;

#[cfg(any(target_os = "macos", windows))]
pub use super::native::Audio;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub use other::Audio;

#[cfg(target_os = "linux")]
mod linux {
    use std::process::Command;
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow, bail};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    /// The echo canceller's devices, while a call runs.
    const MIC: &str = "remotesync_call_mic";
    const SPEAKERS: &str = "remotesync_call_speakers";
    const RTP_CAPS: &str =
        "application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96";

    pub struct Audio {
        send: gst::Pipeline,
        receive: gst::Pipeline,
        packets: gst_app::AppSink,
        arrived: gst_app::AppSrc,
        mic: Option<gst::Element>,
        /// The echo canceller's module, unloaded at the end.
        canceller: Option<u32>,
        stopped: std::sync::atomic::AtomicBool,
    }

    // SAFETY: GStreamer's objects are thread-safe (reference counted, with
    // their own locks); the module number is a plain value.
    unsafe impl Sync for Audio {}

    impl Audio {
        pub fn start() -> Result<Audio> {
            gst::init().context("GStreamer")?;
            for e in [
                "opusenc",
                "opusdec",
                "rtpopuspay",
                "rtpopusdepay",
                "rtpjitterbuffer",
            ] {
                if gst::ElementFactory::find(e).is_none() {
                    bail!("GStreamer has no {e} (gstreamer1.0-plugins-base and -good)");
                }
            }
            let tone = std::env::var_os("REMOTESYNC_CALL_TONE").is_some();
            let record = std::env::var("REMOTESYNC_CALL_RECORD").ok();
            let canceller = if tone && record.is_some() {
                None
            } else {
                match echo_canceller() {
                    Ok(m) => Some(m),
                    Err(e) => {
                        log::warn!("call: no echo cancellation ({e:#}): use headphones");
                        eprintln!("No echo cancellation ({e:#}). Headphones are recommended.");
                        None
                    }
                }
            };
            let (from, to) = match canceller {
                Some(_) => (
                    format!("pulsesrc device={MIC}"),
                    format!("pulsesink device={SPEAKERS}"),
                ),
                None => ("pulsesrc".to_string(), "pulsesink".to_string()),
            };
            let from = if tone {
                "audiotestsrc is-live=true freq=440 volume=0.3".to_string()
            } else {
                from
            };
            let to = match &record {
                Some(file) => format!("wavenc ! filesink location=\"{file}\""),
                None => to,
            };
            let send = format!(
                "{from} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=1 \
                 ! volume name=mic ! opusenc bitrate=32000 frame-size=20 audio-type=voice \
                 inband-fec=true packet-loss-percentage=10 ! rtpopuspay pt=96 \
                 ! appsink name=packets sync=false max-buffers=50 drop=true"
            );
            let receive = format!(
                "appsrc name=arrived is-live=true format=time do-timestamp=true caps=\"{RTP_CAPS}\" \
                 ! rtpjitterbuffer latency=80 do-lost=true drop-on-latency=true \
                 ! rtpopusdepay ! opusdec plc=true use-inband-fec=true \
                 ! audioconvert ! audioresample ! {to}"
            );
            let (send, packets) = pipeline(&send, "packets")?;
            let packets = packets
                .downcast::<gst_app::AppSink>()
                .map_err(|_| anyhow!("not an appsink"))?;
            let (receive, arrived) = pipeline(&receive, "arrived")?;
            let arrived = arrived
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow!("not an appsrc"))?;
            let mic = send.by_name("mic");
            for p in [&send, &receive] {
                p.set_state(gst::State::Playing)?;
            }
            for p in [&send, &receive] {
                if let Some(bus) = p.bus()
                    && let Some(msg) = bus.timed_pop_filtered(
                        gst::ClockTime::from_mseconds(300),
                        &[gst::MessageType::Error],
                    )
                    && let gst::MessageView::Error(err) = msg.view()
                {
                    let _ = send.set_state(gst::State::Null);
                    let _ = receive.set_state(gst::State::Null);
                    if let Some(m) = canceller {
                        unload(m);
                    }
                    bail!("the call's sound: {}", err.error());
                }
            }
            Ok(Audio {
                send,
                receive,
                packets,
                arrived,
                mic,
                canceller,
                stopped: std::sync::atomic::AtomicBool::new(false),
            })
        }

        /// Ends the call's sound: a recording finished properly, the
        /// pipelines stopped, the echo canceller unloaded. Again: nothing.
        pub fn stop(&self) {
            if self
                .stopped
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            let _ = self.arrived.end_of_stream();
            if let Some(bus) = self.receive.bus() {
                let _ = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(500),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
            }
            let _ = self.send.set_state(gst::State::Null);
            let _ = self.receive.set_state(gst::State::Null);
            if let Some(m) = self.canceller {
                unload(m);
            }
        }

        /// The next packet from the microphone, waiting at most `wait`.
        pub fn capture(&self, wait: Duration) -> Result<Option<Vec<u8>>> {
            if let Some(bus) = self.send.bus()
                && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
                && let gst::MessageView::Error(err) = msg.view()
            {
                bail!("the microphone: {}", err.error());
            }
            let Some(sample) = self
                .packets
                .try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
            else {
                return Ok(None);
            };
            let buffer = sample.buffer().context("an empty sample")?;
            let map = buffer.map_readable()?;
            Ok(Some(map.as_slice().to_vec()))
        }

        /// A packet from the other side, to play.
        pub fn play(&self, rtp: &[u8]) {
            let _ = self
                .arrived
                .push_buffer(gst::Buffer::from_slice(rtp.to_vec()));
        }

        pub fn set_muted(&self, muted: bool) {
            if let Some(m) = &self.mic {
                m.set_property("mute", muted);
            }
        }
    }

    impl Drop for Audio {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn pipeline(launch: &str, name: &str) -> Result<(gst::Pipeline, gst::Element)> {
        let p = gst::parse::launch(launch)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let e = p.by_name(name).with_context(|| format!("no {name}"))?;
        Ok((p, e))
    }

    /// Loads PipeWire's echo canceller (through its PulseAudio server),
    /// after unloading one a call before left behind: its module number.
    fn echo_canceller() -> Result<u32> {
        let listed = Command::new("pactl")
            .args(["list", "short", "modules"])
            .output()
            .context("pactl (pulseaudio-utils) is not installed")?;
        for line in String::from_utf8_lossy(&listed.stdout).lines() {
            if line.contains(MIC)
                && let Some(n) = line.split_whitespace().next().and_then(|n| n.parse().ok())
            {
                unload(n);
            }
        }
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-echo-cancel",
                "aec_method=webrtc",
                &format!("source_name={MIC}"),
                &format!("sink_name={SPEAKERS}"),
                "source_properties=device.description=RemoteSync\\ call\\ microphone",
                "sink_properties=device.description=RemoteSync\\ call\\ speakers",
            ])
            .output()?;
        if !out.status.success() {
            bail!(
                "PipeWire's echo canceller did not load: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .context("pactl gave no module number")
    }

    fn unload(module: u32) {
        let _ = Command::new("pactl")
            .args(["unload-module", &module.to_string()])
            .output();
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod other {
    use std::time::Duration;

    use anyhow::{Result, bail};

    /// Calls' sound on macOS and Windows comes later.
    pub struct Audio;

    impl Audio {
        pub fn start() -> Result<Audio> {
            bail!("calls are supported only on Linux")
        }
        pub fn capture(&self, _wait: Duration) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        pub fn play(&self, _rtp: &[u8]) {}
        pub fn set_muted(&self, _muted: bool) {}
        pub fn stop(&self) {}
    }
}
