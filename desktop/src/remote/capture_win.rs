//! The screen, on Windows: the primary monitor through DXGI Desktop
//! Duplication, with the pointer drawn in from the shape DXGI reports.
//!
//! Duplication reports only what changed: the last picture is kept, and a
//! frame with nothing new is that picture again. When Windows shows another
//! desktop (the sign-in prompt, a UAC prompt) or another resolution, capture
//! ends with [`Handover`] and is opened again on a new thread.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Devices::Display::{SDC_APPLY, SDC_TOPOLOGY_EXTEND, SetDisplayConfig};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use super::wire::Monitor;
use super::{Cursor, Handover, Rect, draw_cursor, pick};

/// How many pictures are taken between two looks at which desktop is shown.
const LOOK_EVERY: u32 = 8;

/// The pointer as DXGI last reported it.
#[derive(Default)]
struct Pointer {
    visible: bool,
    /// Its top left, from the monitor's top left.
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    /// Premultiplied ARGB (see [`Cursor`]).
    argb: Vec<u32>,
}

/// Whether Windows lists a display (none: every monitor is turned off).
fn has_display() -> bool {
    // SAFETY: DXGI enumeration; nothing kept.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        (0..)
            .map_while(|a| factory.EnumAdapters1(a).ok())
            .any(|a| a.EnumOutputs(0).is_ok())
    }
}

