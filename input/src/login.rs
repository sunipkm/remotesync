//! The Linux login screen's desktop, for RemoteSync's login-screen helper
//! (root, before anyone logs in; see `remotesync-desktop`'s
//! `console::login`): a virtual keyboard and an absolute pointer through
//! uinput, over the one display DRM shows, with the pointer where this put
//! it. Input only: nothing is captured here.

use std::collections::BTreeSet;
use std::fs::File;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rustix::ioctl::{Opcode, Updater};

use crate::uinput::Uinput;
use crate::{Access, Bounds, Capture, Desktop, Event, confine};

/// The login screen's display, and the virtual devices on it.
pub struct LoginScreen(Mutex<State>);

struct State {
    uinput: Uinput,
    display: Bounds,
    pointer: (i32, i32),
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

impl LoginScreen {
    /// Creates the virtual devices over the display DRM shows (the one at
    /// the top left, with several: an absolute pointer maps to one, see
    /// `uinput.rs`), with the pointer at its center.
    pub fn open() -> Result<LoginScreen> {
        let display = match drm_display() {
            Ok(d) => d,
            Err(e) => wake_display().with_context(|| format!("{e:#}"))?,
        };
        Self::over(display)
    }

    /// Over the display DRM shows lit, or [`LoginScreen::open_unplaced`]
    /// where none is: without waking one (an X11 session on NVIDIA's
    /// driver, which DRM shows unlit, takes its input through X).
    pub fn open_or_unplaced() -> Result<LoginScreen> {
        match drm_display() {
            Ok(d) => Self::over(d),
            Err(_) => Self::open_unplaced(),
        }
    }

    fn over(display: Bounds) -> Result<LoginScreen> {
        let mut uinput = Uinput::new(display)?;
        let pointer = (
            display.x + display.width / 2,
            display.y + display.height / 2,
        );
        uinput.place(pointer.0, pointer.1)?;
        Ok(LoginScreen(Mutex::new(State {
            uinput,
            display,
            pointer,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        })))
    }

