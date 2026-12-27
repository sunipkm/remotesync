//! Microsoft's H.264 decoder, and the pictures it gives.

use anyhow::{Context, Result, bail};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

/// A decoded picture (NV12), in the GPU's memory or this computer's.
pub(super) struct Picture {
    pub(super) sample: IMFSample,
    /// The size decoded (whole blocks), and the part of it to show, from
    /// the top left.
    pub(super) coded: (u32, u32),
    pub(super) shown: (u32, u32),
}

impl Picture {
    /// Its texture, and which of the texture's slices.
    pub(super) fn texture(&self) -> Result<(ID3D11Texture2D, u32)> {
        // SAFETY: the sample's own buffer; the out-pointer is to a local,
        // which takes over the reference.
        unsafe {
            let buffer: IMFDXGIBuffer = self.sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                bail!("a picture without a texture");
            }
            Ok((
                ID3D11Texture2D::from_raw(raw),
                buffer.GetSubresourceIndex()?,
            ))
        }
    }

    /// Its bytes: the Y plane, then U and V interleaved, `coded.0` bytes a
    /// row.
    pub(super) fn bytes(&self) -> Result<Vec<u8>> {
        // SAFETY: read between Lock and Unlock, within the length given.
        unsafe {
            let buffer = self.sample.ConvertToContiguousBuffer()?;
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
            buffer.Unlock()?;
            Ok(bytes)
        }
    }
}

/// Media Foundation, started and shut down once each.
pub(super) struct Started;

impl Started {
    pub(super) fn new() -> Result<Started> {
        // SAFETY: COM for this thread (winit has done the same: asking again
        // changes nothing), and Media Foundation until `drop`.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
        }
        Ok(Started)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: ends what `new` started.
        let _ = unsafe { MFShutdown() };
    }
}

/// Microsoft's H.264 decoder: a picture out for each frame in.
pub(super) struct Decoder {
    transform: IMFTransform,
    /// Output samples come from the decoder (textures; else this allocates
    /// them).
    provides: bool,
    out_size: u32,
    coded: (u32, u32),
    shown: (u32, u32),
    time: i64,
    /// Dropped last.
    _started: Started,
}

impl Decoder {
    /// With `gpu`, it decodes into textures of that device.
    pub(super) fn new(gpu: Option<&IMFDXGIDeviceManager>) -> Result<Decoder> {
        let started = Started::new()?;
        // SAFETY: COM and Media Foundation are started; every pointer is to
        // a local, and the device manager outlives the call (the decoder
        // keeps its own reference).
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("Windows' H.264 decoder")?;
            // Each picture as soon as it's decoded (hints: a decoder
            // without them still works).
            if let Ok(a) = transform.GetAttributes() {
                let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(c) = transform.cast::<ICodecAPI>() {
                let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
            if let Some(g) = gpu {
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.as_raw() as usize)
                    .context("decoding on the GPU")?;
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;
            let mut d = Decoder {
                transform,
                provides: false,
                out_size: 0,
                coded: (0, 0),
                shown: (0, 0),
                time: 0,
                _started: started,
            };
            d.set_output()?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    /// Takes NV12 of the size the stream has now.
    fn set_output(&mut self) -> Result<()> {
        // SAFETY: Media Foundation calls with pointers to locals; the
        // aperture's blob is one MFVideoArea, plain data.
        unsafe {
            for i in 0.. {
                let t = self
                    .transform
                    .GetOutputAvailableType(0, i)
                    .context("the decoder has no NV12 output")?;
                if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &t, 0)?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.coded = ((size >> 32) as u32, size as u32);
                self.shown = self.coded;
                let mut area = [0u8; size_of::<MFVideoArea>()];
                if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None)
                    .is_ok()
                {
                    let area: MFVideoArea = std::ptr::read_unaligned(area.as_ptr().cast());
                    let (w, h) = (area.Area.cx.max(0) as u32, area.Area.cy.max(0) as u32);
                    if w > 0 && h > 0 {
                        self.shown = (w.min(self.coded.0), h.min(self.coded.1));
                    }
                }
                break;
            }
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides = info.dwFlags & provides != 0;
            self.out_size = info.cbSize;
        }
        Ok(())
    }

    /// Decodes one frame: the newest picture out, if any.
    pub(super) fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        // SAFETY: a new sample of one buffer, filled within its length
        // between Lock and Unlock.
        unsafe {
            let sample = MFCreateSample()?;
            let len = u32::try_from(data.len())?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(333_333)?;
            self.time += 333_333;
            let mut newest = None;
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    while let Some(p) = self.output()? {
                        newest = Some(p);
                    }
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                r => r?,
            }
            while let Some(p) = self.output()? {
                newest = Some(p);
            }
            Ok(newest)
        }
    }

    /// Takes one picture out; None when the decoder wants more input.
    fn output(&mut self) -> Result<Option<Picture>> {
        // A new size once a stream; more in a row would be a decoder that
        // never settles.
        for _ in 0..4 {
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
                        return Ok(sample.map(|sample| Picture {
                            sample,
                            coded: self.coded,
                            shown: self.shown,
                        }));
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.set_output()?,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        bail!("the decoder's output does not settle")
    }
}
