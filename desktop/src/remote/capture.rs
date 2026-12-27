//! The screen, on X11: one monitor's pixels through MIT-SHM (a shared
//! memory segment the X server writes into, so a frame isn't copied over
//! the socket), with the cursor drawn in from XFixes.

use std::num::NonZeroUsize;

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use super::wire::Monitor;
use super::{Cursor, Rect, draw_cursor, pick};

/// A display for capture, made if the computer has none turned on: never
/// needed here (X has a screen while it runs). A display that is asleep
/// shows nothing until input wakes it: it is woken, as input would (a login
/// screen turns its display off after a minute).
pub fn ensure_display(_size: (u32, u32)) -> Result<Option<Box<dyn std::any::Any + Send>>> {
    // Without X (KMS capture, from the login-screen helper), a key tap
    // through its virtual keyboard wakes the display, as a person would.
    let woken = if std::env::var_os("DISPLAY").is_none() {
        wake_by_key()
    } else {
        wake()
    };
    if let Err(e) = woken {
        log::info!("desktop: the display was not woken: {e:#}");
    }
    Ok(None)
}

/// Has the X server look at what is connected to its outputs, now.
pub fn look_at_outputs() -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
    let root = conn.setup().roots.get(screen).context("no such X screen")?;
    conn.randr_get_screen_resources(root.root)?.reply()?;
    Ok(())
}

/// Whether X has a monitor, or gets one within `most`. (Unknown: it has.)
pub fn has_monitor(most: std::time::Duration) -> bool {
    let until = std::time::Instant::now() + most;
    let look = || -> Result<bool> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots.get(screen).context("no such X screen")?;
        let reply = conn.randr_get_monitors(root.root, true)?.reply()?;
        Ok(!reply.monitors.is_empty())
    };
    while !look().unwrap_or(true) {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    true
}

/// Taps Shift through a virtual keyboard (uinput), and lets the compositor
/// turn the display on.
fn wake_by_key() -> Result<()> {
    use remotesync_input::Desktop as _;
    let keyboard = remotesync_input::login::LoginScreen::open()?;
    // Left Shift (a USB HID usage): does nothing by itself.
    for down in [true, false] {
        keyboard.inject(&remotesync_input::Event::Key { usage: 0xE1, down })?;
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    Ok(())
}

/// Resets the idle time (what the desktop blanks the screen by) and turns
/// the monitors on.
fn wake() -> Result<()> {
    use x11rb::protocol::dpms::{ConnectionExt as _, DPMSMode};
    use x11rb::protocol::xproto::ScreenSaver;
    let (conn, _) = x11rb::connect(None).context("connecting to the X server")?;
    conn.force_screen_saver(ScreenSaver::RESET)?.check()?;
    let capable = conn.dpms_capable()?.reply().is_ok_and(|c| c.capable);
    if capable && conn.dpms_info()?.reply()?.power_level != DPMSMode::ON {
        conn.dpms_force_level(DPMSMode::ON)?.check()?;
        log::info!("desktop: woke the display");
    }
    Ok(())
}

/// A captured picture: BGRx, 4 bytes a pixel, rows top to bottom, no
/// padding.
pub type Picture = Vec<u8>;

/// One monitor, captured.
pub struct Capture {
    conn: RustConnection,
    root: Window,
    rect: Rect,
    /// Which monitor, in `list`.
    index: usize,
    list: Vec<Monitor>,
    seg: shm::Seg,
    map: Map,
    /// Pictures taken: the monitor is looked up again every second.
    grabs: u32,
}

impl Capture {
    /// Monitor `index` of `$DISPLAY` (see [`Capture::monitors`]), or the
    /// primary (else the first).
    pub fn open(index: Option<usize>, _fps: u32) -> Result<Capture> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let root = conn.setup().roots.get(screen).context("no such X screen")?;
        let (root, depth) = (root.root, root.root_depth);
        if depth != 24 && depth != 32 {
            bail!("the screen has a color depth of {depth} bits (24 or 32 required)");
        }
        let shm = conn
            .shm_query_version()
            .context("no MIT-SHM")?
            .reply()
            .context("no MIT-SHM")?;
        if (shm.major_version, shm.minor_version) < (1, 2) {
            bail!(
                "MIT-SHM {}.{} (1.2 required)",
                shm.major_version,
                shm.minor_version
            );
        }
        conn.xfixes_query_version(4, 0)?
            .reply()
            .context("no XFixes")?;
        let all = monitors(&conn, root)?;
        let index = pick(&all, index)?;
        let rect = all.get(index).map(|(_, r)| *r).context("no such monitor")?;
        let list = all.into_iter().map(|(m, _)| m).collect();
        let len = NonZeroUsize::new(rect.width as usize * rect.height as usize * 4)
            .context("an empty monitor")?;
        let fd = rustix::fs::memfd_create("remotesync-screen", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, len.get() as u64)?;
        let map = Map::new(&fd, len)?;
        let seg = conn.generate_id()?;
        // Not read-only: the server writes the pictures into it.
        conn.shm_attach_fd(seg, fd, false)?.check()?;
        Ok(Capture {
            conn,
            root,
            rect,
            index,
            list,
            seg,
            map,
            grabs: 0,
        })
    }

    /// The monitor's place on the root window.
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

    /// The monitor now, with the cursor.
    pub fn grab(&mut self) -> Result<Picture> {
        let r = self.rect;
        // A larger resolution would still let the old rectangle be taken:
        // a change ends capture (the session starts it again at the new
        // size). A smaller one makes GetImage fail, which ends it too.
        self.grabs = self.grabs.wrapping_add(1);
        if self.grabs.is_multiple_of(30) {
            let now = monitors(&self.conn, self.root)?;
            match now.get(self.index) {
                Some((_, rect)) if *rect == r => {}
                Some((_, rect)) => bail!("the monitor changed to {}×{}", rect.width, rect.height),
                None => bail!("the monitor is gone"),
            }
        }
        let image = self
            .conn
            .shm_get_image(
                self.root,
                i16::try_from(r.x)?,
                i16::try_from(r.y)?,
                u16::try_from(r.width)?,
                u16::try_from(r.height)?,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.seg,
                0,
            )?
            .reply()?;
        let _ = image;
        let mut out = self.map.bytes().to_vec();
        if let Ok(cursor) = self.conn.xfixes_get_cursor_image()?.reply() {
            draw_cursor(
                &mut out,
                r,
                Cursor {
                    x: i32::from(cursor.x) - i32::from(cursor.xhot),
                    y: i32::from(cursor.y) - i32::from(cursor.yhot),
                    width: u32::from(cursor.width),
                    height: u32::from(cursor.height),
                    argb: &cursor.cursor_image,
                },
            );
        }
        Ok(out)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.conn.shm_detach(self.seg);
        let _ = self.conn.flush();
    }
}

