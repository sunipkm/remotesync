//! The viewer's picture, on Linux: the host's H.264 decoded and scaled to
//! the window by GStreamer (decoded by the GPU where VA-API can, else by
//! FFmpeg or OpenH264), drawn into the window's own memory (X11 and
//! Wayland alike).

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video::{VideoFrameExt, VideoFrameRef, VideoInfo};
use winit::dpi::PhysicalSize;
use winit::window::Window;

use super::viewer::{Shown, picture_rect};

/// The decoders, the preferred first: the element, and its settings.
const DECODERS: [(&str, &str); 3] = [
    // Without B-frames, each picture can be shown at once ("flexible");
    // decoders that follow the standard hold some back.
    ("vah264dec", "compliance=flexible"),
    ("avdec_h264", "output-corrupt=false"),
    ("openh264dec", ""),
];

/// Scaled by the CPU: AMD's GPU scaler (`vapostproc`, Mesa on a Phoenix GPU)
/// gives black pictures at some sizes, and this takes a few milliseconds.
const SCALER: &str = "videoscale n-threads=4 ! videoconvert n-threads=4";

type Decoded = Arc<dyn Fn() + Send + Sync>;
type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// A window's picture.
pub struct Screen {
    surface: Surface,
    decoder: Decoder,
    /// The host's picture, and the window, in pixels.
    size: (u32, u32),
    window: (u32, u32),
    decoded: Decoded,
}

impl Screen {
    pub fn new(window: &Arc<Window>, size: (u32, u32), decoded: Decoded) -> Result<Screen> {
        let context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow!("drawing in the window: {e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|e| anyhow!("drawing in the window: {e}"))?;
        let at = window.inner_size();
        let at = (at.width, at.height);
        let decoder = Decoder::start(0, scaled(size, at), decoded.clone())?;
        Ok(Screen {
            surface,
            decoder,
            size,
            window: at,
            decoded,
        })
    }

    /// The host's picture has a new size.
    pub fn picture(&mut self, size: (u32, u32)) {
        self.size = size;
        self.decoder.scale_to(scaled(self.size, self.window));
    }

    pub fn resized(&mut self, window: PhysicalSize<u32>) {
        self.window = (window.width, window.height);
        self.decoder.scale_to(scaled(self.size, self.window));
    }

    /// One frame (Annex B) to the decoder. A decoder that fails is replaced
    /// by the next one, which starts at a keyframe.
    pub fn show(&mut self, _keyframe: bool, data: &[u8]) -> Result<Shown> {
        if let Some(why) = self.decoder.failed() {
            log::warn!("viewer: {}: {why}", self.decoder.name);
            self.decoder = Decoder::start(
                self.decoder.index + 1,
                scaled(self.size, self.window),
                self.decoded.clone(),
            )?;
            return Ok(Shown::NeedsKeyframe);
        }
        self.decoder.push(data)?;
        Ok(Shown::Yes)
    }

    /// Draws the last decoded picture, in the middle of the window.
    pub fn draw(&mut self) {
        if let Err(e) = self.try_draw() {
            log::warn!("viewer: drawing: {e:#}");
        }
    }

    fn try_draw(&mut self) -> Result<()> {
        let (Some(w), Some(h)) = (
            NonZeroU32::new(self.window.0),
            NonZeroU32::new(self.window.1),
        ) else {
            return Ok(());
        };
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut buffer = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        let picture = self.decoder.last();
        let frame = match &picture {
            Some(sample) => {
                let info = VideoInfo::from_caps(sample.caps().context("no caps")?)?;
                let data = sample.buffer().context("no buffer")?;
                Some(
                    VideoFrameRef::from_buffer_ref_readable(data, &info)
                        .map_err(|_| anyhow!("the picture's memory"))?,
                )
            }
            None => None,
        };
        let picture = match &frame {
            Some(f) => Some(Picture {
                bgrx: f.plane_data(0)?,
                stride: usize::try_from(f.plane_stride().first().copied().unwrap_or(0))?,
                width: f.width() as usize,
                height: f.height() as usize,
            }),
            None => None,
        };
        place(&mut buffer, w.get() as usize, h.get() as usize, picture);
        buffer.present().map_err(|e| anyhow!("{e}"))
    }
}

/// The picture's size in a window (even, never empty).
fn scaled(size: (u32, u32), window: (u32, u32)) -> (u32, u32) {
    let (_, _, w, h) = picture_rect(size, window);
    let even = |v: f64| ((v.round() as u32) & !1).max(16);
    (even(w), even(h))
}

/// A picture in memory: BGRx rows of `stride` bytes.
struct Picture<'a> {
    bgrx: &'a [u8],
    stride: usize,
    width: usize,
    height: usize,
}

