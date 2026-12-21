//! The screen, on X11: one monitor's pixels through MIT-SHM (a shared
//! memory segment the X server writes into, so a frame isn't copied over
//! the socket), with the cursor drawn in from XFixes.

use std::num::NonZeroUsize;

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

/// A rectangle of the root window, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One monitor, captured.
pub struct Capture {
    conn: RustConnection,
    root: Window,
    rect: Rect,
    seg: shm::Seg,
    map: Map,
}

impl Capture {
    /// The primary monitor (else the first, else the whole screen) of
    /// `$DISPLAY`.
    pub fn open() -> Result<Capture> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let root = conn.setup().roots.get(screen).context("no such X screen")?;
        let (root, depth) = (root.root, root.root_depth);
        if depth != 24 && depth != 32 {
            bail!("the screen has {depth}-bit colour (24 or 32 needed)");
        }
        let shm = conn
            .shm_query_version()
            .context("no MIT-SHM")?
            .reply()
            .context("no MIT-SHM")?;
        if (shm.major_version, shm.minor_version) < (1, 2) {
            bail!(
                "MIT-SHM {}.{} (1.2 needed)",
                shm.major_version,
                shm.minor_version
            );
        }
        conn.xfixes_query_version(4, 0)?
            .reply()
            .context("no XFixes")?;
        let rect = primary_monitor(&conn, root)?;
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
            seg,
            map,
        })
    }

    /// The monitor's place on the root window.
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// The monitor now, with the cursor, into `out` as BGRx (4 bytes a
    /// pixel, rows top to bottom, no padding).
    pub fn grab(&self, out: &mut Vec<u8>) -> Result<()> {
        let r = self.rect;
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
        out.clear();
        out.extend_from_slice(self.map.bytes());
        if let Ok(cursor) = self.conn.xfixes_get_cursor_image()?.reply() {
            draw_cursor(
                out,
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
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.conn.shm_detach(self.seg);
        let _ = self.conn.flush();
    }
}

/// The primary monitor's rectangle (RandR 1.5), else the first monitor's,
/// else the screen's.
fn primary_monitor(conn: &RustConnection, root: Window) -> Result<Rect> {
    let monitors = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.monitors)
        .unwrap_or_default();
    let pick = monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first());
    if let Some(m) = pick {
        return Ok(Rect {
            x: i32::from(m.x),
            y: i32::from(m.y),
            width: u32::from(m.width),
            height: u32::from(m.height),
        });
    }
    let screen = conn.setup().roots.first().context("no X screen")?;
    Ok(Rect {
        x: 0,
        y: 0,
        width: u32::from(screen.width_in_pixels),
        height: u32::from(screen.height_in_pixels),
    })
}

/// The cursor's picture, where it is on the root window.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Premultiplied ARGB, one value a pixel, rows top to bottom.
    pub argb: &'a [u32],
}

/// Draws the cursor over a BGRx picture of `rect`.
pub fn draw_cursor(bgrx: &mut [u8], rect: Rect, c: Cursor) {
    let stride = rect.width as usize * 4;
    for (row, line) in c.argb.chunks(c.width.max(1) as usize).enumerate() {
        let y = c.y + row as i32 - rect.y;
        if y < 0 || y >= rect.height as i32 || row >= c.height as usize {
            continue;
        }
        for (col, &px) in line.iter().enumerate() {
            let x = c.x + col as i32 - rect.x;
            if x < 0 || x >= rect.width as i32 {
                continue;
            }
            let a = px >> 24;
            if a == 0 {
                continue;
            }
            let at = y as usize * stride + x as usize * 4;
            let Some(dst) = bgrx.get_mut(at..at + 3) else {
                continue;
            };
            // Premultiplied: source + destination × (1 − alpha).
            for (i, d) in dst.iter_mut().enumerate() {
                let s = (px >> (8 * i as u32)) & 0xFF;
                *d = (s + u32::from(*d) * (255 - a) / 255).min(255) as u8;
            }
        }
    }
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
mod tests {
    use super::*;

    #[test]
    fn the_cursor_is_blended_where_it_is() {
        let rect = Rect {
            x: 100,
            y: 50,
            width: 4,
            height: 3,
        };
        let mut px = vec![0x40u8; 4 * 4 * 3];
        // A 2×2 cursor at (101, 51): opaque red, transparent, half-white,
        // and one off the picture's right edge.
        let argb = [0xFFFF0000, 0x00000000, 0x80808080, 0xFF00FF00];
        draw_cursor(
            &mut px,
            rect,
            Cursor {
                x: 103,
                y: 51,
                width: 2,
                height: 2,
                argb: &argb,
            },
        );
        let at = |x: usize, y: usize| &px[(y * 4 + x) * 4..(y * 4 + x) * 4 + 3];
        assert_eq!(at(3, 1), &[0x00, 0x00, 0xFF], "opaque red, as BGR");
        assert_eq!(at(3, 2), &[0x9F, 0x9F, 0x9F], "half white over grey");
        assert_eq!(at(0, 0), &[0x40, 0x40, 0x40], "untouched");
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;

    /// `$DISPLAY`'s primary monitor, grabbed twice.
    #[test]
    #[ignore]
    fn the_primary_monitor_is_grabbed() {
        let c = Capture::open().unwrap();
        let r = c.rect();
        let mut px = Vec::new();
        let started = std::time::Instant::now();
        c.grab(&mut px).unwrap();
        c.grab(&mut px).unwrap();
        println!("{r:?}: {} bytes, {:?} for two", px.len(), started.elapsed());
        assert_eq!(px.len(), r.width as usize * r.height as usize * 4);
        assert!(px.iter().any(|&b| b != 0), "not all black");
    }
}