/// A display for capture: with none turned on, a virtual display from
/// RemoteSync's service (see `vdisplay_win.rs`), of `size` (else
/// 1920×1080), held while the returned value is kept.
pub fn ensure_display(size: (u32, u32)) -> Result<Option<Box<dyn std::any::Any + Send>>> {
    if has_display() {
        return Ok(None);
    }
    let (w, h) = match size {
        (0, _) | (_, 0) => (1920, 1080),
        (w, h) => (w & !1, h & !1),
    };
    let held: Box<dyn std::any::Any + Send> =
        if super::host::AGENT.load(std::sync::atomic::Ordering::Relaxed) {
            // The console agent is SYSTEM: it switches the display itself.
            super::vdisplay::set(Some((w, h))).context(
                "this computer has no display turned on, and RemoteSync's virtual display is not \
             available",
            )?;
            Box::new(OwnDisplay)
        } else {
            Box::new(remotesync_core::winservice::virtual_display(w, h).context(
                "this computer has no display turned on, and RemoteSync's virtual display is not \
             available",
            )?)
        };
    let started = std::time::Instant::now();
    let mut extended = false;
    while !has_display() {
        let waited = started.elapsed();
        if waited > std::time::Duration::from_secs(15) {
            bail!(
                "the virtual display is on, but Windows does not show the desktop on it \
                 (Display settings may list it as not in use)"
            );
        }
        // Connected but not part of the desktop: Windows is asked to
        // extend the desktop onto every connected display (as Sunshine does).
        if !extended && waited > std::time::Duration::from_secs(2) {
            extended = true;
            // SAFETY: no paths or modes given: the topology alone, applied.
            let r = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
            log::info!("desktop: extending the desktop onto the virtual display ({r})");
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    log::info!("desktop: on a virtual display ({w}×{h})");
    Ok(Some(held))
}

/// The virtual display the console agent switched on, off again when
/// dropped.
struct OwnDisplay;

impl Drop for OwnDisplay {
    fn drop(&mut self) {
        if let Err(e) = super::vdisplay::set(None) {
            log::warn!("desktop: turning the virtual display off: {e:#}");
        }
    }
}

/// A captured picture: BGRx, 4 bytes a pixel, rows top to bottom, no
/// padding.
pub type Picture = Vec<u8>;

/// One monitor, captured. Stays on the thread that opened it.
pub struct Capture {
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    rect: Rect,
    /// Which monitor, in `list`.
    index: usize,
    list: Vec<Monitor>,
    /// The last picture, BGRx.
    last: Vec<u8>,
    pointer: Pointer,
    /// The desktop captured, where the process follows the input desktop.
    desktop: Option<String>,
    grabs: u32,
}

impl Capture {
    /// Monitor `index` (see [`Capture::monitors`]), or the primary (the
    /// one at the desktop's origin), else the first.
    pub fn open(index: Option<usize>, _fps: u32) -> Result<Capture> {
        // In the console agent: the desktop shown (the lock screen, a UAC
        // prompt), not the one this thread started on.
        // Its name is read first: a switch in between is then seen by
        // `grab` as one more change, never missed.
        let desktop = remotesync_input::input_desktop_name();
        remotesync_input::attach_to_input_desktop();
        // SAFETY: plain DXGI and Direct3D calls; every out-pointer is a
        // local that outlives the call.
        unsafe {
            let all = outputs()?;
            if all.is_empty() {
                bail!(
                    "this computer has no display turned on (Windows lists none): \
                     turn a monitor on, or attach a display emulator plug"
                );
            }
            let listed: Vec<(Monitor, ())> = all.iter().map(|(m, ..)| (m.clone(), ())).collect();
            let index = pick(&listed, index)?;
            let list = listed.into_iter().map(|(m, ())| m).collect();
            let (_, adapter, output) = all.into_iter().nth(index).context("no such monitor")?;
            // Its adapter's hardware encoders are tried first.
            if let Ok(d) = adapter.GetDesc1() {
                let l = d.AdapterLuid;
                super::encode::PREFERRED_ADAPTER.store(
                    (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            let desc = output.GetDesc()?;
            let r = desc.DesktopCoordinates;
            let rect = Rect {
                x: r.left,
                y: r.top,
                width: u32::try_from(r.right - r.left)?,
                height: u32::try_from(r.bottom - r.top)?,
            };
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Direct3D")?;
            let device = device.context("no Direct3D device")?;
            let context = context.context("no Direct3D context")?;
            let output: IDXGIOutput1 = output.cast()?;
            let dup = output
                .DuplicateOutput(&device)
                .context("desktop duplication")?;
            let staging = staging_texture(&device, rect.width, rect.height)?;
            let mut capture = Capture {
                context,
                dup,
                staging,
                rect,
                index,
                list,
                last: vec![0; rect.width as usize * rect.height as usize * 4],
                pointer: Pointer::default(),
                desktop,
                grabs: 0,
            };
            // Duplication starts with the whole desktop: waited for, so
            // that the first picture isn't a black one.
            let until = Instant::now() + Duration::from_millis(500);
            // (An error here comes again in `grab`, which handles it.)
            while let Ok(false) = capture.update(50)
                && Instant::now() < until
            {}
            if let Some(name) = &capture.desktop {
                log::info!(
                    "desktop: capturing Windows' {name} desktop, {}×{}",
                    rect.width,
                    rect.height
                );
            }
            Ok(capture)
        }
    }

    /// The monitor's place on the desktop.
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// The pictures' size, in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.rect.width, self.rect.height)
    }

    /// Which monitor this is, in [`Capture::monitors`].
    pub fn monitor(&self) -> usize {
        self.index
    }

    /// The computer's monitors, as they were when capture opened.
    pub fn monitors(&self) -> Vec<Monitor> {
        self.list.clone()
    }

    /// The monitor now, with the pointer.
    pub fn grab(&mut self) -> Result<Picture> {
        // Duplication doesn't always fail when another desktop is shown: it
        // may only report nothing new, for ever.
        self.grabs = self.grabs.wrapping_add(1);
        if self.desktop.is_some() && self.grabs.is_multiple_of(LOOK_EVERY) {
            let now = remotesync_input::input_desktop_name();
            if now.is_some() && now != self.desktop {
                return Err(Handover.into());
            }
        }
        match self.update(0) {
            Ok(_) => {}
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(Handover.into()),
            Err(e) => bail!("desktop duplication: {e}"),
        }
        let mut out = self.last.clone();
        let p = &self.pointer;
        if p.visible && !p.argb.is_empty() {
            draw_cursor(
                &mut out,
                Rect {
                    x: 0,
                    y: 0,
                    ..self.rect
                },
                Cursor {
                    x: p.x,
                    y: p.y,
                    width: p.width,
                    height: p.height,
                    argb: &p.argb,
                },
            );
        }
        Ok(out)
    }

    /// Takes what changed since the last call, waiting up to `wait_ms` for
    /// it: whether that included a picture.
    fn update(&mut self, wait_ms: u32) -> windows::core::Result<bool> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: out-pointers to locals; the frame is released below on
        // every path once acquired.
        unsafe {
            match self.dup.AcquireNextFrame(wait_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) => return Err(e),
            }
            let done = self.take(&info, resource);
            let _ = self.dup.ReleaseFrame();
            done
        }
    }

    /// Copies an acquired frame's picture and pointer.
    unsafe fn take(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> windows::core::Result<bool> {
        let mut pictured = false;
        // SAFETY (whole function): the frame is acquired; the staging
        // texture is mapped only between Map and Unmap; rows are read
        // within the mapped pitch.
        unsafe {
            if info.LastPresentTime != 0
                && let Some(resource) = resource
            {
                let texture: ID3D11Texture2D = resource.cast()?;
                self.context.CopyResource(&self.staging, &texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row = self.rect.width as usize * 4;
                let pitch = mapped.RowPitch as usize;
                let base = mapped.pData.cast::<u8>().cast_const();
                for (y, line) in self.last.chunks_exact_mut(row).enumerate() {
                    let src = std::slice::from_raw_parts(base.add(y * pitch), row);
                    line.copy_from_slice(src);
                }
                self.context.Unmap(&self.staging, 0);
                pictured = true;
            }
            if info.LastMouseUpdateTime != 0 {
                self.pointer.visible = info.PointerPosition.Visible.as_bool();
                self.pointer.x = info.PointerPosition.Position.x;
                self.pointer.y = info.PointerPosition.Position.y;
            }
            if info.PointerShapeBufferSize > 0 {
                let mut buf = vec![0u8; info.PointerShapeBufferSize as usize];
                let mut needed = 0u32;
                let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                self.dup.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    buf.as_mut_ptr().cast(),
                    &mut needed,
                    &mut shape,
                )?;
                if let Some((width, height, argb)) = pointer_picture(&shape, &buf) {
                    self.pointer.width = width;
                    self.pointer.height = height;
                    self.pointer.argb = argb;
                }
            }
        }
        Ok(pictured)
    }
}

/// Every display Windows shows the desktop on, across adapters, in order:
/// each with its adapter and output.
fn outputs() -> Result<Vec<(Monitor, IDXGIAdapter1, IDXGIOutput)>> {
    let mut out = Vec::new();
    // SAFETY: DXGI enumeration; descriptions are copied out.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("DXGI")?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                let desc = output.GetDesc()?;
                let r = desc.DesktopCoordinates;
                let len = desc
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.DeviceName.len());
                let name = String::from_utf16_lossy(desc.DeviceName.get(..len).unwrap_or_default());
                let monitor = Monitor {
                    name,
                    width: u32::try_from(r.right - r.left).unwrap_or(0),
                    height: u32::try_from(r.bottom - r.top).unwrap_or(0),
                    primary: r.left == 0 && r.top == 0,
                };
                out.push((monitor, adapter.clone(), output));
            }
        }
    }
    Ok(out)
}

