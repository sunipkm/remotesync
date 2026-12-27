//! The viewer's window while its session connects: open at once, with a
//! spinner, until the host answers (`viewer::run`). The first session's
//! view then takes the window over, so that it stays where it opened.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes, WindowId};

/// How often the spinner moves (where it is drawn here: Linux, Windows).
pub const FRAME: Duration = Duration::from_millis(80);

/// The app's icon on a viewer window, in its title bar and the taskbar: in
/// the app's accent ([`super::icon_file`]); without it, on Windows the
/// icon in the program's resources, where the app's build puts it as
/// resource 32512 (winit otherwise gives the system's generic icon).
/// On macOS, windows have none: see [`dock_icon`].
pub fn with_app_icon(attrs: WindowAttributes) -> WindowAttributes {
    #[cfg(not(target_os = "macos"))]
    match accent_icon() {
        Ok(icon) => {
            #[cfg(windows)]
            let attrs = {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs.with_taskbar_icon(Some(icon.clone()))
            };
            return attrs.with_window_icon(Some(icon));
        }
        Err(e) => log::debug!("viewer: no icon in the accent: {e:#}"),
    }
    #[cfg(windows)]
    {
        use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
        match winit::window::Icon::from_resource(32512, None) {
            Ok(icon) => attrs
                .with_window_icon(Some(icon.clone()))
                .with_taskbar_icon(Some(icon)),
            Err(e) => {
                log::debug!("viewer: no icon from the program's resources: {e}");
                attrs
            }
        }
    }
    #[cfg(not(windows))]
    attrs
}

/// The app's icon as the app left it.
#[cfg(not(target_os = "macos"))]
fn accent_icon() -> Result<winit::window::Icon> {
    let file = std::fs::File::open(super::icon_file(&remotesync_core::config::home_dir()))?;
    let (rgba, width, height) = read_png(std::io::BufReader::new(file))?;
    Ok(winit::window::Icon::from_rgba(rgba, width, height)?)
}

/// A PNG's pixels as RGBA, its width and height.
#[cfg(not(target_os = "macos"))]
fn read_png(from: impl std::io::BufRead + std::io::Seek) -> Result<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(from);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let Some(size) = reader.output_buffer_size() else {
        anyhow::bail!("too large");
    };
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels)?;
    pixels.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels,
        // Opaque: a browser may leave the alpha out.
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| p.iter().copied().chain([255]))
            .collect(),
        other => anyhow::bail!("not in color ({other:?})"),
    };
    Ok((rgba, info.width, info.height))
}

/// The viewer's Dock icon in the app's accent: the viewer is a process of
/// its own, which has the installed icon otherwise.
#[cfg(target_os = "macos")]
pub fn dock_icon() {
    use objc2::{AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;
    // None for the default accent.
    let Ok(png) = std::fs::read(super::icon_file(&remotesync_core::config::home_dir())) else {
        return;
    };
    let (Some(mtm), Some(image)) = (
        MainThreadMarker::new(),
        NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&png)),
    ) else {
        return;
    };
    // SAFETY: on the main thread, with an image.
    unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
}

/// The window's size while connecting, until the picture's is known.
const SIZE: LogicalSize<f64> = LogicalSize::new(960.0, 600.0);

/// Whether a window of `size` is no longer as [`Connecting::open`] made it:
/// the user maximized, tiled or resized it (or the window manager did).
/// Rounding to pixels is no change.
fn changed(size: LogicalSize<f64>) -> bool {
    (size.width - SIZE.width).abs() > 2.0 || (size.height - SIZE.height).abs() > 2.0
}

/// Whether the window that opened while connecting keeps its size when the
/// picture arrives.
pub fn keeps_size(window: &Window) -> bool {
    super::viewer::fills_screen(window)
        || changed(window.inner_size().to_logical(window.scale_factor()))
}

pub struct Connecting {
    window: Arc<Window>,
    spinner: Option<Spinner>,
}

impl Connecting {
    /// The window, titled "`title` — Connecting…", with its spinner.
    pub fn open(event_loop: &ActiveEventLoop, title: &str) -> Result<Connecting> {
        let attrs = with_app_icon(
            Window::default_attributes()
                .with_title(format!("{title} — Connecting…"))
                .with_inner_size(SIZE)
                .with_position(LogicalPosition::new(60.0, 60.0)),
        );
        let window = Arc::new(event_loop.create_window(attrs)?);
        let spinner = Spinner::new(&window)
            .map_err(|e| log::info!("viewer: no spinner while connecting ({e:#})"))
            .ok();
        Ok(Connecting { window, spinner })
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    /// The spinner's next frame (drawn here: Linux, Windows).
    pub fn draw(&mut self) {
        if let Some(s) = &mut self.spinner {
            s.draw();
        }
    }

    /// Asks for the spinner's next frame.
    pub fn tick(&self) {
        self.window.request_redraw();
    }

    /// The window, without its spinner, for the session's view.
    pub fn into_window(mut self) -> Arc<Window> {
        drop(self.spinner.take());
        self.window
    }
}

#[cfg(target_os = "macos")]
use mac::Spinner;

#[cfg(not(target_os = "macos"))]
use drawn::Spinner;

#[cfg(target_os = "macos")]
mod mac {
    use anyhow::{Result, bail};
    use objc2::MainThreadMarker;
    use objc2::MainThreadOnly;
    use objc2::rc::Retained;
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSProgressIndicator, NSProgressIndicatorStyle, NSView,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    /// AppKit's spinning progress indicator, in the middle of the window.
    pub struct Spinner(Retained<NSProgressIndicator>);

