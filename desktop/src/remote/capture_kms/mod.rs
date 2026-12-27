//! The screen through KMS, on Linux, where X11 can't capture it: Wayland
//! desktops and login screens. As root (the login-screen helper), one
//! monitor's scanout framebuffers are read from DRM as DMA-BUFs, imported
//! through EGL with all its planes (GPUs keep it tiled and compressed:
//! AMD's DCC, Intel's CCS), and drawn over each other as the display
//! hardware puts them together (`layers`), scaled, either
//! straight into the VA encoder's NV12 frames, or into an RGB picture read
//! back for a software encoder. Nothing is copied by the CPU on the first
//! path.

mod cards;
mod draw;
mod import;
mod layers;

use super::Rect;
use super::encode::Encoder;
use super::wire::Monitor;
use anyhow::{Context, Result, anyhow, bail};
use drm::Device as _;
use drm::control::Device as _;
use glow::HasContext;
use khronos_egl as egl;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

use cards::{Card, Head, any_card, first_card, heads};
use draw::{FRAGMENT_BGRX, FRAGMENT_UV, FRAGMENT_Y, Programs, program};
use import::Key;
use layers::{Layer, Names};

const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;

/// A framebuffer imported for drawing: its texture, and what keeps it.
struct Imported {
    image: egl::Image,
    texture: glow::Texture,
    _fds: Vec<OwnedFd>,
    size: (u32, u32),
    /// The picture it was last drawn in.
    drawn: u32,
}

