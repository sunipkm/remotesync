//! The screen through KMS, on Linux, where X11 can't capture it: Wayland
//! desktops and login screens. As root (the login-screen helper), one
//! monitor's scanout framebuffer is read from DRM as DMA-BUFs, imported
//! through EGL with all its planes (GPUs keep it tiled and compressed:
//! AMD's DCC, Intel's CCS), and drawn with the cursor plane, scaled, either
//! straight into the VA encoder's NV12 frames, or into an RGB picture read
//! back for a software encoder. Nothing is copied by the CPU on the first
//! path.

mod cards;
mod draw;
mod import;

use super::Rect;
use super::encode::Encoder;
use super::wire::Monitor;
use anyhow::{Context, Result, anyhow, bail};
use drm::Device as _;
use drm::control::{Device as _, crtc, framebuffer};
use glow::HasContext;
use khronos_egl as egl;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

use cards::{Card, Head, any_card, first_card, heads, plane_props};
use draw::{FRAGMENT_BGRX, FRAGMENT_UV, FRAGMENT_Y, Programs, program};

const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;

/// A framebuffer imported for drawing: its texture, and what keeps it.
struct Imported {
    image: egl::Image,
    texture: glow::Texture,
    _fds: Vec<OwnedFd>,
    size: (u32, u32),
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

// SAFETY: the EGL context is made current on the thread that uses the
// capture (it's created and used on the capture thread only); the handles
// are plain values.
unsafe impl Send for Capture {}

impl Capture {
    /// Whether KMS capture may work here: root's, with a GPU, also while its
    /// monitors are off.
    pub fn possible() -> bool {
        rustix::process::geteuid().is_root() && any_card()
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
