//! The viewer's picture, on Windows: the host's H.264 decoded by Media
//! Foundation. With a GPU, the pictures stay in its memory: Direct3D 11's
//! video processor scales them into the window's swap chain. Where that
//! doesn't work, they're decoded into memory and drawn from there.

use std::mem::ManuallyDrop;
use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice,
    IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows::core::Interface;
use winit::dpi::PhysicalSize;
use winit::window::Window;

use super::viewer::{Shown, picture_rect};

/// Frames given to a decoder on the GPU without a picture out, before the
/// one in memory takes over.
const SILENT: u32 = 30;

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// A window's picture.
pub struct Screen {
    handle: Arc<Window>,
    decoder: Decoder,
    output: Output,
    /// The window, in pixels.
    window: (u32, u32),
    last: Option<Picture>,
    /// Frames given since the last picture came out.
    silent: u32,
}

/// Where the pictures go.
enum Output {
    Gpu(Box<Gpu>),
    Memory(Surface),
}

impl Screen {
    pub fn new(
        window: &Arc<Window>,
        _size: (u32, u32),
        _decoded: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Screen> {
        let at = window.inner_size();
        let (decoder, output) = match on_gpu(window) {
            Ok((d, g)) => (d, Output::Gpu(Box::new(g))),
            Err(e) => {
                log::info!("viewer: not on the GPU: {e:#}");
                in_memory(window)?
            }
        };
        Ok(Screen {
            handle: window.clone(),
            decoder,
            output,
            window: (at.width, at.height),
            last: None,
            silent: 0,
        })
    }

    /// The host's picture has a new size: the stream says so itself.
    pub fn picture(&mut self, _size: (u32, u32)) {}

    pub fn resized(&mut self, window: PhysicalSize<u32>) {
        self.window = (window.width, window.height);
        self.draw();
    }

    /// One frame (Annex B): decoded and drawn.
    pub fn show(&mut self, _keyframe: bool, data: &[u8]) -> Result<Shown> {
        let mut drawn = Ok(());
        let decoded = self.decoder.decode(data);
        match decoded {
            Ok(Some(p)) => {
                self.silent = 0;
                self.last = Some(p);
                drawn = self.try_draw();
            }
            Ok(None) => self.silent += 1,
            Err(e) => drawn = Err(e),
        }
        let why = match drawn {
            Err(e) => e,
            Ok(()) if self.silent > SILENT => anyhow!("no pictures came out"),
            Ok(()) => return Ok(Shown::Yes),
        };
        if matches!(self.output, Output::Memory(_)) {
            return Err(why);
        }
        log::warn!("viewer: decoding on the GPU: {why:#}: decoding in memory");
        self.last = None;
        self.silent = 0;
        (self.decoder, self.output) = in_memory(&self.handle)?;
        Ok(Shown::NeedsKeyframe)
    }

    /// Draws the last picture again (the window was uncovered or resized).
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
        match &mut self.output {
            Output::Gpu(g) => match &self.last {
                Some(p) => g.present(p, self.window),
                None => Ok(()),
            },
            Output::Memory(surface) => {
                surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
                let mut buffer = surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
                match &self.last {
                    Some(p) => {
                        let nv12 = p.bytes()?;
                        super::nv12_into(&nv12, p.coded, p.shown, &mut buffer, self.window);
                    }
                    None => buffer.fill(0),
                }
                buffer.present().map_err(|e| anyhow!("{e}"))
            }
        }
    }
}

fn on_gpu(window: &Arc<Window>) -> Result<(Decoder, Gpu)> {
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        bail!("not a Windows window");
    };
    let gpu = Gpu::new(HWND(handle.hwnd.get() as *mut _))?;
    Ok((Decoder::new(Some(&gpu.device.manager))?, gpu))
}

fn in_memory(window: &Arc<Window>) -> Result<(Decoder, Output)> {
    let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("drawing: {e}"))?;
    let surface =
        softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("drawing: {e}"))?;
    Ok((Decoder::new(None)?, Output::Memory(surface)))
}

