//! One encoder of Media Foundation, on its thread.

use crate::remote::bgrx_to_nv12;
use anyhow::{Result, bail};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;
use windows::Win32::Media::MediaFoundation::MFT_MESSAGE_SET_D3D_MANAGER;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSampleExtension_CleanPoint, MFShutdown, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_High,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::choice::{forget_good, record_dud};
use super::gpu::Gpu;
use super::{Cmd, Encoded};

/// Two 32-bit values in one Media Foundation attribute (sizes, rates).
fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// What an encoder is set up for.
#[derive(Clone, Copy)]
pub(super) struct Params {
    pub(super) input: (u32, u32),
    pub(super) output: (u32, u32),
    pub(super) fps: u32,
    pub(super) kbps: u32,
}

/// The encoder itself, on its thread.
pub(super) struct Mft {
    transform: IMFTransform,
    /// A hardware encoder's events (it says when it wants input and has
    /// output); None for a synchronous one.
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    pub(super) name: String,
    input: (u32, u32),
    output: (u32, u32),
    /// The sequence and picture parameter sets, for keyframes without them.
    header: Vec<u8>,
    /// Output samples come from the encoder (else this allocates them).
    provides: bool,
    out_size: u32,
    /// The next sample's time and each one's duration, in 100 ns.
    time: i64,
    duration: i64,
    /// Frames out so far.
    produced: u64,
    /// A hardware encoder's Direct3D device: pictures go to it as textures.
    gpu: Option<Gpu>,
    /// A hardware encoder's key, to record it if it gives nothing.
    pub(super) key: Option<String>,
    /// Kept by the encoder chosen (dropped after the fields above).
    pub(super) started: Option<Started>,
}