/// Pictures a framebuffer is kept for after it was last drawn: a second or
/// two. (A desktop flips between a few; a menu's go with it.)
const KEPT: u32 = 60;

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
    names: Names,
    /// Framebuffers imported.
    images: HashMap<Key, Imported>,
    /// The most planes shown over the desktop's so far, for the log.
    over: usize,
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
            names: Names::default(),
            images: HashMap::new(),
            over: 0,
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
        if info.framebuffer().is_none() {
            bail!("the monitor shows nothing (switched off)");
        }
        // A new resolution: capture starts again at its size.
        if let Some(mode) = info.mode() {
            let (w, h) = mode.size();
            if (u32::from(w), u32::from(h)) != (head.rect.width, head.rect.height) {
                bail!("the monitor changed to {w}×{h}");
            }
        }
        let shown = self.names.layers(&self.card, crtc);
        let over = shown.iter().filter(|l| !l.is_primary()).count();
        if over > self.over {
            self.over = over;
            log::info!("desktop: {over} planes over the desktop's (the pointer's among them)");
        }
        let mut layers = Vec::with_capacity(shown.len());
        for l in shown {
            match self.imported(&l) {
                Ok(key) => layers.push((l, key)),
                Err(e) if l.is_primary() => return Err(e),
                // (It may be gone by now.)
                Err(e) => log::debug!("desktop: a plane: {e:#}"),
            }
        }
        self.forget(|i, now| now.wrapping_sub(i.drawn) > KEPT);
        match enc.gpu.is_some() {
            true => self.draw_nv12(enc, &layers),
            false => {
                let picture = self.draw_bgrx(&layers)?;
                enc.push(picture)
            }
        }
    }

    /// Lets go of the images that `which` says, of them and this picture.
    fn forget(&mut self, which: impl Fn(&Imported, u32) -> bool) {
        let now = self.grabs;
        let old: Vec<_> = self.images.extract_if(|_, i| which(i, now)).collect();
        for (_, i) in old {
            self.drop_imported(i);
        }
    }

    fn drop_imported(&self, i: Imported) {
        // SAFETY: the texture is this context's; the image is deleted after.
        unsafe { self.gl.delete_texture(i.texture) };
        let _ = self.egl.destroy_image(self.display, i.image);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.forget(|_, _| true);
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drm::buffer::{Buffer as _, DrmFourcc};
    use drm::control::{dumbbuffer::DumbBuffer, framebuffer};

    /// A buffer filled with one color (BGRA, premultiplied), but for its left
    /// half, which is blue.
    fn filled(card: &Card, size: (u32, u32), color: [u8; 4]) -> (DumbBuffer, framebuffer::Handle) {
        let mut b = card
            .create_dumb_buffer(size, DrmFourcc::Argb8888, 32)
            .unwrap();
        let pitch = b.pitch() as usize;
        let mut map = card.map_dumb_buffer(&mut b).unwrap();
        for row in map.chunks_mut(pitch) {
            for (x, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *p = if x < size.0 as usize / 2 {
                    [255, 0, 0, 255]
                } else {
                    color
                };
            }
        }
        drop(map);
        let fb = card.add_framebuffer(&b, 32, 32).unwrap();
        (b, fb)
    }

    /// Planes of its own making, which aren't shown, drawn as the hardware
    /// would put them together. Needs root, and a monitor that is on.
    #[test]
    #[ignore = "needs root and a GPU"]
    fn planes_are_drawn_over_each_other() {
        let mut c = Capture::open(None).unwrap();
        let (w, h) = c.size();
        c.set_output((w, h));
        let place = |at: (u32, u32, u32, u32), src: (u32, u32, u32)| {
            HashMap::from([
                ("CRTC_X", at.0.into()),
                ("CRTC_Y", at.1.into()),
                ("CRTC_W", at.2.into()),
                ("CRTC_H", at.3.into()),
                ("SRC_X", u64::from(src.0) << 16),
                ("SRC_W", u64::from(src.1) << 16),
                ("SRC_H", u64::from(src.2) << 16),
            ])
        };
        // Red below; a half-transparent green menu, of which the right half
        // is shown.
        let (_a, red) = filled(&c.card, (w, h), [0, 0, 255, 255]);
        let (menu, green) = filled(&c.card, (128, 64), [0, 128, 0, 128]);
        let below = Layer::new(red, &place((0, 0, w, h), (0, w, h)));
        let mut props = place((w - 164, 40, 64, 64), (64, 64, 64));
        let draw = |c: &mut Capture, layers: &[Layer]| {
            let l: Vec<_> = layers
                .iter()
                .map(|l| (l.clone(), c.imported(l).unwrap()))
                .collect();
            let picture = c.draw_bgrx(&l).unwrap();
            move |x: u32, y: u32| -> [u8; 3] {
                let i = (y as usize * w as usize + x as usize) * 4;
                picture[i..i + 3].try_into().unwrap()
            }
        };
        let near = |a: [u8; 3], b: [u8; 3]| {
            assert!(
                a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2),
                "{a:?} {b:?}"
            );
        };
        let at = draw(&mut c, &[below.clone(), Layer::new(green, &props)]);
        near(at(10, 10), [255, 0, 0]);
        near(at(w - 10, 10), [0, 0, 255]);
        near(at(w - 132, 72), [0, 128, 127]);
        near(at(w - 162, 42), [0, 128, 127]);
        near(at(w - 168, 72), [0, 0, 255]);
        near(at(w - 96, 72), [0, 0, 255]);
        assert_eq!(c.images.len(), 2);
        // Straight alpha, with the whole plane at half.
        props.extend([("pixel blend mode", 1), ("alpha", 0x7fff)]);
        let at = draw(&mut c, &[below.clone(), Layer::new(green, &props)]);
        near(at(w - 132, 72), [0, 32, 191]);
        assert_eq!(c.images.len(), 2, "imported once");
        // The menu goes, and another framebuffer gets its ID.
        c.card.destroy_framebuffer(green).unwrap();
        c.card.destroy_dumb_buffer(menu).unwrap();
        let (_b, white) = filled(&c.card, (128, 64), [255; 4]);
        println!("the same ID: {}", white == green);
        let at = draw(
            &mut c,
            &[
                below,
                Layer::new(white, &place((w - 164, 40, 64, 64), (64, 64, 64))),
            ],
        );
        near(at(w - 132, 72), [255; 3]);
        c.forget(|_, _| true);
        assert!(c.images.is_empty());
    }
}