/// A decoded picture (NV12), in the GPU's memory or this computer's.
struct Picture {
    sample: IMFSample,
    /// The size decoded (whole blocks), and the part of it to show, from
    /// the top left.
    coded: (u32, u32),
    shown: (u32, u32),
}

impl Picture {
    /// Its texture, and which of the texture's slices.
    fn texture(&self) -> Result<(ID3D11Texture2D, u32)> {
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
    fn bytes(&self) -> Result<Vec<u8>> {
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
struct Started;

impl Started {
    fn new() -> Result<Started> {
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
struct Decoder {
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
    fn new(gpu: Option<&IMFDXGIDeviceManager>) -> Result<Decoder> {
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
    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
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

/// A Direct3D 11 device, shared with the decoder.
struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

impl Device {
    /// On the default adapter (the primary display's).
    fn new() -> Result<Device> {
        // SAFETY: Direct3D and Media Foundation calls with out-pointers to
        // locals.
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Direct3D")?;
            let device = device.context("no Direct3D device")?;
            let context = context.context("no Direct3D context")?;
            // The decoder uses it from its own threads.
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let (mut token, mut manager) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&device, token)?;
            Ok(Device {
                device,
                context,
                manager,
            })
        }
    }
}

/// The window's swap chain, and the video processor that scales into it.
struct Gpu {
    device: Device,
    chain: IDXGISwapChain1,
    /// The swap chain's size.
    size: (u32, u32),
    scaler: Scaler,
}

impl Gpu {
    fn new(window: HWND) -> Result<Gpu> {
        let device = Device::new()?;
        // SAFETY: the window is alive (its `Screen` keeps it), and the
        // description outlives the call.
        unsafe {
            let factory: IDXGIFactory2 = device
                .device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                // 0: the window's.
                Width: 0,
                Height: 0,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let chain = factory
                .CreateSwapChainForHwnd(&device.device, window, &desc, None, None)
                .context("the window's swap chain")?;
            let scaler = Scaler::new(&device)?;
            Ok(Gpu {
                device,
                chain,
                size: (0, 0),
                scaler,
            })
        }
    }

    /// Scales a picture into the window and shows it.
    fn present(&mut self, picture: &Picture, window: (u32, u32)) -> Result<()> {
        // SAFETY: no view of the swap chain's buffers is kept between
        // calls, as resizing needs.
        unsafe {
            if self.size != window {
                self.chain.ResizeBuffers(
                    0,
                    window.0,
                    window.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.size = window;
            }
            let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            self.scaler.scale(picture, &back, window)?;
            // At the next refresh of the display.
            self.chain.Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }
}

/// Direct3D's video processor: NV12 in, scaled BGRA out.
struct Scaler {
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    made: Option<Made>,
}

/// A video processor for one size of picture and one of output.
struct Made {
    from: (u32, u32),
    to: (u32, u32),
    modes: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Scaler {
    fn new(device: &Device) -> Result<Scaler> {
        Ok(Scaler {
            video: device.device.cast().context("no video processing")?,
            context: device.context.cast().context("no video processing")?,
            made: None,
        })
    }

    /// `picture` into `to` (of `size`): as large as fits, black around it.
    fn scale(&mut self, picture: &Picture, to: &ID3D11Texture2D, size: (u32, u32)) -> Result<()> {
        let (texture, slice) = picture.texture()?;
        // SAFETY: Direct3D calls on this thread with pointers to locals; the
        // stream's view is taken out of its ManuallyDrop once, after the
        // call.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let coded = (desc.Width, desc.Height);
            if self
                .made
                .as_ref()
                .is_none_or(|m| (m.from, m.to) != (coded, size))
            {
                let rate = DXGI_RATIONAL {
                    Numerator: 30,
                    Denominator: 1,
                };
                let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: coded.0,
                    InputHeight: coded.1,
                    OutputFrameRate: rate,
                    OutputWidth: size.0,
                    OutputHeight: size.1,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let modes = self.video.CreateVideoProcessorEnumerator(&content)?;
                let processor = self.video.CreateVideoProcessor(&modes, 0)?;
                self.made = Some(Made {
                    from: coded,
                    to: size,
                    modes,
                    processor,
                });
            }
            let Some(Made {
                modes, processor, ..
            }) = &self.made
            else {
                bail!("no video processor");
            };
            let mut input = None;
            self.video.CreateVideoProcessorInputView(
                &texture,
                modes,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: slice,
                        },
                    },
                },
                Some(&mut input),
            )?;
            let mut output = None;
            self.video.CreateVideoProcessorOutputView(
                to,
                modes,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                },
                Some(&mut output),
            )?;
            let output = output.context("no output view")?;
            let from = RECT {
                left: 0,
                top: 0,
                right: i32::try_from(picture.shown.0)?,
                bottom: i32::try_from(picture.shown.1)?,
            };
            let (x, y, w, h) = picture_rect(picture.shown, size);
            let into = RECT {
                left: x.round() as i32,
                top: y.round() as i32,
                right: (x + w).round() as i32,
                bottom: (y + h).round() as i32,
            };
            let c = &self.context;
            c.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&from));
            c.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&into));
            c.VideoProcessorSetStreamAutoProcessingMode(processor, 0, false);
            // BT.709 (bit 2), limited range (16 to 235: 1 at bit 4), into
            // full-range RGB (0).
            c.VideoProcessorSetStreamColorSpace(
                processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: 1 << 2 | 1 << 4,
                },
            );
            c.VideoProcessorSetOutputColorSpace(
                processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
            );
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            }];
            let done = c.VideoProcessorBlt(processor, &output, 0, &streams);
            let [stream] = &mut streams;
            drop(ManuallyDrop::take(&mut stream.pInputSurface));
            done.context("scaling")
        }
    }
}