impl Mft {
    pub(super) fn configure(
        activate: &IMFActivate,
        flags: MFT_ENUM_FLAG,
        name: String,
        params: Params,
        adapter: Option<u32>,
    ) -> Result<Mft> {
        let Params {
            input,
            output,
            fps,
            kbps,
        } = params;
        let (w, h) = output;
        // SAFETY: Media Foundation calls on this thread; every pointer is
        // to a local.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let hardware = flags.0 & MFT_ENUM_FLAG_HARDWARE.0 != 0;
            let events = if hardware {
                transform
                    .GetAttributes()?
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };
            // Before the media types: pictures as textures of its device.
            let gpu = if hardware {
                let g = Gpu::for_encoder(activate, adapter)?;
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.manager.as_raw() as usize)?;
                Some(g)
            } else {
                None
            };
            // Before the media types: AMD's encoder, given these after them,
            // divides the bitrate by 30 frames a second whatever the types
            // say, and sends twice as much at 60.
            // `REMOTESYNC_ENCODER_HINTS=0`: none of the settings below
            // (for tests).
            let hints = std::env::var("REMOTESYNC_ENCODER_HINTS").map_or(true, |v| v != "0");
            let codec = transform.cast::<ICodecAPI>().ok().filter(|_| hints);
            if let Some(c) = &codec {
                // Each is a hint: an encoder without it still works.
                let set = |api, value: VARIANT| {
                    let _ = c.SetValue(&api, &value);
                };
                set(CODECAPI_AVLowLatencyMode, VARIANT::from(true));
                set(
                    CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                set(
                    CODECAPI_AVEncCommonMeanBitRate,
                    VARIANT::from(kbps.saturating_mul(1000)),
                );
                set(CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * 4));
                set(CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
            }
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, kbps.saturating_mul(1000))?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &out_type, 0)?;
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &in_type, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let mut m = Mft {
                transform,
                events,
                codec,
                name,
                input,
                output,
                header: Vec::new(),
                provides: false,
                out_size: 0,
                time: 0,
                duration: 10_000_000 / i64::from(fps),
                produced: 0,
                gpu,
                key: None,
                started: None,
            };
            m.output_changed()?;
            Ok(m)
        }
    }

    /// Reads what the output type says: the parameter sets, and who
    /// allocates output samples.
    fn output_changed(&mut self) -> Result<()> {
        // SAFETY: as in `configure`.
        unsafe {
            self.header.clear();
            if let Ok(t) = self.transform.GetOutputCurrentType(0)
                && let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
            {
                let mut blob = vec![0u8; size as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                    .is_ok()
                {
                    self.header = blob;
                }
            }
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides = info.dwFlags & provides != 0;
            self.out_size = info.cbSize.max(
                self.output
                    .0
                    .saturating_mul(self.output.1)
                    .saturating_mul(2),
            );
        }
        Ok(())
    }

    /// Encodes until the session goes away.
    pub(super) fn run(
        &mut self,
        cmds: &Receiver<Cmd>,
        out: &SyncSender<Result<Encoded>>,
    ) -> Result<()> {
        let Some(events) = self.events.clone() else {
            // Synchronous: in, then out until it wants more.
            loop {
                match cmds.recv_timeout(Duration::from_millis(100)) {
                    Ok(Cmd::Frame(bgrx)) => {
                        self.feed(&bgrx, out)?;
                        while self.drain(out)? {}
                    }
                    Ok(Cmd::Keyframe) => self.force_keyframe(),
                    Ok(Cmd::Bitrate(kbps)) => self.set_bitrate(kbps),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        };
        // Asynchronous: the encoder's events say when.
        let mut wanted = 0u32;
        let mut waiting: Option<Arc<Vec<u8>>> = None;
        let started = std::time::Instant::now();
        let (mut asked, mut ready, mut given) = (0u32, 0u32, 0u32);
        // Any other event (an error's), for the failure's message.
        let mut other: Option<String> = None;
        loop {
            // Nothing out of it after a while: this hardware encoder doesn't
            // work here. It's recorded, and the session starts again with
            // the next one (in the end, the software one).
            if self.produced == 0 && started.elapsed() > Duration::from_secs(3) {
                if let Some(key) = &self.key {
                    record_dud(key);
                    forget_good();
                }
                bail!(
                    "{} gave nothing in 3 s ({asked} input requests, {ready} output events, \
                     {given} pictures given{}): trying the next encoder",
                    self.name,
                    other
                        .as_deref()
                        .map(|o| format!(", then {o}"))
                        .unwrap_or_default()
                );
            }
            loop {
                // SAFETY: this encoder's events, on its thread.
                match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        // SAFETY: as above.
                        let kind = unsafe { event.GetType()? };
                        if kind == METransformNeedInput.0 as u32 {
                            wanted += 1;
                            asked += 1;
                        } else if kind == METransformHaveOutput.0 as u32 {
                            ready += 1;
                            self.drain(out)?;
                        } else {
                            // SAFETY: as above.
                            let status = unsafe { event.GetStatus() }.map_or(0, |h| h.0);
                            let what = format!("event {kind} (status 0x{:08X})", status as u32);
                            if other.is_none() {
                                log::warn!("desktop: {}: {what}", self.name);
                            }
                            other = Some(what);
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if wanted > 0
                && let Some(bgrx) = waiting.take()
            {
                self.feed(&bgrx, out)?;
                wanted -= 1;
                given += 1;
            }
            match cmds.recv_timeout(Duration::from_millis(2)) {
                // The newest picture waits for the encoder (an older one
                // still waiting is dropped).
                Ok(Cmd::Frame(bgrx)) => waiting = Some(bgrx),
                Ok(Cmd::Keyframe) => self.force_keyframe(),
                Ok(Cmd::Bitrate(kbps)) => self.set_bitrate(kbps),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    /// Feeds grey pictures as asked until one comes out (true) or `wait`
    /// passes.
    pub(super) fn probe(&mut self, wait: Duration) -> bool {
        let Some(events) = self.events.clone() else {
            return false;
        };
        let (tx, _rx) = mpsc::sync_channel(64);
        let grey = vec![128u8; self.input.0 as usize * self.input.1 as usize * 4];
        let started = std::time::Instant::now();
        while self.produced == 0 && started.elapsed() < wait {
            // SAFETY: this encoder's events, on its thread.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    // SAFETY: as above.
                    let kind = unsafe { event.GetType() }.unwrap_or(0);
                    let done = if kind == METransformNeedInput.0 as u32 {
                        self.feed(&grey, &tx)
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.drain(&tx).map(|_| ())
                    } else {
                        Ok(())
                    };
                    if done.is_err() {
                        return false;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return false,
            }
        }
        self.produced > 0
    }

    fn force_keyframe(&self) {
        if let Some(c) = &self.codec {
            // SAFETY: this encoder's interface, on its thread.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
    }

    fn set_bitrate(&self, kbps: u32) {
        if let Some(c) = &self.codec {
            // SAFETY: this encoder's interface, on its thread.
            let r = unsafe {
                c.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(kbps.saturating_mul(1000)),
                )
            };
            if let Err(e) = r {
                log::info!("desktop: {}: the bitrate was not taken: {e}", self.name);
            }
        }
    }

    /// Converts and hands over one picture.
    fn feed(&mut self, bgrx: &[u8], out: &SyncSender<Result<Encoded>>) -> Result<()> {
        let nv12 = bgrx_to_nv12(bgrx, self.input, self.output);
        // SAFETY: a new sample of one buffer, filled within its length
        // between Lock and Unlock.
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = match &self.gpu {
                Some(g) => g.upload(&nv12, self.output)?,
                None => {
                    let len = u32::try_from(nv12.len())?;
                    let buffer = MFCreateMemoryBuffer(len)?;
                    let mut data = std::ptr::null_mut();
                    buffer.Lock(&mut data, None, None)?;
                    std::ptr::copy_nonoverlapping(nv12.as_ptr(), data, nv12.len());
                    buffer.Unlock()?;
                    buffer.SetCurrentLength(len)?;
                    buffer
                }
            };
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.duration)?;
            self.time += self.duration;
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Output first, then this again.
                    while self.drain(out)? {}
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                r => r?,
            }
        }
        Ok(())
    }

    /// Takes one output sample, if there is one: false when the encoder
    /// wants more input.
    fn drain(&mut self, out: &SyncSender<Result<Encoded>>) -> Result<bool> {
        // SAFETY: the output buffer's sample and events are taken out of
        // their ManuallyDrop wrappers exactly once, after the call.
        unsafe {
            let given: Option<IMFSample> = if self.provides {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                Some(s)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let [buffer] = &mut buffers;
            let sample = ManuallyDrop::take(&mut buffer.pSample);
            drop(ManuallyDrop::take(&mut buffer.pEvents));
            match result {
                Ok(()) => {
                    if let Some(s) = sample {
                        let encoded = self.encoded(&s)?;
                        self.produced += 1;
                        if out.send(Ok(encoded)).is_err() {
                            bail!("the session ended");
                        }
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    self.output_changed()?;
                    Ok(true)
                }
                Err(e) => Err(e.into()),
            }
        }
    }

    fn encoded(&self, sample: &IMFSample) -> Result<Encoded> {
        // SAFETY: the sample's contiguous buffer, read between Lock and
        // Unlock within its current length.
        unsafe {
            let keyframe = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .is_ok_and(|v| v != 0);
            let time = sample.GetSampleTime().unwrap_or(0);
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
            buffer.Unlock()?;
            // Some encoders don't mark keyframes: an IDR slice is one.
            let keyframe = keyframe || crate::remote::nal_types(&bytes).any(|t| t == 5);
            // A keyframe without its parameter sets gets them in front.
            let has_sps = crate::remote::nal_types(&bytes).any(|t| t == 7);
            let bytes = if keyframe && !has_sps && !self.header.is_empty() {
                [self.header.as_slice(), &bytes].concat()
            } else {
                bytes
            };
            Ok(Encoded {
                micros: u64::try_from(time / 10).unwrap_or(0),
                keyframe,
                data: bytes,
            })
        }
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        // SAFETY: ends this encoder's stream, on its thread.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

/// Media Foundation, started for the encoder's thread and shut down with
/// the encoder chosen (probes made along the way don't shut it down).
pub(super) struct Started;

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: ends what `Mft::open` started, on the same thread.
        let _ = unsafe { MFShutdown() };
    }
}
