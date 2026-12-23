//! The screen through KMS, on Linux, where X11 can't capture it: Wayland
//! desktops and login screens. As root (the login-screen helper), one
//! monitor's scanout framebuffer is read from DRM as DMA-BUFs, imported
//! through EGL with all its planes (GPUs keep it tiled and compressed:
//! AMD's DCC, Intel's CCS), and drawn with the cursor plane, scaled, either
//! straight into the VA encoder's NV12 frames, or into an RGB picture read
//! back for a software encoder. Nothing is copied by the CPU on the first
//! path.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use anyhow::{Context, Result, anyhow, bail};
use drm::Device as _;
use drm::control::{Device as _, crtc, framebuffer, plane};
use glow::HasContext;
use khronos_egl as egl;

use super::Rect;
use super::capture::Picture;
use super::encode::Encoder;
use super::wire::Monitor;

/// Where the GPUs are.
const DRI: &str = "/dev/dri";

const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: usize = 0x3271;
const PLANE_FD: [usize; 4] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_OFFSET: [usize; 4] = [0x3273, 0x3276, 0x3279, 0x3441];
const PLANE_PITCH: [usize; 4] = [0x3274, 0x3277, 0x327A, 0x3442];
const PLANE_MOD_LO: [usize; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MOD_HI: [usize; 4] = [0x3444, 0x3446, 0x3448, 0x344A];
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
/// DRM's "no modifier given" (implicit layout).
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const fn fourcc(c: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*c)
}

/// A DRM device, for the `drm` crate.
struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl drm::control::Device for Card {}

/// One plane of a DMA-BUF image.
#[derive(Clone, Copy)]
struct PlaneDesc {
    fd: i32,
    offset: u32,
    pitch: u32,
}

/// A framebuffer imported for drawing: its texture, and what keeps it.
struct Imported {
    image: egl::Image,
    texture: glow::Texture,
    _fds: Vec<OwnedFd>,
    size: (u32, u32),
}

/// One monitor: its connector's name, its CRTC, where it is.
struct Head {
    name: String,
    crtc: crtc::Handle,
    rect: Rect,
}

/// One monitor, captured through KMS.
pub struct Capture {
    card: Card,
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    image_target: unsafe extern "C" fn(u32, *const c_void),
    programs: Programs,
    vao: glow::VertexArray,
    heads: Vec<Head>,
    index: usize,
    /// The pictures' size (the monitor scaled down to the session's limits).
    out: (u32, u32),
    /// Framebuffers imported, by handle (compositors flip between a few).
    frames: HashMap<framebuffer::Handle, Imported>,
    cursors: HashMap<framebuffer::Handle, Imported>,
    /// The software path's target: an RGB texture, read back each frame.
    readback: Option<(glow::Framebuffer, glow::Texture)>,
    grabs: u32,
}

struct Programs {
    /// The screen into luma, chroma (NV12), or BGRx.
    y: glow::Program,
    uv: glow::Program,
    bgrx: glow::Program,
}

// SAFETY: the EGL context is made current on the thread that uses the
// capture (it's created and used on the capture thread only); the handles
// are plain values.
unsafe impl Send for Capture {}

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
const FRAGMENT_Y: &str = "#version 300 es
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

const FRAGMENT_UV: &str = "#version 300 es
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

