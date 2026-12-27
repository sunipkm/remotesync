//! The viewer's picture, on Windows: the host's H.264 decoded by Media
//! Foundation. With a GPU, the pictures stay in its memory: Direct3D 11's
//! video processor scales them into the window's swap chain. Where that
//! doesn't work, they're decoded into memory and drawn from there.

mod decode;
mod gpu;
#[cfg(test)]
mod tests;

use super::viewer::Shown;
use anyhow::{Result, anyhow, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::num::NonZeroU32;
use std::sync::Arc;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use winit::dpi::PhysicalSize;
use winit::window::Window;

use decode::{Decoder, Picture};
use gpu::Gpu;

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
