//! Control of a shared screen by the other device.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use remotesync_core::service::relay::Link;

use super::{News, Notify};
use crate::remote::wire::{ToHost, ToViewer};

/// Control of a shared screen: requested, granted or not, the input that
/// injects the viewer's pointer and keys, and where on the desktop.
pub(super) struct Controls {
    pub(super) requested: AtomicBool,
    pub(super) granted: AtomicBool,
    /// The shared screen, once picked (None: a window, or not yet).
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pub(super) screen: Mutex<Option<Screen>>,
    /// The input, opened at the first grant, and the shared screen in its
    /// coordinates.
    pub(super) desktop: Mutex<Option<(Box<dyn remotesync_input::Desktop>, crate::remote::Rect)>>,
    /// To the viewer.
    pub(super) link: Mutex<Option<Arc<Link>>>,
    pub(super) notify: Notify,
}

/// A shared screen, as the picker gave it: where it is on the desktop,
/// where the system says, and its size, in the input's coordinates
/// (pixels on Windows and Linux, points on macOS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub origin: Option<(i32, i32)>,
    pub size: (u32, u32),
}

/// The display among `displays` (the input's) that is `screen`: the one at
/// its origin, else the only one of its size, else the only one.
fn resolve(displays: &[remotesync_input::Bounds], screen: &Screen) -> Option<crate::remote::Rect> {
    let rect = |b: &remotesync_input::Bounds| crate::remote::Rect {
        x: b.x,
        y: b.y,
        width: u32::try_from(b.width).unwrap_or(0),
        height: u32::try_from(b.height).unwrap_or(0),
    };
    if let Some((x, y)) = screen.origin
        && let Some(d) = displays.iter().find(|d| d.x == x && d.y == y)
    {
        return Some(rect(d));
    }
    let sized: Vec<_> = displays
        .iter()
        .filter(|d| {
            u32::try_from(d.width).ok() == Some(screen.size.0)
                && u32::try_from(d.height).ok() == Some(screen.size.1)
        })
        .collect();
    match (sized.as_slice(), displays) {
        ([one], _) => Some(rect(one)),
        ([], [one]) => Some(rect(one)),
        _ => None,
    }
}

impl Controls {
    pub(super) fn tell(&self, msg: &ToViewer) {
        let link = self.link.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let (Some(link), Ok(bytes)) = (link, crate::remote::wire::frame(msg)) {
            let _ = link.send(&bytes);
        }
    }

    /// The sharer's answer to a request.
    pub(super) fn answer(&self, allow: bool) -> Result<()> {
        if !self.requested.swap(false, Ordering::Relaxed) {
            bail!("The other device has not asked for control");
        }
        if !allow {
            self.tell(&ToViewer::Control(false));
            return Ok(());
        }
        let opened = self.open();
        if let Err(e) = &opened {
            log::warn!("share: control: {e:#}");
            self.tell(&ToViewer::Control(false));
        }
        opened?;
        self.granted.store(true, Ordering::Relaxed);
        log::info!("share: control granted");
        self.tell(&ToViewer::Control(true));
        (self.notify)(News::Control(true));
        Ok(())
    }

    /// The input, opened once, and the shared screen in its coordinates.
    fn open(&self) -> Result<()> {
        let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
        if desktop.is_some() {
            return Ok(());
        }
        let screen = self
            .screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ok_or_else(|| anyhow!("Control requires sharing a whole screen"))?;
        let input = remotesync_input::open()?;
        let rect = resolve(&input.displays()?, &screen).ok_or_else(|| {
            anyhow!("The shared screen was not found among this computer's displays")
        })?;
        *desktop = Some((input, rect));
        Ok(())
    }

    /// Takes control back (the sharer, the viewer, or the share's end).
    pub(super) fn revoke(&self) {
        self.requested.store(false, Ordering::Relaxed);
        if self.granted.swap(false, Ordering::Relaxed) {
            if let Some((d, _)) = self
                .desktop
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                d.release_all();
            }
            log::info!("share: control taken back");
            self.tell(&ToViewer::Control(false));
            (self.notify)(News::Control(false));
        }
    }

    /// The viewer's input, where control is granted.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pub(super) fn input(&self, msg: ToHost) {
        if !self.granted.load(Ordering::Relaxed) {
            return;
        }
        if let Some((d, rect)) = self
            .desktop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            crate::remote::host::apply(d.as_ref(), *rect, msg);
        }
    }
}

pub(super) fn controls(notify: Notify) -> Arc<Controls> {
    Arc::new(Controls {
        requested: AtomicBool::new(false),
        granted: AtomicBool::new(false),
        screen: Mutex::new(None),
        desktop: Mutex::new(None),
        link: Mutex::new(None),
        notify,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[cfg(test)]
mod tests {
    use super::*;

    /// The shared screen is the display at its origin, else the only one
    /// of its size, else the only display; two alike without an origin are
    /// not guessed between.
    #[test]
    fn the_shared_screen_is_found_among_the_displays() {
        let d = |x, y, w, h| remotesync_input::Bounds {
            x,
            y,
            width: w,
            height: h,
        };
        let two = [d(0, 0, 1920, 1080), d(1920, 0, 2560, 1440)];
        let at = |origin, size| Screen { origin, size };
        let found = |displays: &[remotesync_input::Bounds], s| {
            resolve(displays, &s).map(|r| (r.x, r.width))
        };
        assert_eq!(found(&two, at(Some((1920, 0)), (1, 1))), Some((1920, 2560)));
        assert_eq!(found(&two, at(None, (1920, 1080))), Some((0, 1920)));
        assert_eq!(
            found(&[d(0, 0, 1440, 900)], at(None, (2880, 1800))),
            Some((0, 1440))
        );
        let alike = [d(0, 0, 1920, 1080), d(1920, 0, 1920, 1080)];
        assert_eq!(found(&alike, at(None, (1920, 1080))), None);
    }
}
