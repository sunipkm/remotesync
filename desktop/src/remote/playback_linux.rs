//! The viewer's sound, on Linux: the host's packets decoded and played by
//! GStreamer (PipeWire or PulseAudio).
//!
//! Packets wait in a short queue, and are dropped while it is full, so the
//! sound doesn't drift behind the picture.

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::wire::AudioCodec;

/// Waiting to be decoded, at most, in milliseconds (the output holds
/// another 60).
const QUEUE_MS: u64 = 60;

/// The AAC decoders, the preferred first.
const AAC: [&str; 2] = ["avdec_aac", "faad"];

/// What this computer plays, preferred first.
pub fn codecs() -> Vec<AudioCodec> {
    let has = |name| gst::ElementFactory::find(name).is_some();
    let mut out = Vec::new();
    if gst::init().is_ok() {
        if has("opusdec") {
            out.push(AudioCodec::Opus);
        }
        if AAC.into_iter().any(has) {
            out.push(AudioCodec::Aac);
        }
    }
    out.push(AudioCodec::Pcm);
    out
}

pub struct Player {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    codec: AudioCodec,
    rate: u32,
    channels: u8,
}

impl Player {
    pub fn new(codec: AudioCodec, rate: u32, channels: u8, config: &[u8]) -> Result<Player> {
        Self::with_output(
            codec,
            rate,
            channels,
            config,
            "pulsesink sync=false buffer-time=60000 latency-time=10000",
        )
    }

    fn with_output(
        codec: AudioCodec,
        rate: u32,
        channels: u8,
        config: &[u8],
        output: &str,
    ) -> Result<Player> {
        gst::init().context("GStreamer")?;
        let (rate_i, channels_i) = (i32::try_from(rate)?, i32::from(channels));
        let (caps, decoder) = match codec {
            AudioCodec::Pcm => (
                gst::Caps::builder("audio/x-raw")
                    .field("format", "S16LE")
                    .field("layout", "interleaved")
                    .field("rate", rate_i)
                    .field("channels", channels_i)
                    .build(),
                "",
            ),
            AudioCodec::Opus => (
                gst::Caps::builder("audio/x-opus")
                    .field("rate", rate_i)
                    .field("channels", channels_i)
                    .field("channel-mapping-family", 0)
                    .build(),
                "opusdec !",
            ),
            AudioCodec::Aac => {
                let decoder = AAC
                    .into_iter()
                    .find(|n| gst::ElementFactory::find(n).is_some());
                let config = gst::Buffer::from_mut_slice(config.to_vec());
                (
                    gst::Caps::builder("audio/mpeg")
                        .field("mpegversion", 4)
                        .field("stream-format", "raw")
                        .field("rate", rate_i)
                        .field("channels", channels_i)
                        .field("codec_data", config)
                        .build(),
                    match decoder {
                        Some("faad") => "faad !",
                        Some(_) => "avdec_aac !",
                        None => bail!("no AAC decoder"),
                    },
                )
            }
        };
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src is-live=true format=time do-timestamp=true \
             max-buffers=0 max-bytes=0 max-time={} leaky-type=upstream \
             ! {decoder} audioconvert ! audioresample ! {output}",
            QUEUE_MS * 1_000_000
        ))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .context("no appsrc")?;
        src.set_caps(Some(&caps));
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(e).context("the sound output did not start");
        }
        Ok(Player {
            pipeline,
            src,
            codec,
            rate: rate.max(1),
            channels: channels.max(1),
        })
    }

    /// Queues one packet (dropped if too much waits).
    pub fn play(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(why) = self.failed() {
            log::warn!("viewer: sound: {why}");
        }
        let frames = match self.codec {
            AudioCodec::Pcm => data.len() as u64 / (2 * u64::from(self.channels)),
            AudioCodec::Opus => u64::from(self.rate) / 50,
            AudioCodec::Aac => 1024,
        };
        let mut buffer = gst::Buffer::from_mut_slice(data.to_vec());
        if let Some(b) = buffer.get_mut() {
            b.set_duration(gst::ClockTime::from_nseconds(
                frames * 1_000_000_000 / u64::from(self.rate),
            ));
        }
        let _ = self.src.push_buffer(buffer);
    }

    fn failed(&self) -> Option<String> {
        let msg = self
            .pipeline
            .bus()?
            .pop_filtered(&[gst::MessageType::Error])?;
        match msg.view() {
            gst::MessageView::Error(e) => Some(e.error().to_string()),
            _ => None,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Needs GStreamer: a tone as uncompressed sound and as Opus, decoded
    /// (into memory, not the speakers).
    #[test]
    #[ignore]
    fn each_codec_is_decoded() {
        gst::init().unwrap();
        for (codec, encode) in [
            (AudioCodec::Pcm, "identity"),
            (AudioCodec::Opus, "opusenc frame-size=20"),
        ] {
            let from = gst::parse::launch(&format!(
                "audiotestsrc num-buffers=25 samplesperbuffer=960 \
                 ! audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=2 \
                 ! {encode} ! appsink name=out sync=false"
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
            let out = from.by_name("out").unwrap();
            let out = out.downcast::<gst_app::AppSink>().unwrap();
            from.set_state(gst::State::Playing).unwrap();
            let mut packets = Vec::new();
            while let Some(s) = out.try_pull_sample(gst::ClockTime::from_seconds(2)) {
                packets.push(s.buffer().unwrap().map_readable().unwrap().to_vec());
            }
            from.set_state(gst::State::Null).unwrap();
            assert!(packets.len() >= 25, "{codec:?}: {}", packets.len());

            let mut p = Player::with_output(
                codec,
                48_000,
                2,
                &[],
                "audio/x-raw,format=S16LE ! appsink name=heard sync=false",
            )
            .unwrap();
            for packet in &packets {
                p.play(packet);
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(p.failed(), None, "{codec:?}");
            let heard = p.pipeline.by_name("heard").unwrap();
            let heard = heard.downcast::<gst_app::AppSink>().unwrap();
            let (mut bytes, mut loud) = (0, false);
            while let Some(s) = heard.try_pull_sample(gst::ClockTime::ZERO) {
                let map = s.buffer().unwrap().map_readable().unwrap();
                bytes += map.len();
                loud |= map
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|s| i16::from_le_bytes(*s).unsigned_abs() > 10_000);
            }
            assert!(bytes >= 20 * 960 * 4, "{codec:?}: {bytes} bytes");
            assert!(loud, "{codec:?}: the tone is there");
        }
    }
}