/// Puts the picture in the middle of a `width`×`height` window (cut to it
/// while its new size isn't decoded yet), black around it.
fn place(window: &mut [u32], width: usize, height: usize, picture: Option<Picture>) {
    let Some(p) = picture else {
        window.fill(0);
        return;
    };
    let (left, top) = (
        width.saturating_sub(p.width) / 2,
        height.saturating_sub(p.height) / 2,
    );
    for (y, row) in window.chunks_exact_mut(width.max(1)).enumerate() {
        let from = y
            .checked_sub(top)
            .filter(|&y| y < p.height)
            .and_then(|y| p.bgrx.get(y * p.stride..)?.get(..p.width * 4));
        let Some(from) = from else {
            row.fill(0);
            continue;
        };
        let (before, rest) = row.split_at_mut(left.min(width));
        before.fill(0);
        let (pixels, _) = from.as_chunks::<4>();
        let used = pixels.len().min(rest.len());
        for (to, px) in rest.iter_mut().zip(pixels) {
            *to = u32::from_le_bytes(*px) & 0x00FF_FFFF;
        }
        if let Some(after) = rest.get_mut(used..) {
            after.fill(0);
        }
    }
}

/// A running decoder.
struct Decoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    scale: gst::Element,
    size: (u32, u32),
    last: Option<gst::Sample>,
    /// Its place in [`DECODERS`].
    index: usize,
    name: &'static str,
}

impl Decoder {
    /// The first decoder from `from` on that starts, giving pictures of
    /// `size`; `decoded` is called for each.
    fn start(from: usize, size: (u32, u32), decoded: Decoded) -> Result<Decoder> {
        gst::init().context("GStreamer")?;
        for (index, (name, settings)) in DECODERS.iter().enumerate().skip(from) {
            if gst::ElementFactory::find(name).is_none() {
                continue;
            }
            match Self::try_start(index, name, settings, size, decoded.clone()) {
                Ok(d) => {
                    log::info!("viewer: decoding with {name}");
                    return Ok(d);
                }
                Err(e) => log::info!("viewer: {name} did not start: {e:#}"),
            }
        }
        bail!(
            "no H.264 decoder works on this device: install gstreamer1.0-plugins-bad (VA-API, OpenH264) \
             or gstreamer1.0-libav (FFmpeg)"
        )
    }

    fn try_start(
        index: usize,
        name: &'static str,
        settings: &str,
        size: (u32, u32),
        decoded: Decoded,
    ) -> Result<Decoder> {
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src is-live=true format=time do-timestamp=true \
             caps=video/x-h264,stream-format=byte-stream,alignment=au \
             ! h264parse ! {name} {settings} ! {SCALER} ! capsfilter name=scale \
             ! appsink name=sink sync=false max-buffers=1 drop=true"
        ))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .context("no appsrc")?;
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .context("no appsink")?;
        let scale = pipeline.by_name("scale").context("no scaler")?;
        scale.set_property("caps", caps(size));
        // The picture stays in the sink until it's drawn, or a newer one
        // takes its place.
        sink.connect_new_sample_notify(decoded);
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(e.into());
        }
        Ok(Decoder {
            pipeline,
            src,
            sink,
            scale,
            size,
            last: None,
            index,
            name,
        })
    }

    fn scale_to(&mut self, size: (u32, u32)) {
        if self.size != size {
            self.size = size;
            self.scale.set_property("caps", caps(size));
        }
    }

    fn push(&self, data: &[u8]) -> Result<()> {
        self.src
            .push_buffer(gst::Buffer::from_mut_slice(data.to_vec()))
            .map_err(|e| anyhow!("decoder: {e:?}"))?;
        Ok(())
    }

    /// Why the pipeline stopped, once it has.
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

    /// The last picture decoded.
    fn last(&mut self) -> Option<gst::Sample> {
        if let Some(new) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            self.last = Some(new);
        }
        self.last.clone()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Tells of new pictures, leaving them in the sink.
