//! Pictures handed to a hardware encoder as textures.

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::IMFActivate;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFDXGIDeviceManager, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFT_ENUM_ADAPTER_LUID,
};
use windows::core::Interface;

/// A Direct3D 11 device on a hardware encoder's adapter, handed to it
/// through a DXGI device manager (AMD's encoder takes one picture from
/// memory and then waits without it).
pub(super) struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub(super) manager: IMFDXGIDeviceManager,
}

impl Gpu {
    /// A device on DXGI's adapter `index`, else on the one `activate`
    /// names, else on the default one.
    pub(super) fn for_encoder(activate: &IMFActivate, index: Option<u32>) -> Result<Gpu> {
        // SAFETY: DXGI and Direct3D calls; out-pointers to locals.
        unsafe {
            let luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
            let mut adapter: Option<IDXGIAdapter1> = None;
            // `REMOTESYNC_ENCODER_ADAPTER`: DXGI's adapter of that index
            // (for tests).
            let forced = std::env::var("REMOTESYNC_ENCODER_ADAPTER")
                .ok()
                .and_then(|j| j.parse::<u32>().ok());
            if let Some(j) = forced.or(index) {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                adapter = Some(factory.EnumAdapters1(j)?);
            } else if let Some(luid) = luid {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                for i in 0.. {
                    let Ok(a) = factory.EnumAdapters1(i) else {
                        break;
                    };
                    let l = a.GetDesc1()?.AdapterLuid;
                    if (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart) == luid {
                        adapter = Some(a);
                        break;
                    }
                }
            }
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                adapter.as_deref(),
                if adapter.is_some() {
                    D3D_DRIVER_TYPE_UNKNOWN
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Direct3D for the encoder")?;
            let device = device.context("no Direct3D device")?;
            let context = context.context("no Direct3D context")?;
            // The encoder uses it from its own threads.
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&device, token)?;
            Ok(Gpu {
                device,
                context,
                manager,
            })
        }
    }

    /// An NV12 picture as a texture, in a buffer for a sample.
    pub(super) fn upload(
        &self,
        nv12: &[u8],
        (w, h): (u32, u32),
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaBuffer> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        if nv12.len() < (w as usize) * (h as usize) * 3 / 2 {
            bail!("a short picture");
        }
        // SAFETY: a new texture of the picture's size, filled from a
        // buffer that holds both of NV12's planes (pitch `w`).
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("an NV12 texture")?;
            let texture = texture.context("no NV12 texture")?;
            self.context
                .UpdateSubresource(&texture, 0, None, nv12.as_ptr().cast(), w, 0);
            // The encoder reads it on its own threads: the upload goes to
            // the GPU now, not with this context's next batch.
            self.context.Flush();
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)?;
            let len = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(len)?;
            Ok(buffer)
        }
    }
}