/// A texture the CPU reads the desktop's pictures from.
pub(crate) fn staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: a complete description; the out-pointer is a local.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("a staging texture")?;
    texture.context("no staging texture")
}

/// The pointer's shape as premultiplied ARGB: (width, height, pixels).
/// Monochrome pointers' inverting pixels become black.
fn pointer_picture(
    shape: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    buf: &[u8],
) -> Option<(u32, u32, Vec<u32>)> {
    let (w, pitch) = (shape.Width as usize, shape.Pitch as usize);
    let kind = shape.Type as i32;
    if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
        // An AND mask, then an XOR mask, each `Height / 2` rows of bits.
        let h = shape.Height as usize / 2;
        let bit = |row: usize, x: usize| -> bool {
            buf.get(row * pitch + x / 8)
                .is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
        };
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                out.push(match (bit(y, x), bit(y + h, x)) {
                    (true, false) => 0,           // transparent
                    (false, true) => 0xFFFF_FFFF, // white
                    _ => 0xFF00_0000,             // black (and inverted)
                });
            }
        }
        return Some((w as u32, h as u32, out));
    }
    let masked = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0;
    if kind != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 && !masked {
        return None;
    }
    let h = shape.Height as usize;
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let at = y * pitch + x * 4;
            let &[b, g, r, a] = buf.get(at..at + 4)? else {
                return None;
            };
            let (b, g, r, a) = (u32::from(b), u32::from(g), u32::from(r), u32::from(a));
            out.push(if masked {
                // Alpha 0: the colour replaces the screen; 0xFF: it inverts
                // it (shown opaque here).
                0xFF00_0000 | (r << 16) | (g << 8) | b
            } else {
                // Straight alpha, premultiplied here.
                (a << 24) | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255)
            });
        }
    }
    Some((w as u32, h as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_monochrome_pointer_becomes_argb() {
        // 8×2: AND rows then XOR rows; pixel 0 transparent, 1 white, 2
        // black, 3 inverted (black).
        let shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 8,
            Height: 4,
            Pitch: 1,
            HotSpot: Default::default(),
        };
        let buf = [0b1001_0000, 0b1001_0000, 0b0101_0000, 0b0101_0000];
        let (w, h, px) = pointer_picture(&shape, &buf).unwrap();
        assert_eq!((w, h), (8, 2));
        assert_eq!(&px[..4], &[0, 0xFFFF_FFFF, 0xFF00_0000, 0xFF00_0000]);
    }
}