trait NotifyOnly {
    fn connect_new_sample_notify(&self, decoded: Decoded);
}

impl NotifyOnly for gst_app::AppSink {
    fn connect_new_sample_notify(&self, decoded: Decoded) {
        self.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |_| {
                    decoded();
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
}

fn caps(size: (u32, u32)) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", "BGRx")
        .field("width", size.0 as i32)
        .field("height", size.1 as i32)
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build()
}

/// The screen's size, for a host that makes a virtual display; (0, 0) if
/// unknown.
pub fn screen_size() -> (u32, u32) {
    super::capture::primary_size().unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[test]
    fn pictures_are_centred_and_cut_to_the_window() {
        // 2×1 pixels with 4 bytes of padding: red, blue.
        let bgrx = [0, 0, 255, 9, 255, 0, 0, 9, 7, 7, 7, 7];
        let picture = |width| Picture {
            bgrx: &bgrx,
            stride: 12,
            width,
            height: 1,
        };
        let mut window = [1u32; 4 * 3];
        place(&mut window, 4, 3, Some(picture(2)));
        let row = [0, 0x00FF_0000, 0x0000_00FF, 0];
        assert_eq!(window.get(..4), Some(&[0; 4][..]));
        assert_eq!(window.get(4..8), Some(&row[..]));
        assert_eq!(window.get(8..), Some(&[0; 4][..]));
        // A window smaller than the picture.
        let mut window = [1u32; 1];
        place(&mut window, 1, 1, Some(picture(2)));
        assert_eq!(window, [0x00FF_0000]);
        let mut window = [1u32; 2];
        place(&mut window, 2, 1, None);
        assert_eq!(window, [0, 0], "nothing decoded yet");
    }

    /// Needs GStreamer with an H.264 encoder and decoder: each decoder
    /// gives each picture before the next is sent, in its colour, at the
    /// window's size.
    #[test]
    #[ignore]
    fn pictures_come_out_at_once_in_the_windows_size() {
        gst::init().unwrap();
        let enc = super::super::encode::Encoder::start((1280, 720), (1280, 720), 30, 4000).unwrap();
        let mut frames = Vec::new();
        for i in 0..30u8 {
            // Orange, a little brighter each time.
            enc.push([20, 100, 180 + i, 0].repeat(1280 * 720)).unwrap();
            std::thread::sleep(Duration::from_millis(33));
            while let Some(f) = enc.next(Duration::ZERO).unwrap() {
                frames.push(f);
            }
        }
        assert!(frames.len() > 20);
        let mut tested = 0;
        for (index, (name, settings)) in DECODERS.iter().enumerate() {
            if gst::ElementFactory::find(name).is_none() {
                continue;
            }
            let count = Arc::new(AtomicU32::new(0));
            let c = count.clone();
            let notify: Decoded = Arc::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            });
            let mut d = Decoder::try_start(index, name, settings, (320, 180), notify).unwrap();
            let mut worst = 0;
            for (n, f) in frames.iter().enumerate() {
                d.push(&f.data).unwrap();
                std::thread::sleep(Duration::from_millis(33));
                let out = count.load(Ordering::Relaxed);
                // The first takes as long as the decoder needs to start.
                if n > 10 {
                    worst = worst.max(n as u32 + 1 - out);
                }
            }
            assert_eq!(d.failed(), None, "{name}");
            let sample = d.last().unwrap();
            let info = VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
            assert_eq!((info.width(), info.height()), (320, 180), "{name}");
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let px = map.get(..3).unwrap();
            println!("{name}: {worst} behind, pixel {px:?}");
            assert!(worst <= 1, "{name} held {worst} pictures back");
            for (got, want) in px.iter().zip([20i32, 100, 209]) {
                assert!((i32::from(*got) - want).abs() <= 12, "{name}: {px:?}");
            }
            tested += 1;
        }
        assert!(tested > 0, "no decoder");
    }
}
