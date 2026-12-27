//! The screen, on macOS: one display through ScreenCaptureKit, in its full
//! (Retina) resolution, the cursor in it. The pictures stay in the GPU's
//! memory, from the capture to the encoder.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsActive, CGDisplayMode,
    CGMainDisplayID, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::CMTime;
use objc2_core_video::{CVImageBuffer, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_screen_capture_kit::{SCStreamConfiguration, SCStreamOutputType};

use super::stream_mac::{Stream, displays};
use super::wire::Monitor;
use super::{Rect, fit, pick};

/// The largest picture sent: H.264's levels, and the hardware that decodes
/// it, end about here (a 5K or 6K display is scaled down to it).
const LARGEST: (u32, u32) = (4096, 2304);

/// A captured picture, in the GPU's memory.
#[derive(Clone)]
pub struct Picture(pub CFRetained<CVImageBuffer>);

// SAFETY: a pixel buffer's reference count is atomic, and nothing here
// changes its pixels.
unsafe impl Send for Picture {}

/// The newest picture, and a way to wait for the first.
type Newest = Arc<(Mutex<Given>, Condvar)>;

/// What macOS gave.
#[derive(Default)]
struct Given {
    newest: Option<Picture>,
    /// How many since the last look, when the last came, and the longest
    /// time between two.
    count: u32,
    last: Option<Instant>,
    longest: Duration,
}

/// Grabs between two lines about them in the log (30 seconds).
const REPORT_EVERY: u32 = 900;

/// Wakes the display, if it sleeps: macOS captures nothing from it then.
pub fn ensure_display(_size: (u32, u32)) -> Result<Option<Box<dyn std::any::Any + Send>>> {
    remotesync_input::awake::user_active();
    Ok(None)
}

/// One display, captured.
pub struct Capture {
    stream: Stream,
    newest: Newest,
    id: CGDirectDisplayID,
    rect: Rect,
    /// The display's own pixels.
    pixels: (u32, u32),
    index: usize,
    list: Vec<Monitor>,
    grabs: u32,
}

impl Capture {
    /// Display `index` (see [`Capture::monitors`]), or the main one.
    pub fn open(index: Option<usize>, fps: u32) -> Result<Capture> {
        let found = displays()?;
        let mut all = Vec::new();
        for (n, d) in found.iter().enumerate() {
            // SAFETY: a plain property.
            let id = unsafe { d.displayID() };
            let (width, height) = pixels(id);
            all.push((
                Monitor {
                    name: format!("Display {}", n + 1),
                    width,
                    height,
                    primary: id == CGMainDisplayID(),
                },
                id,
            ));
        }
        let index = pick(&all, index)?;
        let display = found.get(index).context("no such display")?;
        let id = all
            .get(index)
            .map(|(_, id)| *id)
            .context("no such display")?;
        let pixels = pixels(id);
        let size = output(pixels);
        // SAFETY: a new configuration, set up before it's used; the matrix
        // is Core Graphics' own constant.
        let configuration = unsafe {
            let c = SCStreamConfiguration::new();
            c.setWidth(size.0 as usize);
            c.setHeight(size.1 as usize);
            c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            c.setMinimumFrameInterval(CMTime::new(1, fps.max(60) as i32));
            // One waits here, one or two are being encoded.
            c.setQueueDepth(6);
            c.setShowsCursor(true);
            c
        };
        let newest = Newest::default();
        let to = newest.clone();
        let stream = Stream::start(
            display,
            &configuration,
            SCStreamOutputType::Screen,
            move |sample| {
                // Samples without a picture say that nothing changed.
                // SAFETY: a valid sample, for the call.
                if let Some(picture) = unsafe { sample.image_buffer() } {
                    let (newest, first) = &*to;
                    let mut given = newest.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    if let Some(last) = given.last.replace(now) {
                        given.longest = given.longest.max(now - last);
                    }
                    given.count += 1;
                    given.newest = Some(Picture(picture));
                    drop(given);
                    first.notify_all();
                }
            },
        )?;
        // The first one comes at once, whether or not anything moves.
        {
            let (newest, first) = &*newest;
            let waiting = newest.lock().unwrap_or_else(|e| e.into_inner());
            let (now, _) = first
                .wait_timeout_while(waiting, Duration::from_secs(5), |g| g.newest.is_none())
                .unwrap_or_else(|e| e.into_inner());
            if now.newest.is_none() {
                bail!("the screen of the remote Mac shows no picture (it may be asleep)");
            }
        }
        Ok(Capture {
            stream,
            newest,
            id,
            rect: bounds(id),
            pixels,
            index,
            list: all.into_iter().map(|(m, _)| m).collect(),
            grabs: 0,
        })
    }

    /// The display's place on the desktop, in points (as the pointer's).
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// The pictures' size, in pixels.
    pub fn size(&self) -> (u32, u32) {
        output(self.pixels)
    }

    /// Which monitor this is, in [`Capture::monitors`].
    pub fn monitor(&self) -> usize {
        self.index
    }

    /// The computer's monitors, as they were when capture opened.
    pub fn monitors(&self) -> Vec<Monitor> {
        self.list.clone()
    }

    /// The newest picture (the last one again while nothing changes).
    pub fn grab(&mut self) -> Result<Picture> {
        if let Some(why) = self.stream.stopped() {
            bail!("macOS stopped the capture: {why}");
        }
        // A new resolution ends capture: the session starts it again.
        self.grabs = self.grabs.wrapping_add(1);
        if self.grabs.is_multiple_of(30) {
            if !CGDisplayIsActive(self.id) {
                bail!("the display is gone");
            }
            if (bounds(self.id), pixels(self.id)) != (self.rect, self.pixels) {
                bail!("the display changed");
            }
        }
        let mut given = self.newest.0.lock().unwrap_or_else(|e| e.into_inner());
        if self.grabs.is_multiple_of(REPORT_EVERY) {
            log::info!(
                "desktop: macOS gave {} new pictures for the last {REPORT_EVERY} frames, \
                 at most {} ms apart",
                given.count,
                given.longest.as_millis()
            );
            (given.count, given.longest) = (0, Duration::ZERO);
        }
        given.newest.clone().context("no picture")
    }
}

fn output(pixels: (u32, u32)) -> (u32, u32) {
    fit(pixels.0, pixels.1, LARGEST.0, LARGEST.1)
}

/// A display's place among the others, in points.
fn bounds(id: CGDirectDisplayID) -> Rect {
    let b = CGDisplayBounds(id);
    Rect {
        x: b.origin.x as i32,
        y: b.origin.y as i32,
        width: b.size.width as u32,
        height: b.size.height as u32,
    }
}

/// A display's pixels (on a Retina display, more than its points).
fn pixels(id: CGDirectDisplayID) -> (u32, u32) {
    let mode = CGDisplayCopyDisplayMode(id);
    let (w, h) = (
        CGDisplayMode::pixel_width(mode.as_deref()),
        CGDisplayMode::pixel_height(mode.as_deref()),
    );
    if w == 0 || h == 0 {
        let b = bounds(id);
        return (b.width, b.height);
    }
    (w as u32, h as u32)
}
