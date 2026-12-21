//! H.264 from GStreamer: BGRx pictures in, Annex B access units out (the
//! parameter sets before each keyframe, no B-frames). The first encoder
//! that starts is used: VA-API (the GPU), then x264, then OpenH264.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Frames between keyframes when nothing asks for one sooner.
const KEYFRAME_EVERY_SECONDS: u32 = 4;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// A running encoder.
pub struct Encoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    /// The encoder's element, for the log.
    pub name: &'static str,
}

/// The output size for an input of `width`×`height` within `max`: the
/// input's aspect kept, never enlarged, even dimensions (4:2:0 needs them).
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = f64::min(
        1.0,
        f64::min(
            f64::from(max_width.max(2)) / f64::from(width.max(1)),
            f64::from(max_height.max(2)) / f64::from(height.max(1)),
        ),
    );
    let even = |v: f64| ((v as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

impl Encoder {
    /// Starts an encoder for BGRx pictures of `input` size, scaled to
    /// `output`.
    pub fn start(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        gst::init().context("GStreamer")?;
        let (iw, ih) = input;
        let (ow, oh) = output;
        let fps = fps.clamp(1, 60);
        let gop = fps * KEYFRAME_EVERY_SECONDS;
        let src = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true \
             caps=video/x-raw,format=BGRx,width={iw},height={ih},framerate={fps}/1 \
             ! queue max-size-buffers=2 leaky=downstream"
        );
        let tail = "h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=sink sync=false max-buffers=8";
        // 4:2:0 throughout: what every hardware decoder takes.
        let candidates: [(&'static str, String); 3] = [
            (
                "vah264enc",
                format!(
                    "{src} ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={ow},height={oh} \
                     ! vah264enc rate-control=cbr bitrate={kbps} key-int-max={gop} b-frames=0 ! {tail}"
                ),
            ),
            (
                "x264enc",
                format!(
                    "{src} ! videoconvert ! videoscale ! video/x-raw,format=I420,width={ow},height={oh} \
                     ! x264enc tune=zerolatency speed-preset=veryfast bitrate={kbps} key-int-max={gop} \
                     ! video/x-h264,profile=high ! {tail}"
                ),
            ),
            (
                "openh264enc",
                format!(
                    "{src} ! videoconvert ! videoscale ! video/x-raw,format=I420,width={ow},height={oh} \
                     ! openh264enc bitrate={} gop-size={gop} complexity=low ! {tail}",
                    u64::from(kbps) * 1000
                ),
            ),
        ];
        let mut failures = Vec::new();
        for (name, launch) in candidates {
            if gst::ElementFactory::find(name).is_none() {
                continue;
            }
            match Self::try_start(name, &launch) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    log::info!("desktop: {name} didn't start: {e:#}");
                    failures.push(format!("{name}: {e:#}"));
                }
            }
        }
        if failures.is_empty() {
            bail!(
                "no H.264 encoder: install gstreamer1.0-plugins-bad (VA-API, OpenH264) \
                 or gstreamer1.0-plugins-ugly (x264)"
            );
        }
        bail!("no H.264 encoder started ({})", failures.join("; "))
    }

    fn try_start(name: &'static str, launch: &str) -> Result<Encoder> {
        let pipeline = gst::parse::launch(launch)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .context("no appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow!("not an appsrc"))?;
        let sink = pipeline
            .by_name("sink")
            .context("no appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        pipeline.set_state(gst::State::Playing)?;
        // A live source reaches Playing at once; an encoder that can't run
        // (no device, unsupported size) posts an error just after.
        let bus = pipeline.bus().context("no bus")?;
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(300),
            &[gst::MessageType::Error],
        ) && let gst::MessageView::Error(err) = msg.view()
        {
            let _ = pipeline.set_state(gst::State::Null);
            bail!("{}", err.error());
        }
        Ok(Encoder {
            pipeline,
            src,
            sink,
            name,
        })
    }

    /// Hands over one BGRx picture.
    pub fn push(&self, bgrx: Vec<u8>) -> Result<()> {
        self.src
            .push_buffer(gst::Buffer::from_mut_slice(bgrx))
            .map_err(|e| anyhow!("encoder: {e:?}"))?;
        Ok(())
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        let event = gstreamer_video::DownstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        let _ = self.src.send_event(event);
    }

    /// The next encoded frame, waiting at most `wait`; an error once the
    /// pipeline failed.
    pub fn next(&self, wait: Duration) -> Result<Option<Encoded>> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(err) = msg.view()
        {
            bail!("{}: {}", self.name, err.error());
        }
        let Some(sample) = self
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
        else {
            return Ok(None);
        };
        let buffer = sample.buffer().context("a sample without a buffer")?;
        let map = buffer.map_readable()?;
        Ok(Some(Encoded {
            micros: buffer.pts().map_or(0, |t| t.useconds()),
            keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
            data: map.as_slice().to_vec(),
        }))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_fitted_keeping_their_shape() {
        assert_eq!(fit(3440, 1440, 1920, 1080), (1920, 802));
        assert_eq!(fit(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720), "never enlarged");
        assert_eq!(fit(2560, 1600, 1920, 1080), (1728, 1080));
    }

    /// Needs GStreamer with an H.264 encoder.
    #[test]
    #[ignore]
    fn frames_come_out_as_h264_with_keyframes_on_request() {
        let enc = Encoder::start((640, 360), (640, 360), 30, 2000).unwrap();
        let mut frames = Vec::new();
        for i in 0..60u32 {
            let shade = (i * 4) as u8;
            enc.push(vec![shade; 640 * 360 * 4]).unwrap();
            if i == 30 {
                enc.keyframe();
            }
            std::thread::sleep(Duration::from_millis(33));
            while let Some(f) = enc.next(Duration::ZERO).unwrap() {
                frames.push(f);
            }
        }
        while let Some(f) = enc.next(Duration::from_millis(500)).unwrap() {
            frames.push(f);
        }
        assert!(
            frames.len() >= 50,
            "{} frames from {}",
            frames.len(),
            enc.name
        );
        let first = frames.first().unwrap();
        assert!(first.keyframe);
        assert!(first.data.starts_with(&[0, 0, 0, 1]), "Annex B");
        let keys = frames.iter().filter(|f| f.keyframe).count();
        assert!(keys >= 2, "the requested keyframe came ({keys} keyframes)");
    }
}
