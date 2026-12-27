//! Framebuffers and the encoder's frames (DMA-BUFs) as EGL images.

use anyhow::{Context, Result, anyhow};
use drm::control::{Device as _, framebuffer};
use glow::HasContext;
use khronos_egl as egl;
use std::os::fd::AsRawFd;

use super::{Capture, Imported};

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

/// One plane of a DMA-BUF image.
#[derive(Clone, Copy)]
pub(super) struct PlaneDesc {
    pub(super) fd: i32,
    pub(super) offset: u32,
    pub(super) pitch: u32,
}

impl Capture {
    /// A framebuffer, imported through EGL with all its planes.
    pub(super) fn import(&mut self, fb: framebuffer::Handle) -> Result<Imported> {
        let info = self
            .card
            .get_planar_framebuffer(fb)
            .context("the framebuffer (root, or CAP_SYS_ADMIN, is needed)")?;
        let (w, h) = info.size();
        let modifier = info.modifier().map(u64::from).unwrap_or(MOD_INVALID);
        let mut fds = Vec::new();
        let mut planes = Vec::new();
        for ((buffer, offset), pitch) in info
            .buffers()
            .iter()
            .zip(info.offsets().iter())
            .zip(info.pitches().iter())
        {
            let Some(b) = buffer else { break };
            let fd = self
                .card
                .buffer_to_prime_fd(*b, drm::CLOEXEC)
                .context("exporting the framebuffer")?;
            planes.push(PlaneDesc {
                fd: fd.as_raw_fd(),
                offset: *offset,
                pitch: *pitch,
            });
            fds.push(fd);
        }
        let image = self.image((w, h), info.pixel_format() as u32, modifier, &planes)?;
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
        Ok(Imported {
            image,
            texture,
            _fds: fds,
            size: (w, h),
        })
    }

    /// An EGL image of a DMA-BUF.
    pub(super) fn image(
        &self,
        size: (u32, u32),
        format: u32,
        modifier: u64,
        planes: &[PlaneDesc],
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
