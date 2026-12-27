//! H.264 from GStreamer: BGRx pictures in, Annex B access units out (the
//! parameter sets before each keyframe, no B-frames). The first encoder
//! that starts is used: VA-API (the GPU), then x264, then OpenH264.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Frames between keyframes when nothing asks for one sooner. As far apart
/// as VA-API's encoder allows: the connection is reliable, so the viewer
/// needs one only where frames were dropped (and it's asked for then), and
/// each is a burst.
const KEYFRAME_EVERY: u32 = 1024;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// The DRM layout (modifier) of NV12 DMA-BUFs that `factory`'s element
/// takes, as its sink pad says (none written: linear).
fn nv12_modifier(factory: &gst::ElementFactory) -> Option<u64> {
    let template = factory
        .static_pad_templates()
        .into_iter()
        .find(|t| t.direction() == gst::PadDirection::Sink)?;
    let caps = template.caps();
    for s in caps.iter() {
        let formats: Vec<String> = match s.get::<gst::List>("drm-format") {
            Ok(list) => list.iter().filter_map(|v| v.get::<String>().ok()).collect(),
            Err(_) => s.get::<String>("drm-format").ok().into_iter().collect(),
        };
        for f in formats {
            if let Some(rest) = f.strip_prefix("NV12") {
                return Some(match rest.strip_prefix(":0x") {
                    Some(hex) => u64::from_str_radix(hex, 16).ok()?,
                    None => 0,
                });
            }
        }
    }
    None
}

/// Whether encoder `name` offers constant bitrate (Intel's low-power
/// encoder offers only constant quality without its HuC firmware).
fn holds_bitrate(name: &str) -> bool {
    use gst::glib::prelude::*;
    let Ok(element) = gst::ElementFactory::make(name).build() else {
        return false;
    };
    let Some(spec) = element.find_property("rate-control") else {
        return true;
    };
    gst::glib::EnumClass::with_type(spec.value_type())
        .is_some_and(|c| c.value_by_nick("cbr").is_some())
}

/// A running encoder.
pub struct Encoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    /// The encoder's element, for the log.
    pub name: &'static str,
    /// For pictures drawn on the GPU (KMS capture): the encoder's own NV12
    /// frames, as DMA-BUFs in the layout it takes (see [`Encoder::start_gpu`]).
    pub gpu: Option<GpuFrames>,
    /// The picture handed over last (see [`Encoder::again`]).
    last: std::sync::Mutex<Option<gst::Buffer>>,
}

/// The VA encoder's frames, for the GPU to draw into.
pub struct GpuFrames {
    pub pool: gst::BufferPool,
    /// Their DRM layout (format modifier).
    pub modifier: u64,
}

