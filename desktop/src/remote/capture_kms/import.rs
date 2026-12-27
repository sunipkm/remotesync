//! Framebuffers and the encoder's frames (DMA-BUFs) as EGL images.

use anyhow::{Context, Result, anyhow};
use drm::buffer::DrmFourcc;
use drm::control::Device as _;
use glow::HasContext;
use khronos_egl as egl;
use std::os::fd::AsRawFd;

use super::{Capture, Imported, Layer};

const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: usize = 0x3271;
const PLANE_FD: [usize; 4] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_OFFSET: [usize; 4] = [0x3273, 0x3276, 0x3279, 0x3441];
const PLANE_PITCH: [usize; 4] = [0x3274, 0x3277, 0x327A, 0x3442];
const PLANE_MOD_LO: [usize; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MOD_HI: [usize; 4] = [0x3444, 0x3446, 0x3448, 0x344A];
pub(super) const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
/// DRM's "no modifier given" (implicit layout).
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

// EGL_EXT_image_dma_buf_import's hints for YUV.
const YUV_COLOR_SPACE_HINT: usize = 0x327B;
const SAMPLE_RANGE_HINT: usize = 0x327C;
const REC601: usize = 0x327F;
const FULL_RANGE: usize = 0x3282;
const NARROW_RANGE: usize = 0x3283;

/// Whether a format's colors need the hints (a video's).
fn is_yuv(format: u32) -> bool {
    use DrmFourcc::*;
    [
        Nv12, Nv21, Nv16, Nv61, P010, P012, P016, Yuv420, Yvu420, Yuyv, Yvyu, Uyvy, Vyuy,
    ]
    .iter()
    .any(|f| *f as u32 == format)
}

/// A framebuffer: its memory and its layout. (DRM gives the ID of one that
/// is gone to the next.)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    /// The first DMA-BUF's inode, which stays its own while it is open.
    memory: u64,
    size: (u32, u32),
    format: u32,
    modifier: u64,
    planes: Vec<(u32, u32)>,
    /// The encoding and whether it uses the full range, for YUV.
    colors: Option<(u64, bool)>,
}

/// One plane of a DMA-BUF image.
#[derive(Clone, Copy)]
pub(super) struct PlaneDesc {
    pub(super) fd: i32,
    pub(super) offset: u32,
    pub(super) pitch: u32,
}

impl Capture {
    /// A plane's framebuffer, imported through EGL with all its planes, or
    /// as it was imported before.
    pub(super) fn imported(&mut self, layer: &Layer) -> Result<Key> {
        let info = self
            .card
            .get_planar_framebuffer(layer.fb)
            .context("the framebuffer (root, or CAP_SYS_ADMIN, is needed)")?;
        let buffers = info.buffers();
        let mut fds = Vec::new();
        let mut planes = Vec::new();
        let mut exported = Ok(());
        for ((buffer, offset), pitch) in buffers.iter().zip(info.offsets()).zip(info.pitches()) {
            let Some(b) = buffer else { break };
            match self.card.buffer_to_prime_fd(*b, drm::CLOEXEC) {
                Ok(fd) => {
                    planes.push(PlaneDesc {
                        fd: fd.as_raw_fd(),
                        offset,
                        pitch,
                    });
                    fds.push(fd);
                }
                Err(e) => {
                    exported = Err(e).context("exporting the framebuffer");
                    break;
                }
            }
        }
        // The file descriptors keep the memory; the handles would, too, for
        // as long as the card is open. (Planes may share one.)
        let mut handles: Vec<_> = buffers.into_iter().flatten().collect();
        handles.sort_by_key(|h| u32::from(*h));
        handles.dedup();
        for h in handles {
            let _ = self.card.close_buffer(h);
        }
        exported?;
        let first = fds.first().context("a framebuffer without memory")?;
        let format = info.pixel_format() as u32;
        let key = Key {
            memory: rustix::fs::fstat(first).context("the framebuffer")?.st_ino,
            size: info.size(),
            format,
            modifier: info.modifier().map(u64::from).unwrap_or(MOD_INVALID),
            planes: planes.iter().map(|p| (p.offset, p.pitch)).collect(),
            colors: is_yuv(format).then_some((layer.encoding, layer.full_range)),
        };
        let drawn = self.grabs;
        if let Some(i) = self.images.get_mut(&key) {
            i.drawn = drawn;
            return Ok(key);
        }
        let image = self.image(key.size, format, key.modifier, &planes, key.colors)?;
        // SAFETY: GL calls on the current context; the image lives as long
        // as the texture (both kept in `Imported`).
        let texture = unsafe {
            let t = self.gl.create_texture().map_err(|e| anyhow!("GL: {e}"))?;
            self.gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(t));
            (self.image_target)(GL_TEXTURE_EXTERNAL_OES, image.as_ptr());
            self.gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            t
        };
        let imported = Imported {
            image,
            texture,
            _fds: fds,
            size: key.size,
            drawn,
        };
        self.images.insert(key.clone(), imported);
        Ok(key)
    }

    /// An EGL image of a DMA-BUF.
    pub(super) fn image(
        &self,
        size: (u32, u32),
        format: u32,
        modifier: u64,
        planes: &[PlaneDesc],
        colors: Option<(u64, bool)>,
    ) -> Result<egl::Image> {
        let mut a: Vec<usize> = vec![
            egl::WIDTH as usize,
            size.0 as usize,
            egl::HEIGHT as usize,
            size.1 as usize,
            EGL_LINUX_DRM_FOURCC_EXT,
            format as usize,
        ];
        for (i, p) in planes.iter().enumerate().take(4) {
            let at = |k: &[usize; 4]| k.get(i).copied().unwrap_or(0);
            a.extend([
                at(&PLANE_FD),
                p.fd as usize,
                at(&PLANE_OFFSET),
                p.offset as usize,
                at(&PLANE_PITCH),
                p.pitch as usize,
            ]);
            if modifier != MOD_INVALID {
                a.extend([
                    at(&PLANE_MOD_LO),
                    (modifier & 0xffff_ffff) as usize,
                    at(&PLANE_MOD_HI),
                    (modifier >> 32) as usize,
                ]);
            }
        }
        if let Some((encoding, full)) = colors {
            // DRM's encodings in EGL's order: BT.601, BT.709, BT.2020.
            a.extend([
                YUV_COLOR_SPACE_HINT,
                REC601 + encoding.min(2) as usize,
                SAMPLE_RANGE_HINT,
                if full { FULL_RANGE } else { NARROW_RANGE },
            ]);
        }
        a.push(egl::NONE as usize);
        // SAFETY: EGL_EXT_image_dma_buf_import takes no context or client
        // buffer; the attributes are as it specifies.
        let (no_context, no_buffer) = unsafe {
            (
                egl::Context::from_ptr(egl::NO_CONTEXT),
                egl::ClientBuffer::from_ptr(std::ptr::null_mut()),
            )
        };
        self.egl
            .create_image(
                self.display,
                no_context,
                EGL_LINUX_DMA_BUF_EXT,
                no_buffer,
                &a,
            )
            .map_err(|e| anyhow!("importing a DMA-BUF into EGL: {e}"))
    }
}