    impl Spinner {
        pub fn new(window: &Window) -> Result<Spinner> {
            let Some(mtm) = MainThreadMarker::new() else {
                bail!("not on the main thread");
            };
            let RawWindowHandle::AppKit(h) = window.window_handle()?.as_raw() else {
                bail!("not an AppKit window");
            };
            // SAFETY: winit's content view, alive with the window, on the
            // main thread.
            let view: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
            let side = 32.0;
            let bounds = view.bounds();
            let frame = NSRect::new(
                NSPoint::new(
                    (bounds.size.width - side) / 2.0,
                    (bounds.size.height - side) / 2.0,
                ),
                NSSize::new(side, side),
            );
            let spinner =
                NSProgressIndicator::initWithFrame(NSProgressIndicator::alloc(mtm), frame);
            spinner.setStyle(NSProgressIndicatorStyle::Spinning);
            spinner.setIndeterminate(true);
            spinner.setDisplayedWhenStopped(false);
            spinner.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMaxXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin
                    | NSAutoresizingMaskOptions::ViewMaxYMargin,
            );
            view.addSubview(&spinner);
            // SAFETY: on the main thread; the sender may be none.
            unsafe { spinner.startAnimation(None) };
            Ok(Spinner(spinner))
        }

        pub fn draw(&mut self) {}
    }

    impl Drop for Spinner {
        fn drop(&mut self) {
            // Stopped and hidden, and left in its view, which frees it with
            // the window (as the session button: see `menu.rs`).
            // SAFETY: on the main thread, where the spinner is used.
            unsafe { self.0.stopAnimation(None) };
            self.0.setHidden(true);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod drawn {
    use std::num::NonZeroU32;
    use std::sync::Arc;
    use std::time::Instant;

    use anyhow::Result;
    use winit::window::Window;

    /// Dots around a circle, one bright, turning: drawn into the window
    /// (dropped before the session's picture draws into it).
    pub struct Spinner {
        window: Arc<Window>,
        surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
        started: Instant,
    }

    const DOTS: usize = 12;
    const BACKGROUND: u32 = 0x1e1e1e;

    impl Spinner {
        pub fn new(window: &Arc<Window>) -> Result<Spinner> {
            let context =
                softbuffer::Context::new(window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let surface = softbuffer::Surface::new(&context, window.clone())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(Spinner {
                window: window.clone(),
                surface,
                started: Instant::now(),
            })
        }

        pub fn draw(&mut self) {
            let size = self.window.inner_size();
            let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            else {
                return;
            };
            if self.surface.resize(w, h).is_err() {
                return;
            }
            let Ok(mut buf) = self.surface.buffer_mut() else {
                return;
            };
            buf.fill(BACKGROUND);
            let (w, h) = (f64::from(w.get()), f64::from(h.get()));
            let ring = w.min(h) / 14.0;
            let dot = (ring / 4.5).max(2.0);
            let turn = (self.started.elapsed().as_millis() / super::FRAME.as_millis()) as usize;
            for i in 0..DOTS {
                let angle = std::f64::consts::TAU * i as f64 / DOTS as f64;
                let (cx, cy) = (w / 2.0 + ring * angle.sin(), h / 2.0 - ring * angle.cos());
                // The bright dot, and a fading tail behind it.
                let behind = (turn + DOTS - i) % DOTS;
                let level = (230 - behind.min(8) * 22) as u32;
                let color = (level << 16) | (level << 8) | level;
                let (x0, x1) = (
                    (cx - dot).max(0.0) as usize,
                    (cx + dot).min(w - 1.0) as usize,
                );
                let (y0, y1) = (
                    (cy - dot).max(0.0) as usize,
                    (cy + dot).min(h - 1.0) as usize,
                );
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        let (dx, dy) = (x as f64 - cx, y as f64 - cy);
                        if dx * dx + dy * dy <= dot * dot
                            && let Some(px) = buf.get_mut(y * w as usize + x)
                        {
                            *px = color;
                        }
                    }
                }
            }
            let _ = buf.present();
        }
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::{SIZE, changed, read_png};
    use winit::dpi::LogicalSize;

    #[test]
    fn a_window_resized_while_connecting_is_told_from_one_that_was_not() {
        assert!(!changed(SIZE));
        // 960 at a scale of 1.35, in whole pixels.
        assert!(!changed(LogicalSize::new(1295.0 / 1.35, 810.0 / 1.35)));
        assert!(changed(LogicalSize::new(1728.0, 1084.0)), "maximized");
        assert!(changed(LogicalSize::new(960.0, 1084.0)), "tiled");
    }

    #[test]
    fn an_icon_is_read_with_and_without_alpha() {
        for (color, pixel, want) in [
            (png::ColorType::Rgba, vec![1, 2, 3, 4], [1, 2, 3, 4]),
            (png::ColorType::Rgb, vec![1, 2, 3], [1, 2, 3, 255]),
        ] {
            let mut file = Vec::new();
            let mut encoder = png::Encoder::new(&mut file, 2, 1);
            encoder.set_color(color);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&pixel.repeat(2)).unwrap();
            writer.finish().unwrap();
            let (rgba, w, h) = read_png(std::io::Cursor::new(file)).unwrap();
            assert_eq!((rgba, w, h), (want.repeat(2), 2, 1));
        }
        assert!(read_png(std::io::Cursor::new(b"not a PNG".to_vec())).is_err());
    }
}
