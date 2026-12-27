//! What a monitor shows: the planes the display hardware puts together as it
//! sends the picture. A desktop draws most of it into one, and may give a
//! window, a menu or a video a plane of its own, and the pointer another.

use super::cards::Card;
use drm::control::{Device as _, crtc, framebuffer, plane, property};
use std::collections::HashMap;

/// The planes' kinds, as DRM numbers them.
const PRIMARY: u64 = 1;
const CURSOR: u64 = 2;

/// How a plane's transparency counts ("pixel blend mode", as DRM numbers
/// them, and as the shaders do).
const PREMULTIPLIED: u64 = 0;
pub(super) const OPAQUE: u64 = 2;

/// One plane that is on.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Layer {
    pub(super) fb: framebuffer::Handle,
    /// Where it is on the monitor: its top left, and its size.
    pub(super) at: (i32, i32, u32, u32),
    /// The part of the framebuffer it shows (left, top, right, bottom), in
    /// its pixels.
    pub(super) part: (f32, f32, f32, f32),
    pub(super) blend: u64,
    /// The whole plane's: 0 to 1.
    pub(super) alpha: f32,
    /// Its kind, and its colors' encoding and range (for YUV).
    kind: u64,
    pub(super) encoding: u64,
    pub(super) full_range: bool,
    /// Where it is in the stack, higher ones over lower.
    z: u64,
}

impl Layer {
    pub(super) fn new(fb: framebuffer::Handle, props: &HashMap<&str, u64>) -> Layer {
        let get = |k: &str| props.get(k).copied();
        let number = |k: &str| get(k).unwrap_or(0);
        // Signed, in 64 bits.
        let place = |k: &str| number(k) as i64 as i32;
        // Fixed point, 16 bits after the point.
        let fixed = |k: &str| (number(k) as f64 / 65536.0) as f32;
        let (x, y) = (fixed("SRC_X"), fixed("SRC_Y"));
        // (A plane of another kind has to say; the driver's is an overlay.)
        let kind = number("type");
        Layer {
            fb,
            at: (
                place("CRTC_X"),
                place("CRTC_Y"),
                number("CRTC_W") as u32,
                number("CRTC_H") as u32,
            ),
            part: (x, y, x + fixed("SRC_W"), y + fixed("SRC_H")),
            blend: get("pixel blend mode").unwrap_or(PREMULTIPLIED),
            alpha: get("alpha").map_or(1.0, |a| a.min(0xffff) as f32 / 65535.0),
            kind,
            encoding: get("COLOR_ENCODING").unwrap_or(1),
            full_range: get("COLOR_RANGE") == Some(1),
            z: get("zpos").unwrap_or(match kind {
                PRIMARY => 0,
                CURSOR => u64::MAX,
                _ => 1,
            }),
        }
    }

    /// The desktop's own plane: the picture is nothing without it.
    pub(super) fn is_primary(&self) -> bool {
        self.kind == PRIMARY
    }

    /// Where it goes on a monitor of `size` (left, top, right, bottom), as
    /// parts of it; `own`: its framebuffer's size, where the driver tells
    /// none.
    pub(super) fn rect(&self, size: (u32, u32), own: (u32, u32)) -> [f32; 4] {
        let (x, y, w, h) = self.at;
        let (w, h) = if w > 0 && h > 0 { (w, h) } else { own };
        let (mw, mh) = (size.0.max(1) as f32, size.1.max(1) as f32);
        [
            x as f32 / mw,
            y as f32 / mh,
            (x as f32 + w as f32) / mw,
            (y as f32 + h as f32) / mh,
        ]
    }

    /// The part of its framebuffer (of size `own`) it shows, as
    /// [`Layer::rect`].
    pub(super) fn crop(&self, own: (u32, u32)) -> [f32; 4] {
        let (l, t, r, b) = self.part;
        if r <= l || b <= t {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let (w, h) = (own.0.max(1) as f32, own.1.max(1) as f32);
        [l / w, t / h, r / w, b / h]
    }
}

/// The properties' names, which stay the same: each is asked for once.
#[derive(Default)]
pub(super) struct Names(HashMap<property::Handle, String>);

impl Names {
    /// The planes on `crtc`, the lowest first.
    pub(super) fn layers(&mut self, card: &Card, crtc: crtc::Handle) -> Vec<Layer> {
        let mut found: Vec<Layer> = card
            .plane_handles()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| {
                let info = card.get_plane(p).ok()?;
                if info.crtc() != Some(crtc) {
                    return None;
                }
                Some(Layer::new(info.framebuffer()?, &self.values(card, p)))
            })
            .collect();
        sort(&mut found);
        found
    }

    fn values(&mut self, card: &Card, p: plane::Handle) -> HashMap<&str, u64> {
        let Ok(props) = card.get_properties(p) else {
            return HashMap::new();
        };
        let (ids, values) = props.as_props_and_values();
        for id in ids {
            if !self.0.contains_key(id)
                && let Ok(info) = card.get_property(*id)
            {
                self.0
                    .insert(*id, info.name().to_string_lossy().into_owned());
            }
        }
        ids.iter()
            .zip(values)
            .filter_map(|(id, v)| Some((self.0.get(id)?.as_str(), *v)))
            .collect()
    }
}

/// The lowest first (planes of one height in the driver's order).
fn sort(layers: &mut [Layer]) {
    layers.sort_by_key(|l| l.z);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(props: &[(&'static str, u64)]) -> Layer {
        let fb = drm::control::from_u32(7).unwrap();
        Layer::new(fb, &props.iter().copied().collect())
    }

    #[test]
    fn a_menu_lies_between_the_desktop_and_the_pointer() {
        let mut all = [
            layer(&[("type", CURSOR), ("zpos", 7)]),
            layer(&[("type", 0), ("zpos", 6)]),
            layer(&[("type", PRIMARY), ("zpos", 0)]),
        ];
        sort(&mut all);
        assert_eq!(all.each_ref().map(|l| l.kind), [PRIMARY, 0, CURSOR]);
        // A driver that doesn't tell.
        let mut all = [CURSOR, 0, PRIMARY].map(|k| layer(&[("type", k)]));
        sort(&mut all);
        assert_eq!(all.each_ref().map(|l| l.kind), [PRIMARY, 0, CURSOR]);
    }

    #[test]
    fn a_layer_goes_where_the_hardware_puts_it() {
        let menu = layer(&[
            ("CRTC_X", 500),
            ("CRTC_Y", (-50i64) as u64),
            ("CRTC_W", 250),
            ("CRTC_H", 100),
            ("SRC_X", 10 << 16),
            ("SRC_W", 50 << 16),
            ("SRC_H", 20 << 16),
            ("alpha", 0xffff),
        ]);
        assert_eq!(menu.rect((1000, 500), (100, 20)), [0.5, -0.1, 0.75, 0.1]);
        assert_eq!(menu.crop((100, 20)), [0.1, 0.0, 0.6, 1.0]);
        assert_eq!((menu.alpha, menu.blend), (1.0, PREMULTIPLIED));
        // Without a place: all of it, at the top left.
        let bare = layer(&[("type", PRIMARY)]);
        assert_eq!(bare.rect((1000, 500), (1000, 500)), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(bare.crop((1000, 500)), [0.0, 0.0, 1.0, 1.0]);
    }
}
