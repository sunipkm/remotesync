//! H.264 from Media Foundation: BGRx pictures in (converted to NV12 here),
//! Annex B access units out, the parameter sets before each keyframe, no
//! B-frames. A hardware encoder is used where there is one (these run
//! asynchronously, driven by their events), else Microsoft's software
//! encoder.
//!
//! Media Foundation's objects stay on one thread: the encoder runs on its
//! own, fed and read through channels.

use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::bgrx_to_nv12;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

enum Cmd {
    Frame(Vec<u8>),
    Keyframe,
}

/// A running encoder (its thread).
pub struct Encoder {
    cmds: SyncSender<Cmd>,
    out: Mutex<Receiver<Result<Encoded>>>,
    /// The encoder's kind, for the log.
    pub name: &'static str,
}

impl Encoder {
    /// Starts an encoder for BGRx pictures of `input` size, scaled to
    /// `output`.
    pub fn start(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        let fps = fps.clamp(1, 60);
        let (cmds, from_session) = mpsc::sync_channel(2);
        let (to_session, out) = mpsc::sync_channel(16);
        let (ready, started) = mpsc::channel::<Result<&'static str>>();
        std::thread::Builder::new()
            .name("desktop-encode".into())
            .spawn(move || {
                let mut mft = match Mft::open(input, output, fps, kbps) {
                    Ok(m) => {
                        let _ = ready.send(Ok(m.name));
                        m
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = mft.run(&from_session, &to_session) {
                    let _ = to_session.send(Err(e));
                }
            })?;
        let name = started.recv().context("the encoder stopped")??;
        Ok(Encoder {
            cmds,
            out: Mutex::new(out),
            name,
        })
    }

    /// Hands over one BGRx picture (dropped if the encoder is behind).
    pub fn push(&self, bgrx: Vec<u8>) -> Result<()> {
        match self.cmds.try_send(Cmd::Frame(bgrx)) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => bail!("the encoder stopped"),
        }
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        let _ = self.cmds.send(Cmd::Keyframe);
    }

    /// The next encoded frame, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Result<Option<Encoded>> {
        let out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        match out.recv_timeout(wait) {
            Ok(r) => r.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("the encoder stopped"),
        }
    }
}

/// Two 32-bit values in one Media Foundation attribute (sizes, rates).
fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// The encoder itself, on its thread.
struct Mft {
    transform: IMFTransform,
    /// A hardware encoder's events (it says when it wants input and has
    /// output); None for a synchronous one.
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    name: &'static str,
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
}

impl Mft {
    fn open(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Mft> {
        // SAFETY: this thread's COM and Media Foundation, for as long as it
        // runs (shut down in `Drop`).
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
        }
        let kinds = [
            (
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                "Media Foundation (hardware)",
            ),
            (
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                "Media Foundation (software)",
            ),
        ];
        let mut failures = Vec::new();
        for (flags, name) in kinds {
            for activate in encoders(flags)? {
                match Mft::configure(&activate, flags, name, input, output, fps, kbps) {
                    Ok(m) => return Ok(m),
                    Err(e) => failures.push(format!("{name}: {e:#}")),
                }
            }
        }
        bail!("no H.264 encoder started ({})", failures.join("; "))
    }

    fn configure(
        activate: &IMFActivate,
        flags: MFT_ENUM_FLAG,
        name: &'static str,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
        kbps: u32,
    ) -> Result<Mft> {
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
            let codec = transform.cast::<ICodecAPI>().ok();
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
    fn run(&mut self, cmds: &Receiver<Cmd>, out: &SyncSender<Result<Encoded>>) -> Result<()> {
        let Some(events) = self.events.clone() else {
            // Synchronous: in, then out until it wants more.
            loop {
                match cmds.recv_timeout(Duration::from_millis(100)) {
                    Ok(Cmd::Frame(bgrx)) => {
                        self.feed(&bgrx, out)?;
                        while self.drain(out)? {}
                    }
                    Ok(Cmd::Keyframe) => self.force_keyframe(),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        };
        // Asynchronous: the encoder's events say when.
        let mut wanted = 0u32;
        let mut waiting: Option<Vec<u8>> = None;
        loop {
            loop {
                // SAFETY: this encoder's events, on its thread.
                match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        // SAFETY: as above.
                        let kind = unsafe { event.GetType()? };
                        if kind == METransformNeedInput.0 as u32 {
                            wanted += 1;
                        } else if kind == METransformHaveOutput.0 as u32 {
                            self.drain(out)?;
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
            }
            match cmds.recv_timeout(Duration::from_millis(2)) {
                // The newest picture waits for the encoder (an older one
                // still waiting is dropped).
                Ok(Cmd::Frame(bgrx)) => waiting = Some(bgrx),
                Ok(Cmd::Keyframe) => self.force_keyframe(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    fn force_keyframe(&self) {
        if let Some(c) = &self.codec {
            // SAFETY: this encoder's interface, on its thread.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
    }

    /// Converts and hands over one picture.
    fn feed(&mut self, bgrx: &[u8], out: &SyncSender<Result<Encoded>>) -> Result<()> {
        let nv12 = bgrx_to_nv12(bgrx, self.input, self.output);
        // SAFETY: a new sample of one buffer, filled within its length
        // between Lock and Unlock.
        unsafe {
            let sample = MFCreateSample()?;
            let len = u32::try_from(nv12.len())?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), data, nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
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
            // A keyframe without its parameter sets gets them in front.
            let has_sps = super::nal_types(&bytes).any(|t| t == 7);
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
        // SAFETY: ends what `open` started, on the same thread.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = MFShutdown();
        }
    }
}

/// The H.264 encoders of a kind (hardware or software), best first.
fn encoders(flags: MFT_ENUM_FLAG) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Media Foundation allocates the list; each entry is taken
    // (released when dropped) and the list freed once.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let entries = std::slice::from_raw_parts_mut(list, count as usize);
        let found = entries.iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}