/// The primary monitor's size (the first's, if none is): the viewer's.
#[cfg(feature = "viewer")]
pub fn primary_size() -> Option<(u32, u32)> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let all = monitors(&conn, conn.setup().roots.get(screen)?.root).ok()?;
    let (_, r) = all.get(pick(&all, None).ok()?)?;
    Some((r.width, r.height))
}

/// The active monitors (RandR 1.5), each with its place on the root
/// window; the whole screen as one if RandR lists none.
fn monitors(conn: &RustConnection, root: Window) -> Result<Vec<(Monitor, Rect)>> {
    let listed = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.monitors)
        .unwrap_or_default();
    let mut out = Vec::new();
    for m in listed {
        let name = conn
            .get_atom_name(m.name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_default();
        let rect = Rect {
            x: i32::from(m.x),
            y: i32::from(m.y),
            width: u32::from(m.width),
            height: u32::from(m.height),
        };
        out.push((
            Monitor {
                name,
                width: rect.width,
                height: rect.height,
                primary: m.primary,
            },
            rect,
        ));
    }
    if out.is_empty() {
        let screen = conn.setup().roots.first().context("no X screen")?;
        let rect = Rect {
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
        };
        out.push((
            Monitor {
                name: "screen".into(),
                width: rect.width,
                height: rect.height,
                primary: true,
            },
            rect,
        ));
    }
    Ok(out)
}

/// A shared memory mapping of the segment, read-only here.
struct Map {
    ptr: std::ptr::NonNull<std::ffi::c_void>,
    len: NonZeroUsize,
}

// The mapping is only read, through `&self`, while the X server writes it
// between reads (each grab waits for the server's reply first).
unsafe impl Send for Map {}

impl Map {
    fn new(fd: &rustix::fd::OwnedFd, len: NonZeroUsize) -> Result<Map> {
        // SAFETY: a fresh shared mapping of a memfd this process made and
        // sized; nothing else in the process maps it.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len.get(),
                rustix::mm::ProtFlags::READ,
                rustix::mm::MapFlags::SHARED,
                fd,
                0,
            )?
        };
        let ptr = std::ptr::NonNull::new(ptr).context("mmap gave no address")?;
        Ok(Map { ptr, len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` readable bytes until drop; the X server
        // has finished writing them when the image's reply arrived.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().cast::<u8>(), self.len.get()) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly what `new` mapped, once.
        let _ = unsafe { rustix::mm::munmap(self.ptr.as_ptr(), self.len.get()) };
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;

    /// `$DISPLAY`'s primary monitor, grabbed twice.
    #[test]
    #[ignore]
    fn the_primary_monitor_is_grabbed() {
        let mut c = Capture::open(None, 30).unwrap();
        let r = c.rect();
        let started = std::time::Instant::now();
        c.grab().unwrap();
        let px = c.grab().unwrap();
        println!("{r:?}: {} bytes, {:?} for two", px.len(), started.elapsed());
        assert_eq!(px.len(), r.width as usize * r.height as usize * 4);
        assert!(px.iter().any(|&b| b != 0), "not all black");
    }
}
