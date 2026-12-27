//! The viewer's picture, on macOS: `AVSampleBufferDisplayLayer` decodes the
//! host's H.264 (in hardware) and shows it, scaled to the window.

use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAlert, NSApplication, NSApplicationActivationPolicy, NSView};
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRendering,
    AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer,
};
use objc2_core_foundation::{CFArray, CFMutableDictionary, CFRetained, kCFBooleanTrue};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMSampleAttachmentKey_DisplayImmediately,
};
use objc2_foundation::NSString;
use objc2_quartz_core::CAAutoresizingMask;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::dpi::PhysicalSize;
use winit::window::Window;

use super::viewer::Shown;

/// A window's picture.
pub struct Screen {
    layer: Retained<AVSampleBufferDisplayLayer>,
    format: Option<CFRetained<CMFormatDescription>>,
    /// The sequence and picture parameter sets the format was made from.
    parameter_sets: (Vec<u8>, Vec<u8>),
}

impl Screen {
    /// The layer, over `window`'s content (it scales and draws by itself).
    pub fn new(
        window: &Arc<Window>,
        _size: (u32, u32),
        _decoded: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Screen> {
        let RawWindowHandle::AppKit(handle) = window.window_handle()?.as_raw() else {
            bail!("not an AppKit window");
        };
        let view: NonNull<NSView> = handle.ns_view.cast();
        // SAFETY: winit's content view, alive as long as the window, used
        // on the main thread (this is the event loop's thread).
        let view = unsafe { view.as_ref() };
        view.setWantsLayer(true);
        let root = view.layer().context("the view has no layer")?;
        // SAFETY: a new layer, set up on the main thread before it's shown;
        // the gravity is AVFoundation's own constant.
        let layer = unsafe {
            let layer = AVSampleBufferDisplayLayer::new();
            if let Some(gravity) = AVLayerVideoGravityResizeAspect {
                layer.setVideoGravity(gravity);
            }
            layer
        };
        layer.setFrame(root.bounds());
        layer.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        root.addSublayer(&layer);
        Ok(Screen {
            layer,
            format: None,
            parameter_sets: (Vec::new(), Vec::new()),
        })
    }

    pub fn picture(&mut self, _size: (u32, u32)) {}

    pub fn resized(&mut self, _window: PhysicalSize<u32>) {}

    pub fn draw(&mut self) {}

    /// One frame (Annex B) to the decoder.
    pub fn show(&mut self, keyframe: bool, data: &[u8]) -> Result<Shown> {
        // SAFETY: the layer's renderer, used on the main thread.
        let renderer = unsafe { self.layer.sampleBufferRenderer() };
        // SAFETY: the layer's own renderer, on the main thread.
        let stuck = unsafe {
            renderer.status() == AVQueuedSampleBufferRenderingStatus::Failed
                || renderer.requiresFlushToResumeDecoding()
        };
        if stuck {
            // SAFETY: as above.
            unsafe { renderer.flush() };
            self.format = None;
            if !keyframe {
                return Ok(Shown::NeedsKeyframe);
            }
        }
        let mut sps = None;
        let mut pps = None;
        let mut slices: Vec<&[u8]> = Vec::new();
        for nal in nal_units(data) {
            match nal.first().map(|b| b & 0x1F) {
                Some(7) => sps = Some(nal),
                Some(8) => pps = Some(nal),
                // Access unit delimiters, SEI: not needed to decode.
                Some(9) | Some(6) | None => {}
                Some(_) => slices.push(nal),
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && (self.format.is_none()
                || self.parameter_sets.0 != sps
                || self.parameter_sets.1 != pps)
        {
            self.format = Some(format_description(sps, pps)?);
            self.parameter_sets = (sps.to_vec(), pps.to_vec());
        }
        let Some(format) = &self.format else {
            return Ok(Shown::NeedsKeyframe);
        };
        if !slices.is_empty() {
            let sample = sample(format, &slices)?;
            // SAFETY: a ready sample of the layer's format, on the main
            // thread.
            unsafe { renderer.enqueueSampleBuffer(&sample) };
        }
        Ok(Shown::Yes)
    }
}

/// Has no window of this process free itself as it closes: called before
/// the event loop ends. winit then closes every window there is, AppKit's
/// own among them: the glass behind a menu (macOS 26 and later), still
/// there just after *Disconnect* was chosen in it, frees itself when
/// closed, though its menu's window holds it, and the viewer crashed as
/// that one went. What is left goes with the process.
pub fn keep_closed_windows() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    for window in NSApplication::sharedApplication(mtm).windows() {
        // SAFETY: on the main thread. The window is freed later than it
        // would be, or not at all, never earlier.
        unsafe { window.setReleasedWhenClosed(false) };
    }
}

/// The NAL units of an Annex B access unit, without their start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data.get(i..i + 3) == Some(&[0, 0, 1]) {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // A four-byte start code's leading zero belongs to it.
        while end > start && data.get(end - 1) == Some(&0) && starts.get(n + 1).is_some() {
            end -= 1;
        }
        if let Some(nal) = data.get(start..end)
            && !nal.is_empty()
        {
            out.push(nal);
        }
    }
    out
}