impl Encoder {
    /// Starts an encoder for BGRx pictures of `input` size, scaled to
    /// `output`.
    pub fn start(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        gst::init().context("GStreamer")?;
        let (iw, ih) = input;
        let (ow, oh) = output;
        let fps = fps.clamp(1, super::wire::FPS_MOST);
        let gop = KEYFRAME_EVERY;
        let src = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true \
             caps=video/x-raw,format=BGRx,width={iw},height={ih},framerate={fps}/1 \
             ! queue max-size-buffers=2 leaky=downstream"
        );
        let tail = "h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=sink sync=false max-buffers=8";
        // 4:2:0 throughout: what every hardware decoder takes.
        let candidates: [(&'static str, String); 6] = [
            (
                "vah264enc",
                format!(
                    "{src} ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={ow},height={oh} \
                     ! vah264enc rate-control=cbr bitrate={kbps} key-int-max={gop} b-frames=0 ! {tail}"
                ),
            ),
            (
                "vah264lpenc",
                format!(
                    "{src} ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={ow},height={oh} \
                     ! vah264lpenc rate-control=cbr bitrate={kbps} key-int-max={gop} ! {tail}"
                ),
            ),
            // NVIDIA's encoder (NVENC), where VA-API isn't (its X driver):
            // GStreamer 1.22's element, with the presets current drivers
            // take (driver 595 refuses the older element's every preset),
            // then the older element, for older drivers and GStreamer 1.20.
            // Where NVENC is present, nothing after it is tried.
            (
                "nvcudah264enc",
                format!(
                    "{src} ! videoconvert ! videoscale ! video/x-raw,format=NV12,width={ow},height={oh} \
                     ! nvcudah264enc preset=p1 tune=ultra-low-latency rate-control=cbr \
                     bitrate={kbps} gop-size={gop} zero-reorder-delay=true b-frames=0 \
                     ! video/x-h264,profile=high ! {tail}"
                ),
            ),
            (
                "nvh264enc",
                format!(
                    "{src} ! videoconvert ! videoscale ! video/x-raw,format=NV12,width={ow},height={oh} \
                     ! nvh264enc preset=low-latency-hq rc-mode=cbr bitrate={kbps} gop-size={gop} \
                     zerolatency=true bframes=0 ! video/x-h264,profile=high ! {tail}"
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
            if gst::ElementFactory::find(name).is_none()
                || (name == "vah264lpenc" && !holds_bitrate(name))
            {
                continue;
            }
            match Self::try_start(name, &launch) {
                Ok(e) => return Ok(e),
                // Not replaced by x264: NVENC's failures are seen.
                Err(e) if name.starts_with("nv") => {
                    log::info!("desktop: {name} did not start: {e:#}");
                    failures.push(format!("{name}: {e:#}"));
                    if name == "nvh264enc" || gst::ElementFactory::find("nvh264enc").is_none() {
                        bail!("NVENC did not start ({})", failures.join("; "));
                    }
                }
                Err(e) => {
                    log::info!("desktop: {name} did not start: {e:#}");
                    failures.push(format!("{name}: {e:#}"));
                }
            }
        }
        if failures.is_empty() {
            bail!(
                "no H.264 encoder: install gstreamer1.0-plugins-bad (VA-API, NVENC, OpenH264) \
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
            gpu: None,
            last: Default::default(),
        })
    }

    /// Starts a VA-API encoder of NV12 pictures of `size` that the GPU
    /// draws into its own frames ([`Encoder::frame`], then
    /// [`Encoder::push_frame`]): nothing goes through the CPU.
    pub fn start_gpu(size: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        gst::init().context("GStreamer")?;
        // The low-power encoder is the only one on some Intel GPUs; either
        // must hold a bitrate (constant bitrate), which the session asks for.
        let (name, factory) = ["vah264enc", "vah264lpenc"]
            .into_iter()
            .filter_map(|n| gst::ElementFactory::find(n).map(|f| (n, f)))
            .find(|(n, _)| holds_bitrate(n))
            .context(
                "no VA-API H.264 encoder that holds a bitrate (on Intel, the low-power \
                 encoder needs the HuC firmware: the kernel option i915.enable_guc=2)",
            )?;
        let modifier = nv12_modifier(&factory).context("the VA encoder takes no NV12 DMA-BUF")?;
        let (w, h) = size;
        let fps = fps.clamp(1, super::wire::FPS_MOST);
        let caps = format!(
            "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12:0x{modifier:016x},\
             width={w},height={h},framerate={fps}/1"
        );
        let launch = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true caps=\"{caps}\" \
             ! {name} rate-control=cbr bitrate={kbps} key-int-max={KEYFRAME_EVERY} b-frames=0 \
             ! h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=sink sync=false max-buffers=8"
        );
        let pipeline = gst::parse::launch(&launch)?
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
        pipeline.set_state(gst::State::Paused)?;
        // The encoder's pool: its frames, which it imports as they are.
        let caps: gst::Caps = caps.parse().map_err(|_| anyhow!("bad caps"))?;
        let mut query = gst::query::Allocation::new(Some(&caps), true);
        let pad = src.static_pad("src").context("no source pad")?;
        if !pad.peer_query(&mut query) {
            let _ = pipeline.set_state(gst::State::Null);
            bail!("the VA encoder offered no frames");
        }
        let pool = query
            .allocation_pools()
            .next()
            .and_then(|(p, _, _, _)| p)
            .context("the VA encoder offered no pool")?;
        let mut config = pool.config();
        config.set_params(Some(&caps), 0, 4, 8);
        let _ = pool.set_config(config);
        pool.set_active(true)?;
        pipeline.set_state(gst::State::Playing)?;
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
            gpu: Some(GpuFrames { pool, modifier }),
            last: Default::default(),
        })
    }

    /// One of the encoder's frames to draw into (see [`Encoder::start_gpu`]).
    pub fn frame(&self) -> Result<gst::Buffer> {
        let gpu = self.gpu.as_ref().context("not a GPU encoder")?;
        Ok(gpu.pool.acquire_buffer(None)?)
    }

    /// A frame drawn into, to encode.
    pub fn push_frame(&self, frame: gst::Buffer) -> Result<()> {
        self.src
            .push_buffer(frame)
            .map_err(|e| anyhow!("encoder: {e:?}"))?;
        Ok(())
    }

    /// Hands over one BGRx picture.
    pub fn push(&self, bgrx: Vec<u8>) -> Result<()> {
        let picture = gst::Buffer::from_slice(bgrx);
        // A copy shares the pixels, and has a time of its own.
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture.copy());
        self.push_frame(picture)
    }

    /// Hands over the last picture again (nothing changed since, and the
    /// viewer needs a frame).
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    pub fn again(&self) -> Result<()> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        match last.as_ref().map(|p| p.copy()) {
            Some(p) => self.push_frame(p),
            None => Ok(()),
        }
    }

    fn element(&self) -> Result<gst::Element> {
        self.pipeline
            .iterate_elements()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == self.name))
            .context("no encoder in the pipeline")
    }

    /// Changes the target bitrate while it runs (kbit/s).
    pub fn set_kbps(&self, kbps: u32) -> Result<()> {
        let element = self.element()?;
        // OpenH264 counts bits; the others kilobits.
        let value = if self.name == "openh264enc" {
            kbps.saturating_mul(1000)
        } else {
            kbps
        };
        // Set as the element declares it (setting another type panics).
        use gst::glib::prelude::*;
        let spec = element
            .find_property("bitrate")
            .with_context(|| format!("{} has no bitrate", self.name))?;
        let value = match spec.value_type() {
            t if t == u32::static_type() => value.to_value(),
            t if t == u64::static_type() => u64::from(value).to_value(),
            t if t == i32::static_type() => i32::try_from(value)?.to_value(),
            t => bail!("{}: its bitrate is a {t}", self.name),
        };
        element.set_property_from_value("bitrate", &value);
        Ok(())
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        let event = gstreamer_video::DownstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        let _ = self.src.send_event(event);
        // VA-API's encoder (GStreamer 1.24) takes only the first request
        // since its settings were set, and starts again with a keyframe
        // when they are, also to what they were.
        if self.name.starts_with("va")
            && let Ok(element) = self.element()
        {
            use gst::glib::prelude::*;
            let bitrate = element.property_value("bitrate");
            element.set_property_from_value("bitrate", &bitrate);
        }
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

    /// A keyframe comes for each request, also after the bitrate changed.
    /// Needs GStreamer with an H.264 encoder.
    #[test]
    #[ignore]
    fn every_request_gives_a_keyframe_at_once() {
        let enc = Encoder::start((640, 360), (640, 360), 30, 1200).unwrap();
        let mut came = Vec::new();
        for i in 0..100usize {
            if i == 40 {
                enc.set_kbps(840).unwrap();
            }
            if [20, 60, 80].contains(&i) {
                enc.keyframe();
            }
            enc.push(vec![i as u8; 640 * 360 * 4]).unwrap();
            std::thread::sleep(Duration::from_millis(33));
            while let Some(f) = enc.next(Duration::ZERO).unwrap() {
                if f.keyframe {
                    came.push(i);
                }
            }
        }
        for asked in [20, 60, 80] {
            assert!(
                came.iter().any(|c| (asked..asked + 8).contains(c)),
                "{}: asked at {asked}, keyframes at {came:?}",
                enc.name
            );
        }
        println!("{}: keyframes at {came:?}", enc.name);
        // A screen that stands still: the last picture, as a keyframe.
        while enc.next(Duration::from_millis(300)).unwrap().is_some() {}
        enc.keyframe();
        enc.again().unwrap();
        let f = enc.next(Duration::from_secs(1)).unwrap();
        assert!(f.is_some_and(|f| f.keyframe), "{}", enc.name);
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
