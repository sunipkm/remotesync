//! The window's size and the picture's place in it.

use winit::dpi::LogicalSize;
use winit::window::Window;

/// Where a picture of `size` is in a window of `window`, both in pixels: as
/// large as fits, its shape kept, in the middle (x, y, width, height).
pub fn picture_rect(size: (u32, u32), window: (u32, u32)) -> (f64, f64, f64, f64) {
    let (pw, ph) = (f64::from(size.0), f64::from(size.1));
    let (ww, wh) = (f64::from(window.0), f64::from(window.1));
    let scale = f64::min(ww / pw.max(1.0), wh / ph.max(1.0));
    let (w, h) = (pw * scale, ph * scale);
    ((ww - w) / 2.0, (wh - h) / 2.0, w, h)
}

/// Whether the window is maximized or fills the screen.
pub fn fills_screen(window: &Window) -> bool {
    window.fullscreen().is_some() || window.is_maximized()
}

/// Sizes the window for a picture of a new `size`. One that fills the screen
/// stays as it is: macOS would shrink its content, and Windows end its
/// maximized state.
pub(super) fn fit_to(window: &Window, size: (u32, u32)) {
    if !fills_screen(window) {
        let _ = window.request_inner_size(fit_window(window.current_monitor(), size));
    }
}

/// The window for a picture of `size`: at most 90% of the screen, the
/// picture's shape kept.
pub(super) fn fit_window(
    monitor: Option<winit::monitor::MonitorHandle>,
    size: (u32, u32),
) -> LogicalSize<f64> {
    let (w, h) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let fit = monitor
        .map(|m| {
            let s = m.size().to_logical::<f64>(m.scale_factor());
            f64::min(1.0, f64::min(s.width * 0.9 / w, s.height * 0.9 / h))
        })
        .unwrap_or(1.0);
    LogicalSize::new(w * fit, h * fit)
}