const FRAGMENT_BGRX: &str = "#version 300 es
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
    /// Whether KMS capture may work here: root's, with a GPU.
    pub fn possible() -> bool {
        rustix::process::geteuid().is_root() && first_card().is_ok()
    }

    /// Monitor `index` (as [`Capture::monitors`] lists them), or the first.
    pub fn open(index: Option<usize>) -> Result<Capture> {
        let path = first_card()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let card = Card(file);
        card.set_client_capability(drm::ClientCapability::UniversalPlanes, true)
            .context("DRM universal planes")?;
        // The planes' positions (the cursor's) are atomic properties, shown
        // only to clients that say they know them. Nothing is committed.
        if let Err(e) = card.set_client_capability(drm::ClientCapability::Atomic, true) {
            log::info!("desktop: no atomic KMS ({e}): the cursor shows at the top left");
        }
        let heads = heads(&card)?;
        let index = match index {
            Some(i) if i < heads.len() => i,
            _ => 0,
        };
        let head = heads.get(index).context("no monitor is on")?;
        let out = (head.rect.width, head.rect.height);

        // EGL without a window, on Mesa's default GPU.
        // SAFETY: loads the system's libEGL; its functions are used as
        // documented, on this thread.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
            .map_err(|e| anyhow!("libEGL: {e}"))?;
        // SAFETY: the surfaceless platform takes no native display.
        let display = unsafe {
            egl.get_platform_display(
                EGL_PLATFORM_SURFACELESS_MESA,
                std::ptr::null_mut(),
                &[egl::ATTRIB_NONE],
            )
        }
        .context("no EGL display (Mesa's surfaceless platform)")?;
        egl.initialize(display).context("EGL")?;
        egl.bind_api(egl::OPENGL_ES_API).context("OpenGL ES")?;
        // SAFETY: no config: EGL_KHR_no_config_context (Mesa has it).
        let no_config = unsafe { egl::Config::from_ptr(std::ptr::null_mut()) };
        let context = egl
            .create_context(
                display,
                no_config,
                None,
                &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE],
            )
            .context("an OpenGL ES 3 context")?;
        egl.make_current(display, None, None, Some(context))
            .context("making the context current")?;
        // SAFETY: GL's functions, from EGL, for this context.
        let gl = unsafe {
            glow::Context::from_loader_function(|s| {
                egl.get_proc_address(s)
                    .map_or(std::ptr::null(), |f| f as *const c_void)
            })
        };
        let target = egl
            .get_proc_address("glEGLImageTargetTexture2DOES")
            .context("no GL_OES_EGL_image")?;
        // SAFETY: the extension's function, as its specification declares it.
        let image_target: unsafe extern "C" fn(u32, *const c_void) =
            unsafe { std::mem::transmute(target) };
        // SAFETY: GL calls on the current context.
        let (programs, vao) = unsafe {
            let programs = Programs {
                y: program(&gl, FRAGMENT_Y)?,
                uv: program(&gl, FRAGMENT_UV)?,
                bgrx: program(&gl, FRAGMENT_BGRX)?,
            };
            let vao = gl.create_vertex_array().map_err(|e| anyhow!("GL: {e}"))?;
            (programs, vao)
        };
        log::info!(
            "desktop: KMS capture of {} ({}×{}), {}",
            head.name,
            head.rect.width,
            head.rect.height,
            path.display()
        );
        Ok(Capture {
            card,
            egl,
            display,
            context,
            gl,
            image_target,
            programs,
            vao,
            heads,
            index,
            out,
            frames: HashMap::new(),
            cursors: HashMap::new(),
            readback: None,
            grabs: 0,
        })
    }

    /// The monitor's place (its own coordinates: KMS knows no desktop
    /// layout).
    pub fn rect(&self) -> Rect {
        self.heads.get(self.index).map(|h| h.rect).unwrap_or(Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        })
    }

    /// The monitor's size, in pixels.
    pub fn size(&self) -> (u32, u32) {
        let r = self.rect();
        (r.width, r.height)
    }

    pub fn monitor(&self) -> usize {
        self.index
    }

    pub fn monitors(&self) -> Vec<Monitor> {
        self.heads
            .iter()
            .enumerate()
            .map(|(i, h)| Monitor {
                name: h.name.clone(),
                width: h.rect.width,
                height: h.rect.height,
                primary: i == 0,
            })
            .collect()
    }

    /// The pictures' size: the monitor scaled to fit (set before the
    /// first frame).
    pub fn set_output(&mut self, out: (u32, u32)) {
        self.out = out;
    }

    /// One picture into `enc`: drawn into its frames (VA), or read back.
    pub fn frame_into(&mut self, enc: &Encoder) -> Result<()> {
        self.grabs = self.grabs.wrapping_add(1);
        let Some(head) = self.heads.get(self.index) else {
            bail!("the monitor is gone");
        };
        let crtc = head.crtc;
        let info = self.card.get_crtc(crtc).context("its CRTC")?;
        let Some(fb) = info.framebuffer() else {
            bail!("the monitor shows nothing (switched off)");
        };
        // A new resolution: capture starts again at its size.
        if let Some(mode) = info.mode() {
            let (w, h) = mode.size();
            if (u32::from(w), u32::from(h)) != (head.rect.width, head.rect.height) {
                bail!("the monitor changed to {w}×{h}");
            }
        }
        if !self.frames.contains_key(&fb) {
            // A compositor flips between a few: older ones go.
            if self.frames.len() >= 8 {
                self.forget_frames();
            }
            let imported = self.import(fb)?;
            self.frames.insert(fb, imported);
        }
        let cursor = self.cursor(crtc);
        match enc.gpu.is_some() {
            true => self.draw_nv12(enc, fb, cursor),
            false => {
                let picture = self.draw_bgrx(fb, cursor)?;
                enc.push(picture)
            }
        }
    }

    /// The cursor plane on `crtc`, if it shows one: its framebuffer and
    /// where it is (its top left, and size, on the monitor).
    fn cursor(
        &mut self,
        crtc: crtc::Handle,
    ) -> Option<(framebuffer::Handle, (i32, i32, u32, u32))> {
        let planes = self.card.plane_handles().ok()?;
        for p in planes {
            let Ok(info) = self.card.get_plane(p) else {
                continue;
            };
            if info.crtc() != Some(crtc) {
                continue;
            }
            let Some(fb) = info.framebuffer() else {
                continue;
            };
            let props = plane_props(&self.card, p);
            if props.get("type") != Some(&2) {
                continue;
            }
            let get = |k: &str| props.get(k).copied().unwrap_or(0);
            let at = (
                get("CRTC_X") as i64 as i32,
                get("CRTC_Y") as i64 as i32,
                get("CRTC_W") as u32,
                get("CRTC_H") as u32,
            );
            if !self.cursors.contains_key(&fb) {
                if self.cursors.len() >= 8 {
                    let old: Vec<_> = self.cursors.drain().map(|(_, v)| v).collect();
                    for i in old {
                        self.drop_imported(i);
                    }
                }
                match self.import(fb) {
                    Ok(i) => {
                        self.cursors.insert(fb, i);
                    }
                    Err(e) => {
                        log::debug!("desktop: the cursor plane: {e:#}");
                        return None;
                    }
                }
            }
            return Some((fb, at));
        }
        None
    }

    /// A framebuffer, imported through EGL with all its planes.
    fn import(&mut self, fb: framebuffer::Handle) -> Result<Imported> {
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
    fn image(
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

    /// The screen (and cursor) into one of the VA encoder's NV12 frames.
    fn draw_nv12(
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
    fn draw_bgrx(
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

    fn drop_imported(&self, i: Imported) {
        // SAFETY: the texture is this context's; the image is deleted after.
        unsafe { self.gl.delete_texture(i.texture) };
        let _ = self.egl.destroy_image(self.display, i.image);
    }

    fn forget_frames(&mut self) {
        let old: Vec<_> = self.frames.drain().map(|(_, v)| v).collect();
        for i in old {
            self.drop_imported(i);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.forget_frames();
        let old: Vec<_> = self.cursors.drain().map(|(_, v)| v).collect();
        for i in old {
            self.drop_imported(i);
        }
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}

/// The first DRM card (`/dev/dri/card*`) that has a monitor on.
fn first_card() -> Result<std::path::PathBuf> {
    let mut cards: Vec<_> = std::fs::read_dir(DRI)
        .with_context(|| format!("no {DRI}"))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    cards.sort();
    for path in cards {
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        let card = Card(file);
        if heads(&card).is_ok_and(|h| !h.is_empty()) {
            return Ok(path);
        }
    }
    bail!("no GPU shows a monitor")
}

/// The monitors on: connected connectors with a CRTC, the internal panel
/// first.
fn heads(card: &Card) -> Result<Vec<Head>> {
    let res = card.resource_handles().context("DRM resources")?;
    let mut out = Vec::new();
    for &c in res.connectors() {
        let Ok(info) = card.get_connector(c, false) else {
            continue;
        };
        if info.state() != drm::control::connector::State::Connected {
            continue;
        }
        let Some(enc) = info.current_encoder() else {
            continue;
        };
        let Ok(enc) = card.get_encoder(enc) else {
            continue;
        };
        let Some(crtc) = enc.crtc() else { continue };
        let Ok(ci) = card.get_crtc(crtc) else {
            continue;
        };
        let Some(mode) = ci.mode() else { continue };
        let (w, h) = mode.size();
        let (x, y) = ci.position();
        let name = format!("{:?}-{}", info.interface(), info.interface_id());
        out.push((
            matches!(
                info.interface(),
                drm::control::connector::Interface::EmbeddedDisplayPort
                    | drm::control::connector::Interface::LVDS
                    | drm::control::connector::Interface::DSI
            ),
            Head {
                name: name
                    .replace("EmbeddedDisplayPort", "eDP")
                    .replace("HDMIA", "HDMI-A")
                    .replace("DisplayPort", "DP"),
                crtc,
                rect: Rect {
                    x: x as i32,
                    y: y as i32,
                    width: u32::from(w),
                    height: u32::from(h),
                },
            },
        ));
    }
    out.sort_by_key(|(internal, _)| !internal);
    Ok(out.into_iter().map(|(_, h)| h).collect())
}

/// A plane's properties, by name.
fn plane_props(card: &Card, p: plane::Handle) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(props) = card.get_properties(p) else {
        return out;
    };
    let (ids, values) = props.as_props_and_values();
    for (id, value) in ids.iter().zip(values.iter()) {
        if let Ok(info) = card.get_property(*id) {
            out.insert(info.name().to_string_lossy().into_owned(), *value);
        }
    }
    out
}

/// A program of [`VERTEX`] and `fragment`.
///
/// # Safety
/// GL's context is current.
unsafe fn program(gl: &glow::Context, fragment: &str) -> Result<glow::Program> {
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