/// A format description for the stream, from its parameter sets.
fn format_description(sps: &[u8], pps: &[u8]) -> Result<CFRetained<CMFormatDescription>> {
    let sets = [
        NonNull::from(sps).cast::<u8>(),
        NonNull::from(pps).cast::<u8>(),
    ];
    let sizes = [sps.len(), pps.len()];
    let mut out: *const CMFormatDescription = std::ptr::null();
    // SAFETY: two parameter sets with their sizes, alive for the call; a
    // 4-byte length before each NAL unit, as `sample` writes them.
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            2,
            NonNull::from(&sets).cast(),
            NonNull::from(&sizes).cast(),
            4,
            NonNull::from(&mut out),
        )
    };
    if status != 0 {
        bail!("the stream's parameter sets weren't taken ({status})");
    }
    let out = NonNull::new(out.cast_mut()).ok_or_else(|| anyhow!("no format description"))?;
    // SAFETY: a created (+1) description, now owned here.
    Ok(unsafe { CFRetained::from_raw(out) })
}

/// A sample of NAL units (each with a 4-byte length), to be shown as soon
/// as it's decoded.
fn sample(format: &CMFormatDescription, nals: &[&[u8]]) -> Result<CFRetained<CMSampleBuffer>> {
    let mut avcc = Vec::new();
    for nal in nals {
        avcc.extend_from_slice(&u32::try_from(nal.len())?.to_be_bytes());
        avcc.extend_from_slice(nal);
    }
    let len = avcc.len();
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: a block of `len` bytes that Core Media allocates and owns.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            std::ptr::null_mut(),
            len,
            None,
            std::ptr::null(),
            0,
            len,
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        )
    };
    let block = NonNull::new(block).filter(|_| status == 0);
    let block = block.ok_or_else(|| anyhow!("no block buffer ({status})"))?;
    // SAFETY: created (+1), now owned here.
    let block = unsafe { CFRetained::from_raw(block) };
    // SAFETY: `avcc` holds `len` bytes, copied into the block's `len`.
    let status = unsafe {
        CMBlockBuffer::replace_data_bytes(NonNull::from(avcc.as_slice()).cast(), &block, 0, len)
    };
    if status != 0 {
        bail!("could not fill the block buffer ({status})");
    }
    let mut sample: *mut CMSampleBuffer = std::ptr::null_mut();
    let sizes = [len];
    // SAFETY: one sample of the whole block, of `format`; no timing (shown
    // at once, see below).
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            std::ptr::null(),
            1,
            sizes.as_ptr(),
            NonNull::from(&mut sample),
        )
    };
    let sample = NonNull::new(sample).filter(|_| status == 0);
    let sample = sample.ok_or_else(|| anyhow!("no sample buffer ({status})"))?;
    // SAFETY: created (+1), now owned here.
    let sample = unsafe { CFRetained::from_raw(sample) };
    // SAFETY: the sample's attachments, made on request: an array of one
    // mutable dictionary for its one sample. The key and the value are
    // Core Foundation constants.
    unsafe {
        if let Some(attachments) = sample.sample_attachments_array(true) {
            let attachments: &CFArray<CFMutableDictionary> = attachments.cast_unchecked();
            if let (Some(first), Some(yes)) = (attachments.get(0), kCFBooleanTrue) {
                let key: *const _ = kCMSampleAttachmentKey_DisplayImmediately;
                let value: *const _ = yes;
                CFMutableDictionary::set_value(Some(&first), key.cast(), value.cast());
            }
        }
    }
    Ok(sample)
}

/// The main screen's size in logical pixels (points), for a host that
/// makes a virtual display; (0, 0) if unknown.
pub fn screen_size() -> (u32, u32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return (0, 0);
    };
    match objc2_app_kit::NSScreen::mainScreen(mtm) {
        Some(screen) => {
            let size = screen.frame().size;
            (size.width.max(0.0) as u32, size.height.max(0.0) as u32)
        }
        None => (0, 0),
    }
}

/// Says `message` in a dialog (the viewer has no terminal when the app
/// starts it). Once the windows' event loop has run, AppKit's dialog would
/// abort the process ([`super::viewer::LOOP_RAN`]): another program shows
/// it then.
pub fn alert(title: &str, message: &str) {
    if super::viewer::LOOP_RAN.load(std::sync::atomic::Ordering::Relaxed) {
        // The texts as arguments: nothing in them is read as AppleScript.
        let shown = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 1 of argv) message (item 2 of argv)",
                "-e",
                "end run",
                title,
                message,
            ])
            .status();
        if let Err(e) = shown {
            log::warn!("viewer: {title}: {message} (not shown: {e})");
        }
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.runModal();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_units_are_split_at_both_start_codes() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 1, 0x68, 3, // PPS
            0, 0, 0, 1, 0x65, 4, 0, 5, // IDR slice (a zero inside)
        ];
        let nals = nal_units(&au);
        assert_eq!(
            nals,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 0, 5][..]]
        );
    }
}