    /// As [`LoginScreen::open`], over a display of a usual size where DRM
    /// shows none lit: for a caller that takes no input through it.
    pub fn open_unplaced() -> Result<LoginScreen> {
        let display = Bounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        Ok(LoginScreen(Mutex::new(State {
            uinput: Uinput::new(display)?,
            display,
            pointer: (960, 540),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Desktop for LoginScreen {
    fn bounds(&self) -> Result<Bounds> {
        Ok(self.state().display)
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        Ok(vec![self.state().display])
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        Ok(self.state().pointer)
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        let mut s = self.state();
        let (x, y) = s.display.clamp(x, y);
        s.uinput.place(x, y)?;
        s.pointer = (x, y);
        Ok(())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        let mut s = self.state();
        match *event {
            Event::Motion { dx, dy } => {
                let from = s.pointer;
                let to = confine(&[s.display], from, (from.0 + dx, from.1 + dy));
                s.uinput.place(to.0, to.1)?;
                s.pointer = to;
            }
            Event::Button { button, down } => {
                let code = crate::wayland::button_code(button);
                s.uinput.button(code, down)?;
                if down {
                    s.buttons.insert(code);
                } else {
                    s.buttons.remove(&code);
                }
            }
            Event::Wheel { dx, dy, .. } => s.uinput.wheel(dx, dy)?,
            Event::Key { usage, down } => {
                let Some(code) = crate::keymap::to_evdev(usage) else {
                    return Ok(s.pointer);
                };
                let code = u32::from(code);
                s.uinput.key(code, down)?;
                if down {
                    s.keys.insert(code);
                } else {
                    s.keys.remove(&code);
                }
            }
        }
        Ok(s.pointer)
    }

    fn release_all(&self) {
        let mut s = self.state();
        for k in std::mem::take(&mut s.keys) {
            let _ = s.uinput.key(k, false);
        }
        for b in std::mem::take(&mut s.buttons) {
            let _ = s.uinput.button(b, false);
        }
    }

    fn capture(&self, _sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        bail!("input is shared to the login screen, not from it")
    }

    fn access(&self) -> Access {
        Access {
            inject: true,
            capture: false,
        }
    }

    fn request_access(&self) {}
}

// ───────────────────────────── DRM ─────────────────────────────

/// `struct drm_mode_card_res` (include/uapi/drm/drm_mode.h).
#[repr(C)]
#[derive(Default)]
struct CardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

/// `struct drm_mode_modeinfo`.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

/// `struct drm_mode_crtc`.
#[repr(C)]
#[derive(Default)]
struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

/// `_IOWR('d', nr, size)`.
const fn iowr(nr: u64, size: usize) -> u64 {
    3 << 30 | (size as u64) << 16 | (b'd' as u64) << 8 | nr
}
const DRM_IOCTL_MODE_GETRESOURCES: Opcode = iowr(0xA0, std::mem::size_of::<CardRes>()) as Opcode;
const DRM_IOCTL_MODE_GETCRTC: Opcode = iowr(0xA1, std::mem::size_of::<Crtc>()) as Opcode;

/// `_IO('d', 0x1f)`.
const DRM_IOCTL_DROP_MASTER: Opcode = (b'd' as Opcode) << 8 | 0x1f;

/// Opens a card only to look at it. The kernel makes whoever opens one that
/// nobody controls (between a desktop and the login screen) its master, and
/// the next desktop could not use it: let go at once.
fn open_card(path: &std::path::Path) -> std::io::Result<File> {
    let card = File::open(path)?;
    // SAFETY: the request takes no argument. (An error: it wasn't the
    // master.)
    let _ = unsafe {
        rustix::ioctl::ioctl(&card, rustix::ioctl::NoArg::<DRM_IOCTL_DROP_MASTER>::new())
    };
    Ok(card)
}

fn ioctl<const REQ: Opcode, T>(f: &File, v: &mut T) -> Result<()> {
    // SAFETY: the request reads and writes a T.
    if let Err(e) = unsafe { rustix::ioctl::ioctl(f, Updater::<REQ, T>::new(v)) } {
        bail!("{}", std::io::Error::from(e));
    }
    Ok(())
}

/// The displays lit on `card`: each active CRTC's position and mode.
fn crtcs(card: &File) -> Result<Vec<Bounds>> {
    let mut res = CardRes::default();
    ioctl::<DRM_IOCTL_MODE_GETRESOURCES, _>(card, &mut res)?;
    let mut ids = vec![0u32; res.count_crtcs as usize];
    let mut res2 = CardRes {
        crtc_id_ptr: ids.as_mut_ptr() as u64,
        count_crtcs: res.count_crtcs,
        ..Default::default()
    };
    ioctl::<DRM_IOCTL_MODE_GETRESOURCES, _>(card, &mut res2)?;
    let mut out = Vec::new();
    for id in ids.into_iter().take(res2.count_crtcs as usize) {
        let mut c = Crtc {
            crtc_id: id,
            ..Default::default()
        };
        if ioctl::<DRM_IOCTL_MODE_GETCRTC, _>(card, &mut c).is_err() {
            continue;
        }
        if c.mode_valid != 0 && c.fb_id != 0 && c.mode.hdisplay > 0 && c.mode.vdisplay > 0 {
            out.push(Bounds {
                x: c.x as i32,
                y: c.y as i32,
                width: i32::from(c.mode.hdisplay),
                height: i32::from(c.mode.vdisplay),
            });
        }
    }
    Ok(out)
}

/// Evdev's left Shift.
const KEY_LEFTSHIFT: u32 = 42;

/// A display that power management turned off, lit again by a key: a
/// virtual keyboard taps Shift until DRM shows a lit display, for a few
/// seconds.
fn wake_display() -> Result<Bounds> {
    let d = tap_until_lit(std::time::Duration::from_secs(4))?.context(
        "no display became active after a key press: the display is off, or no monitor is connected",
    )?;
    log::info!("login screen: a key press lit the display");
    Ok(d)
}

/// Taps Shift until DRM shows a lit display, for `most`: a desktop that
/// blanked its screen lights a display only once someone is there, a new
/// one too.
pub(crate) fn tap_until_lit(most: std::time::Duration) -> Result<Option<Bounds>> {
    use std::time::{Duration, Instant};
    // The pointer's range is of no use here: only the keyboard is.
    let mut keyboard = Uinput::new(Bounds {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    })?;
    let until = Instant::now() + most;
    // The compositor takes a moment to find a new device.
    std::thread::sleep(Duration::from_millis(500));
    while Instant::now() < until {
        keyboard.key(KEY_LEFTSHIFT, true)?;
        keyboard.key(KEY_LEFTSHIFT, false)?;
        std::thread::sleep(Duration::from_millis(500));
        if let Ok(d) = drm_display() {
            return Ok(Some(d));
        }
    }
    Ok(None)
}

/// Keeps the login screen's display on while it is viewed: a login screen
/// turns it off after about 30 seconds without input.
pub struct KeepLit {
    keyboard: Uinput,
    pressed: std::time::Instant,
}

impl KeepLit {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(20);

    pub fn new() -> Result<KeepLit> {
        Ok(KeepLit {
            // Only its keys are used.
            keyboard: Uinput::new(Bounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            })?,
            pressed: std::time::Instant::now(),
        })
    }

    /// Taps Shift when it is time to, if `at_login`: to be called often.
    pub fn tick(&mut self, at_login: impl FnOnce() -> bool) -> Result<()> {
        if self.pressed.elapsed() < Self::EVERY {
            return Ok(());
        }
        self.pressed = std::time::Instant::now();
        if at_login() {
            self.keyboard.key(KEY_LEFTSHIFT, true)?;
            self.keyboard.key(KEY_LEFTSHIFT, false)?;
        }
        Ok(())
    }
}

/// Has a display on: the one that is, one that a key wakes, or, where no
/// monitor is seen (many leave their port as they sleep), a stand-in.
/// `look` has the desktop look at the outputs, if it can be told to.
pub fn light_display(look: &dyn Fn()) -> Result<Bounds> {
    if let Ok(d) = drm_display() {
        return Ok(d);
    }
    if crate::standin::any_connected()
        && let Ok(d) = wake_display()
    {
        return Ok(d);
    }
    crate::standin::make(look)
}

/// The display the login screen is on: of the lit ones on every card, the
/// one at the top left.
pub fn drm_display() -> Result<Bounds> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/dev/dri").context("reading /dev/dri")? {
        let path = entry?.path();
        let is_card = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("card"));
        if !is_card {
            continue;
        }
        let Ok(card) = open_card(&path) else {
            continue;
        };
        if let Ok(c) = crtcs(&card) {
            found.extend(c);
        }
    }
    found
        .into_iter()
        .min_by_key(|b| (b.y, b.x))
        .context("no active display (DRM shows no active CRTC)")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's sizes and request numbers for these structures.
    #[test]
    fn drm_structures_match_the_kernel() {
        assert_eq!(std::mem::size_of::<CardRes>(), 64);
        assert_eq!(std::mem::size_of::<ModeInfo>(), 68);
        assert_eq!(std::mem::size_of::<Crtc>(), 104);
        assert_eq!(DRM_IOCTL_MODE_GETRESOURCES, 0xC040_64A0);
        assert_eq!(DRM_IOCTL_MODE_GETCRTC, 0xC068_64A1);
    }
}
