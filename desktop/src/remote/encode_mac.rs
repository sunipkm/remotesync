//! H.264 from VideoToolbox (the Mac's own encoder): captured pictures in,
//! Annex B access units out, the parameter sets before each keyframe, no
//! B-frames.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanFalse,
    kCFBooleanTrue,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_DataRateLimits,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_High_AutoLevel,
};

use super::capture::Picture;

/// Frames between keyframes when nothing asks for one sooner: none in
/// practice. The connection is reliable, so the viewer needs one only where
/// frames were dropped (and it's asked for then), and each is a burst.
const KEYFRAME_EVERY: u32 = 1_000_000;

/// The most sent in [`LIMIT_SECONDS`], against the target bitrate. Without
/// a limit, VideoToolbox makes keyframes of a Retina screen that take the
/// network longer than several frames' time (865 KB at 20 Mbit/s on an M6;
/// 331 KB with this one, the other frames hardly smaller).
const LIMIT: f64 = 1.5;
const LIMIT_SECONDS: f64 = 0.1;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Where the encoder's threads put what comes out.
struct Out(SyncSender<Result<Encoded>>);

/// A running encoder.
pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    /// The session's, by pointer: freed after it ends.
    out: *mut Out,
    encoded: Mutex<Receiver<Result<Encoded>>>,
    want_keyframe: AtomicBool,
    /// The picture handed over last (see [`Encoder::again`]).
    last: Mutex<Option<Picture>>,
    started: Instant,
    /// The encoder, for the log.
    pub name: &'static str,
}

// SAFETY: a compression session may be used from any thread; `out` is only
// shared with it, and `Out` (a sender) is Sync.
unsafe impl Send for Encoder {}
// SAFETY: as above.
unsafe impl Sync for Encoder {}

impl Encoder {
    /// Starts an encoder for pictures of `_input` size, scaled to `output`
    /// (VideoToolbox scales what differs).
    pub fn start(_input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        let fps = fps.clamp(1, super::wire::FPS_MOST);
        let (tx, encoded) = mpsc::sync_channel(16);
        let out = Box::into_raw(Box::new(Out(tx)));
        let mut session: *mut VTCompressionSession = std::ptr::null_mut();
        // SAFETY: `out` lives until the session is invalidated (`drop`, or
        // below when there's none); the out-pointer is to a local.
        let status = unsafe {
            VTCompressionSession::create(
                None,
                i32::try_from(output.0)?,
                i32::try_from(output.1)?,
                kCMVideoCodecType_H264,
                None,
                None,
                None,
                Some(encoded_one),
                out.cast(),
                NonNull::from(&mut session),
            )
        };
        let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
            // SAFETY: made above, given to no session.
            drop(unsafe { Box::from_raw(out) });
            bail!("the H.264 encoder of the Mac did not start ({status})");
        };
        let encoder = Encoder {
            // SAFETY: created (+1), now owned here.
            session: unsafe { CFRetained::from_raw(session) },
            out,
            encoded: Mutex::new(encoded),
            want_keyframe: AtomicBool::new(true),
            last: Mutex::new(None),
            started: Instant::now(),
            name: "VideoToolbox",
        };
        let number = |v: u32| CFNumber::new_i64(i64::from(v));
        let most = f64::from(kbps) * 1000.0 / 8.0 * LIMIT * LIMIT_SECONDS;
        let limit = CFArray::from_retained_objects(&[
            CFNumber::new_i64(most as i64),
            CFNumber::new_f64(LIMIT_SECONDS),
        ]);
        // SAFETY: the keys and values are the frameworks' own constants, or
        // numbers where numbers are asked for (bytes and seconds, for the
        // limit).
        unsafe {
            let yes = kCFBooleanTrue.context("no true")?;
            let no = kCFBooleanFalse.context("no false")?;
            let settings: [(&CFString, &CFType); 10] = [
                (kVTCompressionPropertyKey_RealTime, yes),
                (kVTCompressionPropertyKey_AllowFrameReordering, no),
                (
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_High_AutoLevel,
                ),
                (
                    kVTCompressionPropertyKey_AverageBitRate,
                    &number(kbps.saturating_mul(1000)),
                ),
                (kVTCompressionPropertyKey_DataRateLimits, limit.as_opaque()),
                (kVTCompressionPropertyKey_ExpectedFrameRate, &number(fps)),
                (
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    &number(KEYFRAME_EVERY),
                ),
                (
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
                (
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ];
            for (key, value) in settings {
                let status = VTSessionSetProperty(&encoder.session, key, Some(value));
                if status != 0 {
                    log::info!("desktop: VideoToolbox: {key} was not taken ({status})");
                }
            }
        }
        Ok(encoder)
    }

    /// Hands over one picture.
    pub fn push(&self, picture: Picture) -> Result<()> {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture.clone());
        self.encode(&picture)
    }

