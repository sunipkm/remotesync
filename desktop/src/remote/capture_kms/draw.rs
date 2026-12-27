//! The screen and the cursor, drawn into the encoder's frames or a picture
//! that is read back.

use crate::remote::capture::Picture;
use crate::remote::encode::Encoder;
use anyhow::{Context, Result, anyhow, bail};
use drm::control::framebuffer;
use glow::HasContext;
use khronos_egl as egl;

use super::Capture;
use super::import::{GL_TEXTURE_EXTERNAL_OES, PlaneDesc};

const fn fourcc(c: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*c)
}

pub(super) struct Programs {
    /// The screen into luma, chroma (NV12), or BGRx.
    pub(super) y: glow::Program,
    pub(super) uv: glow::Program,
    pub(super) bgrx: glow::Program,
}

const VERTEX: &str = "#version 300 es
uniform vec4 rect;
out vec2 uv;
void main() {
    vec2 p = vec2(gl_VertexID & 1, (gl_VertexID >> 1) & 1);
    uv = p;
    vec2 at = mix(rect.xy, rect.zw, p);
    gl_Position = vec4(at * 2.0 - 1.0, 0.0, 1.0);
}";

/// BT.709, limited range (what the encoders say they send).
pub(super) const FRAGMENT_Y: &str = "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
in vec2 uv;
uniform samplerExternalOES t;
uniform float premultiplied;
out vec4 c;
void main() {
    vec4 s = texture(t, uv);
    float a = mix(1.0, s.a, premultiplied);
    c = vec4(0.0625 * a + dot(s.rgb, vec3(0.1826, 0.6142, 0.0620)), 0.0, 0.0, a);
}";

pub(super) const FRAGMENT_UV: &str = "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
in vec2 uv;
uniform samplerExternalOES t;
uniform float premultiplied;
out vec4 c;
void main() {
    vec4 s = texture(t, uv);
    float a = mix(1.0, s.a, premultiplied);
    c = vec4(0.5 * a + dot(s.rgb, vec3(-0.1006, -0.3386, 0.4392)),
             0.5 * a + dot(s.rgb, vec3(0.4392, -0.3989, -0.0403)), 0.0, a);
}";

pub(super) const FRAGMENT_BGRX: &str = "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
in vec2 uv;
uniform samplerExternalOES t;
uniform float premultiplied;
out vec4 c;
void main() {
    vec4 s = texture(t, uv);
    float a = mix(1.0, s.a, premultiplied);
    c = vec4(s.b, s.g, s.r, a);
}";

impl Capture {
    /// The screen (and cursor) into one of the VA encoder's NV12 frames.
    pub(super) fn draw_nv12(
        &mut self,
        enc: &Encoder,
        fb: framebuffer::Handle,
        cursor: Option<(framebuffer::Handle, (i32, i32, u32, u32))>,
    ) -> Result<()> {
        let modifier = enc.gpu.as_ref().map(|g| g.modifier).unwrap_or(0);
        let frame = enc.frame()?;
        let meta = frame
            .meta::<gstreamer_video::VideoMeta>()
            .context("the encoder's frame has no layout")?;
        let (offsets, strides) = (meta.offset().to_vec(), meta.stride().to_vec());
        let memory = frame.peek_memory(0);
        let dmabuf = memory
            .downcast_memory_ref::<gstreamer_allocators::DmaBufMemory>()
            .context("the encoder's frame is not a DMA-BUF")?;
        let fd = dmabuf.fd();
        let (w, h) = self.out;
        let plane = |i: usize| PlaneDesc {
            fd,
            offset: offsets.get(i).copied().unwrap_or(0) as u32,
            pitch: strides.get(i).copied().unwrap_or(0) as u32,
        };
        let luma = self.image((w, h), fourcc(b"R8  "), modifier, &[plane(0)])?;
        let chroma = self.image((w / 2, h / 2), fourcc(b"GR88"), modifier, &[plane(1)])?;
        let passes = [
            (&luma, self.programs.y, (w, h)),
            (&chroma, self.programs.uv, (w / 2, h / 2)),
        ];
        let mut drawn = Ok(());
        for (image, program, size) in passes {
            if let Err(e) = self.pass(image, program, size, fb, cursor) {
                drawn = Err(e);
                break;
            }
        }
        // SAFETY: done drawing before the encoder reads the frame.
        unsafe { self.gl.finish() };
        let _ = self.egl.destroy_image(self.display, luma);
        let _ = self.egl.destroy_image(self.display, chroma);
        drawn?;
        enc.push_frame(frame)
    }