/// The primary screen's size in logical pixels, for a host that makes a
/// virtual display; (0, 0) if unknown.
pub fn screen_size() -> (u32, u32) {
    // SAFETY: plain queries.
    let (w, h, dpi) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
            GetDpiForSystem().max(96),
        )
    };
    let logical = |v: i32| u32::try_from(v).unwrap_or(0) * 96 / dpi;
    (logical(w), logical(h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING,
    };

    const SIZE: (u32, u32) = (1920, 1080);

    /// Frames of an orange screen, from this computer's software encoder.
    fn frames() -> Vec<Vec<u8>> {
        // SAFETY: this test runs alone.
        unsafe { std::env::set_var("REMOTESYNC_ENCODER", "software") };
        let enc = super::super::encode::Encoder::start(SIZE, SIZE, 30, 4000).unwrap();
        let picture = [20u8, 100, 200, 0].repeat((SIZE.0 * SIZE.1) as usize);
        let mut out = Vec::new();
        for _ in 0..60 {
            enc.push(picture.clone()).unwrap();
            while let Some(f) = enc.next(std::time::Duration::from_millis(100)).unwrap() {
                out.push(f.data);
            }
        }
        assert!(out.len() > 20, "{} frames", out.len());
        out
    }

    fn near(px: &[u8], what: &str) {
        println!("{what}: {px:?}");
        for (got, want) in px.iter().zip([20i32, 100, 200]) {
            assert!((i32::from(*got) - want).abs() <= 12, "{what}: {px:?}");
        }
    }

    /// The last picture, and that none is held back.
    fn decoded(mut d: Decoder, what: &str) -> Picture {
        let (mut given, mut out, mut last) = (0, 0, None);
        let started = std::time::Instant::now();
        for f in frames() {
            given += 1;
            match d.decode(&f).unwrap() {
                Some(p) => {
                    out += 1;
                    last = Some(p);
                }
                None => println!("{what}: nothing out at frame {given}"),
            }
        }
        println!("{what}: {out} of {given}, {:?}", started.elapsed());
        assert!(out + 1 >= given, "{what} held {} back", given - out);
        let p: Picture = last.unwrap();
        assert_eq!(p.shown, SIZE, "{what}: {:?}", p.coded);
        p
    }

    #[test]
    #[ignore = "uses Windows' codecs"]
    fn pictures_are_decoded_in_memory() {
        let p = decoded(Decoder::new(None).unwrap(), "in memory");
        let mut window = vec![0u32; 400 * 400];
        super::super::nv12_into(
            &p.bytes().unwrap(),
            p.coded,
            p.shown,
            &mut window,
            (400, 400),
        );
        near(&window[200 * 400 + 200].to_le_bytes()[..3], "the middle");
        assert_eq!(window[0], 0, "black around it");
    }

    #[test]
    #[ignore = "uses the GPU"]
    fn pictures_are_decoded_and_scaled_on_the_gpu() {
        let _mf = Started::new().unwrap();
        let device = Device::new().unwrap();
        let p = decoded(Decoder::new(Some(&device.manager)).unwrap(), "on the GPU");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 400,
            Height: 400,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // SAFETY: textures of this device, the mapped one read within its
        // rows.
        unsafe {
            let (mut to, mut copy) = (None, None);
            device
                .device
                .CreateTexture2D(&desc, None, Some(&mut to))
                .unwrap();
            let staging = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            };
            device
                .device
                .CreateTexture2D(&staging, None, Some(&mut copy))
                .unwrap();
            let (to, copy): (ID3D11Texture2D, ID3D11Texture2D) = (to.unwrap(), copy.unwrap());
            Scaler::new(&device)
                .unwrap()
                .scale(&p, &to, (400, 400))
                .unwrap();
            device.context.CopyResource(&copy, &to);
            let mut map = Default::default();
            device
                .context
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .unwrap();
            let at = |x: usize, y: usize| {
                let from = map
                    .pData
                    .cast::<u8>()
                    .add(y * map.RowPitch as usize + x * 4);
                std::slice::from_raw_parts(from, 3).to_vec()
            };
            near(&at(200, 200), "the middle");
            assert_eq!(at(2, 2), [0, 0, 0], "black around it");
        }
    }

    /// The swap chain and the drawing from memory, in a real window.
    #[test]
    #[ignore = "opens a window for a moment"]
    fn pictures_are_drawn_in_a_window() {
        use winit::application::ApplicationHandler;
        use winit::event::WindowEvent;
        use winit::event_loop::{ActiveEventLoop, EventLoop};
        use winit::platform::windows::EventLoopBuilderExtWindows;
        struct Test(Vec<Vec<u8>>);
        impl ApplicationHandler for Test {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                let attributes = Window::default_attributes().with_visible(false);
                let window = Arc::new(event_loop.create_window(attributes).unwrap());
                // Windows gives no swap chain outside the signed-in session
                // (over ssh, say): only the drawing from memory is tested.
                let gpu = on_gpu(&window).map(|_| ());
                println!("on the GPU: {gpu:?}");
                let mut s = Screen::new(&window, SIZE, Arc::new(|| {})).unwrap();
                assert_eq!(matches!(s.output, Output::Gpu(_)), gpu.is_ok());
                for (n, f) in self.0.iter().enumerate() {
                    if n == 20 {
                        s.resized(PhysicalSize::new(500, 300));
                    }
                    assert_eq!(s.show(n == 0, f).unwrap(), Shown::Yes);
                    s.try_draw().unwrap();
                }
                assert_eq!(matches!(s.output, Output::Gpu(_)), gpu.is_ok());
                assert!(s.last.is_some());
                // (A window takes one kind of drawing or the other.)
                drop(s);
                let window = Window::default_attributes().with_visible(false);
                let window = Arc::new(event_loop.create_window(window).unwrap());
                let (mut decoder, output) = in_memory(&window).unwrap();
                let last = self
                    .0
                    .iter()
                    .filter_map(|f| decoder.decode(f).unwrap())
                    .last();
                let mut s = Screen {
                    handle: window,
                    decoder,
                    output,
                    window: (400, 300),
                    last,
                    silent: 0,
                };
                assert!(s.last.is_some());
                s.try_draw().unwrap();
                event_loop.exit();
            }
            fn window_event(
                &mut self,
                _: &ActiveEventLoop,
                _: winit::window::WindowId,
                _: WindowEvent,
            ) {
            }
        }
        let mut test = Test(frames());
        EventLoop::builder()
            .with_any_thread(true)
            .build()
            .unwrap()
            .run_app(&mut test)
            .unwrap();
    }
}