    /// Hands over the last picture again (nothing changed since, and the
    /// viewer needs a frame).
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    pub fn again(&self) -> Result<()> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
        last.map_or(Ok(()), |p| self.encode(&p))
    }

    fn encode(&self, picture: &Picture) -> Result<()> {
        let key = self.want_keyframe.swap(false, Ordering::Relaxed);
        let micros = i64::try_from(self.started.elapsed().as_micros())?;
        // SAFETY: a captured picture, which the session keeps as long as it
        // needs; the options are one of VideoToolbox's keys with a boolean.
        let status = unsafe {
            let options = match (key, kCFBooleanTrue) {
                (true, Some(yes)) => Some(CFDictionary::<CFString, CFBoolean>::from_slices(
                    &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                    &[yes],
                )),
                _ => None,
            };
            self.session.encode_frame(
                &picture.0,
                CMTime::new(micros, 1_000_000),
                kCMTimeInvalid,
                options.as_deref().map(|o| o.as_opaque()),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            bail!("VideoToolbox took no picture ({status})");
        }
        Ok(())
    }

    /// Changes the target bitrate while it runs (kbit/s).
    pub fn set_kbps(&self, kbps: u32) -> Result<()> {
        let most = f64::from(kbps) * 1000.0 / 8.0 * LIMIT * LIMIT_SECONDS;
        let limit = CFArray::from_retained_objects(&[
            CFNumber::new_i64(most as i64),
            CFNumber::new_f64(LIMIT_SECONDS),
        ]);
        let rate = CFNumber::new_i64(i64::from(kbps.saturating_mul(1000)));
        // SAFETY: VideoToolbox's own keys, with a number and an array of
        // numbers (bytes and seconds) as they ask; a session may be changed
        // while it encodes.
        unsafe {
            let status = VTSessionSetProperty(
                &self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                Some(&rate),
            );
            if status != 0 {
                bail!("VideoToolbox did not take the bitrate ({status})");
            }
            let _ = VTSessionSetProperty(
                &self.session,
                kVTCompressionPropertyKey_DataRateLimits,
                Some(limit.as_opaque()),
            );
        }
        Ok(())
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        self.want_keyframe.store(true, Ordering::Relaxed);
    }

    /// The next encoded frame, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Result<Option<Encoded>> {
        let encoded = self.encoded.lock().unwrap_or_else(|e| e.into_inner());
        match encoded.recv_timeout(wait) {
            Ok(f) => f.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("the encoder stopped"),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: frames still in the encoder come out first; once it is
        // invalidated, it calls back no more, and `out` is freed, once.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.out));
        }
    }
}

/// VideoToolbox's callback for each frame.
///
/// # Safety
///
/// `out` is the [`Out`] given with the session; `sample` is valid or null.
unsafe extern "C-unwind" fn encoded_one(
    out: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: as this function asks.
    let (Some(out), sample) = (unsafe { (out.cast::<Out>().as_ref(), sample.as_ref()) }) else {
        return;
    };
    let frame = match (status, sample) {
        (0, Some(s)) => access_unit(s),
        // Dropped by the encoder.
        (0, None) => return,
        (e, _) => Err(anyhow::anyhow!("VideoToolbox: error {e}")),
    };
    // Never waited for (a frame lost here is seen as a gap: a full queue
    // means that the session has stopped reading).
    if let Err(TrySendError::Full(_)) = out.0.try_send(frame) {
        log::debug!("desktop: an encoded frame was dropped");
    }
}

/// An encoded sample as an Annex B access unit.
fn access_unit(sample: &CMSampleBuffer) -> Result<Encoded> {
    // SAFETY: the sample's own data, copied into a buffer of its length.
    let (bytes, micros) = unsafe {
        let block = sample.data_buffer().context("a frame without data")?;
        let len = block.data_length();
        let mut bytes = vec![0u8; len];
        let to = NonNull::from(bytes.as_mut_slice()).cast();
        let status = block.copy_data_bytes(0, len, to);
        if status != 0 {
            bail!("an encoded frame could not be read ({status})");
        }
        let time = sample.presentation_time_stamp();
        (bytes, u64::try_from(time.value).unwrap_or(0))
    };
    let data = super::annex_b(&bytes);
    let keyframe = super::nal_types(&data).any(|t| t == 5);
    if !keyframe {
        return Ok(Encoded {
            micros,
            keyframe,
            data,
        });
    }
    // SAFETY: a plain property.
    let format = unsafe { sample.format_description() }.context("a frame without its format")?;
    let mut with_sets = Vec::with_capacity(data.len() + 64);
    for set in [0, 1] {
        with_sets.extend_from_slice(&[0, 0, 0, 1]);
        with_sets.extend_from_slice(parameter_set(&format, set)?);
    }
    with_sets.extend_from_slice(&data);
    Ok(Encoded {
        micros,
        keyframe,
        data: with_sets,
    })
}

/// The format's sequence (0) or picture (1) parameter set.
fn parameter_set(format: &CMFormatDescription, index: usize) -> Result<&[u8]> {
    let (mut set, mut len) = (std::ptr::null(), 0usize);
    // SAFETY: out-pointers to locals; the set belongs to the format, which
    // the result borrows.
    unsafe {
        let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            index,
            &mut set,
            &mut len,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if status != 0 || set.is_null() {
            bail!("the stream has no parameter set {index} ({status})");
        }
        Ok(std::slice::from_raw_parts(set, len))
    }
}