    /// One pass of the screen (and cursor) into `target`, of `size`.
    fn pass(
        &self,
        target: &egl::Image,
        program: glow::Program,
        size: (u32, u32),
        fb: framebuffer::Handle,
        cursor: Option<(framebuffer::Handle, (i32, i32, u32, u32))>,
    ) -> Result<()> {
        // SAFETY: GL calls on the current context; the target texture and
        // framebuffer are made and deleted here, the image outlives them.
        unsafe {
            let gl = &self.gl;
            let texture = gl.create_texture().map_err(|e| anyhow!("GL: {e}"))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.image_target)(glow::TEXTURE_2D, target.as_ptr());
            let fbo = gl.create_framebuffer().map_err(|e| anyhow!("GL: {e}"))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let complete =
                gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            if complete {
                gl.viewport(0, 0, size.0 as i32, size.1 as i32);
                self.draw(program, fb, cursor);
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.delete_framebuffer(fbo);
            gl.delete_texture(texture);
            if !complete {
                bail!("the encoder's frame cannot be drawn into");
            }
        }
        Ok(())
    }

    /// The screen, then the cursor over it, with `program`, into the bound
    /// framebuffer.
    ///
    /// # Safety
    /// GL's context is current, and a framebuffer is bound.
    unsafe fn draw(
        &self,
        program: glow::Program,
        fb: framebuffer::Handle,
        cursor: Option<(framebuffer::Handle, (i32, i32, u32, u32))>,
    ) {
        let gl = &self.gl;
        // SAFETY: as the caller promises.
        unsafe {
            gl.use_program(Some(program));
            gl.bind_vertex_array(Some(self.vao));
            let rect = gl.get_uniform_location(program, "rect");
            let premultiplied = gl.get_uniform_location(program, "premultiplied");
            gl.disable(glow::BLEND);
            if let Some(screen) = self.frames.get(&fb) {
                gl.uniform_4_f32(rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
                gl.uniform_1_f32(premultiplied.as_ref(), 0.0);
                gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(screen.texture));
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            if let Some((cfb, (x, y, cw, ch))) = cursor
                && let Some(c) = self.cursors.get(&cfb)
            {
                let (mw, mh) = self.size();
                let (mw, mh) = (mw.max(1) as f32, mh.max(1) as f32);
                // The plane's size, else its framebuffer's.
                let (cw, ch) = if cw > 0 && ch > 0 { (cw, ch) } else { c.size };
                let (x0, y0) = (x as f32 / mw, y as f32 / mh);
                let (x1, y1) = (x0 + cw as f32 / mw, y0 + ch as f32 / mh);
                gl.enable(glow::BLEND);
                // Cursor planes hold premultiplied ARGB.
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                gl.uniform_4_f32(rect.as_ref(), x0, y0, x1, y1);
                gl.uniform_1_f32(premultiplied.as_ref(), 1.0);
                gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(c.texture));
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                gl.disable(glow::BLEND);
            }
        }
    }

    /// The screen (and cursor) as a BGRx picture of the output's size.
    pub(super) fn draw_bgrx(
        &mut self,
        fb: framebuffer::Handle,
        cursor: Option<(framebuffer::Handle, (i32, i32, u32, u32))>,
    ) -> Result<Picture> {
        let (w, h) = self.out;
        // SAFETY: GL calls on the current context; the texture and
        // framebuffer are kept for the next pictures.
        unsafe {
            let gl = &self.gl;
            let (fbo, _) = match self.readback {
                Some(r) => r,
                None => {
                    let t = gl.create_texture().map_err(|e| anyhow!("GL: {e}"))?;
                    gl.bind_texture(glow::TEXTURE_2D, Some(t));
                    gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, w as i32, h as i32);
                    let f = gl.create_framebuffer().map_err(|e| anyhow!("GL: {e}"))?;
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
                    gl.framebuffer_texture_2d(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::TEXTURE_2D,
                        Some(t),
                        0,
                    );
                    self.readback = Some((f, t));
                    (f, t)
                }
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.viewport(0, 0, w as i32, h as i32);
            self.draw(self.programs.bgrx, fb, cursor);
            let mut picture = vec![0u8; w as usize * h as usize * 4];
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut picture)),
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            Ok(picture)
        }
    }
}

/// A program of [`VERTEX`] and `fragment`.
///
/// # Safety
/// GL's context is current.
pub(super) unsafe fn program(gl: &glow::Context, fragment: &str) -> Result<glow::Program> {
    // SAFETY: as the caller promises.
    unsafe {
        let program = gl.create_program().map_err(|e| anyhow!("GL: {e}"))?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl.create_shader(kind).map_err(|e| anyhow!("GL: {e}"))?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                bail!("a shader: {}", gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            bail!("a program: {}", gl.get_program_info_log(program));
        }
        Ok(program)
    }
}
