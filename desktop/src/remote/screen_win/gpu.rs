//! Decoded pictures drawn by the GPU: Direct3D's video processor scales
//! them into the window's swap chain.

use crate::remote::viewer::picture_rect;
use anyhow::{Context, Result, bail};
use std::mem::ManuallyDrop;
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
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::Interface;

use super::decode::Picture;

/// A Direct3D 11 device, shared with the decoder.
pub(super) struct Device {
    pub(super) device: ID3D11Device,
    pub(super) context: ID3D11DeviceContext,
    pub(super) manager: IMFDXGIDeviceManager,
}

impl Device {
    /// On the default adapter (the primary display's).
    pub(super) fn new() -> Result<Device> {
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
pub(super) struct Gpu {
    pub(super) device: Device,
    chain: IDXGISwapChain1,
    /// The swap chain's size.
    size: (u32, u32),
    scaler: Scaler,
}

impl Gpu {
    pub(super) fn new(window: HWND) -> Result<Gpu> {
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
    pub(super) fn present(&mut self, picture: &Picture, window: (u32, u32)) -> Result<()> {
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
pub(super) struct Scaler {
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
    pub(super) fn new(device: &Device) -> Result<Scaler> {
        Ok(Scaler {
            video: device.device.cast().context("no video processing")?,
            context: device.context.cast().context("no video processing")?,
            made: None,
        })
    }

    /// `picture` into `to` (of `size`): as large as fits, black around it.
    pub(super) fn scale(
        &mut self,
        picture: &Picture,
        to: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<()> {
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
