//! Windows.Graphics.Capture: its picker, and the frames of what was picked.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCapturePicker, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::UI::Shell::IInitializeWithWindow;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::Interface;

use super::{Picture, Source};
use crate::remote::capture::staging_texture;

/// Frames in the pool: one being read, one being drawn.
const BUFFERS: i32 = 2;

/// The picked window or monitor, captured.
struct Picked {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    winrt: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// The pool's frame size, and a staging texture of the content's
    /// size (in even numbers), with that size.
    pool_size: SizeInt32,
    staging: Option<(ID3D11Texture2D, (u32, u32))>,
    screen: Option<super::super::Screen>,
}

// SAFETY: the device is created without the single-threaded flag,
// the frame pool is free-threaded, and the share uses it from one
// thread at a time.
unsafe impl Send for Picked {}

impl Drop for Picked {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Source for Picked {
    fn screen(&self) -> Option<super::super::Screen> {
        self.screen
    }

    fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
        let until = Instant::now() + wait;
        // A null frame (none yet) is an error to the bindings.
        let frame = loop {
            if let Ok(f) = self.pool.TryGetNextFrame() {
                break f;
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let content = frame.ContentSize()?;
        // A window resized: frames of the new size from the next on.
        if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height {
            self.pool.Recreate(
                &self.winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                BUFFERS,
                content,
            )?;
            self.pool_size = content;
        }
        let even = |v: i32| u32::try_from(v.max(2)).unwrap_or(2) & !1;
        let size = (even(content.Width), even(content.Height));
        if self.staging.as_ref().is_none_or(|(_, s)| *s != size) {
            self.staging = Some((staging_texture(&self.device, size.0, size.1)?, size));
        }
        let (staging, _) = self.staging.as_ref().context("no staging texture")?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: the frame's own texture, read before the frame is
        // closed; the region lies within the frame and the staging
        // texture, and the mapping is released before returning.
        let bgrx = unsafe {
            let texture: ID3D11Texture2D = access.GetInterface()?;
            let region = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: size.0,
                bottom: size.1,
                back: 1,
            };
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("reading the picture")?;
            let row = size.0 as usize * 4;
            let pitch = mapped.RowPitch as usize;
            let data =
                std::slice::from_raw_parts(mapped.pData as *const u8, pitch * size.1 as usize);
            let mut bgrx = Vec::with_capacity(row * size.1 as usize);
            for r in 0..size.1 as usize {
                let start = r * pitch;
                let line = data
                    .get(start..start + row)
                    .ok_or_else(|| anyhow!("a picture shorter than its size"));
                match line {
                    Ok(l) => bgrx.extend_from_slice(l),
                    Err(e) => {
                        self.context.Unmap(staging, 0);
                        return Err(e);
                    }
                }
            }
            self.context.Unmap(staging, 0);
            bgrx
        };
        let _ = frame.Close();
        Ok(Some((bgrx, size)))
    }
}

/// The monitor of a picked item's size, where it is on the desktop:
/// the picker does not say whether it gave a monitor or a window,
/// and a window as large as a monitor is taken for one.
fn monitor_of(size: SizeInt32) -> Option<super::super::Screen> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    use windows::core::BOOL;
    unsafe extern "system" fn each(_: HMONITOR, _: HDC, rect: *mut RECT, found: LPARAM) -> BOOL {
        // SAFETY: the pointers Windows gives for the call, and the
        // vector passed below, alive until EnumDisplayMonitors returns.
        unsafe {
            if let (Some(r), Some(all)) = (rect.as_ref(), (found.0 as *mut Vec<RECT>).as_mut()) {
                all.push(*r);
            }
        }
        BOOL(1)
    }
    let mut all: Vec<RECT> = Vec::new();
    // SAFETY: the callback only pushes to `all`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(each),
            LPARAM(&mut all as *mut Vec<RECT> as isize),
        )
    };
    let r = all
        .iter()
        .find(|r| r.right - r.left == size.Width && r.bottom - r.top == size.Height)?;
    Some(super::super::Screen {
        origin: Some((r.left, r.top)),
        size: (
            u32::try_from(size.Width).ok()?,
            u32::try_from(size.Height).ok()?,
        ),
    })
}

/// The window to show the picker over: the app's, in front when its
/// user pressed Share Screen.
fn owner() -> Result<HWND> {
    // SAFETY: plain queries of the foreground window and its process.
    unsafe {
        let window = GetForegroundWindow();
        let mut process = 0u32;
        GetWindowThreadProcessId(window, Some(&mut process));
        if window.is_invalid() || process != GetCurrentProcessId() {
            bail!("Open the RemoteSync window to share a screen");
        }
        Ok(window)
    }
}

/// The system's picker (Windows.Graphics.Capture), then a frame pool
/// of what was picked.
pub fn pick() -> Result<Box<dyn Source>> {
    // SAFETY: this thread's COM, for the WinRT objects below; already
    // initialized is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let window = owner()?;
    let picker = GraphicsCapturePicker::new().context("the capture picker")?;
    // SAFETY: a window of this process, for the picker to belong to.
    unsafe { picker.cast::<IInitializeWithWindow>()?.Initialize(window)? };
    let item: GraphicsCaptureItem = picker
        .PickSingleItemAsync()?
        .join()
        .map_err(|_| anyhow!("Sharing was cancelled"))?;
    // A cancelled picker answers without an item.
    let size = item.Size().map_err(|_| anyhow!("Sharing was cancelled"))?;
    let mut device = None;
    let mut context = None;
    // SAFETY: the out-pointers are locals.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("Direct3D")?;
    let device: ID3D11Device = device.context("no Direct3D device")?;
    let context = context.context("no Direct3D context")?;
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: a Direct3D device's DXGI interface.
    let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        BUFFERS,
        size,
    )?;
    let session = pool.CreateCaptureSession(&item)?;
    // Windows 10 2004 and later; earlier ones draw the cursor anyway.
    let _ = session.SetIsCursorCaptureEnabled(true);
    session.StartCapture()?;
    Ok(Box::new(Picked {
        context,
        device,
        winrt,
        pool,
        session,
        pool_size: size,
        staging: None,
        screen: monitor_of(size),
    }))
}
