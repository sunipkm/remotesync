//! This computer's displays as they are arranged: by their physical size,
//! so monitors of the same size are the same size in the arrangement
//! whatever their resolution and scaling. One unit is 1/96 inch. Where a
//! display doesn't tell its size, this computer's are sized by its scaling
//! instead (what 100% scaling would need on each).
//!
//! Only the arrangement, and what's said between devices, is in these
//! units. The pointer moves in the desktop's own coordinates: positions are
//! converted display by display, an edge to the same edge.

use std::sync::Arc;
use std::time::{Duration, Instant};

use remotesync_core::Locked;
use remotesync_input::{Bounds, Desktop, Measured};

use super::*;

/// Units per inch.
const UNITS: f64 = 96.0;
/// Sizes are read again this often, or when the displays change.
const MEASURE_EVERY: Duration = Duration::from_secs(30);
/// Displays this close touch (desktop coordinates).
const NEXT_TO: i32 = 2;

/// The displays: in desktop coordinates and as arranged, one for one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Screens {
    displays: Vec<Bounds>,
    /// The box around them.
    pub(crate) b: Bounds,
    /// Relative to that box, in desktop coordinates.
    pub(crate) pixels: Vec<Rect>,
    /// As arranged, relative to the box around these.
    pub(crate) rects: Vec<Rect>,
}

impl Screens {
    /// None without displays.
    pub(crate) fn new(measured: &[Measured]) -> Option<Screens> {
        let displays: Vec<Bounds> = measured.iter().map(|m| m.bounds).collect();
        let b = remotesync_input::around(&displays)?;
        let pixels = displays
            .iter()
            .map(|d| Rect {
                x: d.x - b.x,
                y: d.y - b.y,
                width: d.width,
                height: d.height,
            })
            .collect();
        Some(Screens {
            rects: arrange(&displays, &sizes(measured)),
            displays,
            b,
            pixels,
        })
    }

    /// `p` (desktop coordinates, relative to the box) in the arrangement.
    pub(crate) fn to_units(&self, p: (i32, i32)) -> (i32, i32) {
        convert(p, &self.pixels, &self.rects)
    }

    /// `p` in the arrangement (relative to this computer's box) on the
    /// desktop: on a display, the nearest.
    pub(crate) fn to_desktop(&self, p: (i32, i32)) -> (i32, i32) {
        let (x, y) = convert(p, &self.rects, &self.pixels);
        (self.b.x + x, self.b.y + y)
    }

    /// Each display, with its rectangle in the arrangement.
    pub(crate) fn pairs(&self) -> impl Iterator<Item = (&Bounds, &Rect)> {
        self.displays.iter().zip(&self.rects)
    }
}

impl Kvm {
    /// The displays of `desktop` (this computer's), as arranged.
    pub(crate) fn screens(&self, desktop: &dyn Desktop) -> Option<Arc<Screens>> {
        let displays = desktop.displays().ok()?;
        if let Some((at, s)) = &*self.kvm.screens.locked()
            && s.displays == displays
            && at.elapsed() < MEASURE_EVERY
        {
            return Some(s.clone());
        }
        let measured = desktop
            .measured()
            .ok()
            .filter(|m| m.iter().map(|m| m.bounds).eq(displays.iter().copied()))
            .unwrap_or_else(|| displays.iter().copied().map(Measured::unknown).collect());
        let new = Arc::new(Screens::new(&measured)?);
        let before = self
            .kvm
            .screens
            .locked()
            .replace((Instant::now(), new.clone()));
        if before.is_none_or(|(_, s)| s != new) {
            for (m, r) in measured.iter().zip(&new.rects) {
                log::info!(
                    "keyboard and mouse: display {}x{} at ({}, {}), {}, scaled {}%: arranged as {}x{} at ({}, {})",
                    m.bounds.width,
                    m.bounds.height,
                    m.bounds.x,
                    m.bounds.y,
                    m.mm.map_or("size unknown".into(), |(w, h)| format!("{w}x{h} mm")),
                    (m.scale * 100.0).round(),
                    r.width,
                    r.height,
                    r.x,
                    r.y
                );
            }
        }
        Some(new)
    }

    /// The displays' rectangles in the arrangement.
    pub(crate) fn my_rects(&self) -> Vec<Rect> {
        self.kvm
            .desktop()
            .ok()
            .and_then(|d| self.screens(d.as_ref()))
            .map(|s| s.rects.clone())
            .unwrap_or_default()
    }
}

/// `m`'s physical size in units, if it's one a display may have: some say
/// nothing, an aspect ratio, or another model's.
fn physical(m: &Measured) -> Option<(f64, f64)> {
    let (w, h) = m.mm.map(|(w, h)| (f64::from(w), f64::from(h)))?;
    if w < 50.0 || h < 50.0 || w.max(h) > 3000.0 {
        return None;
    }
    let (pw, ph) = (f64::from(m.bounds.width), f64::from(m.bounds.height));
    // Turned on its side, with the size as if it wasn't.
    let (w, h) = if (pw > ph) == (w > h) { (w, h) } else { (h, w) };
    let (across, down) = (pw / w, ph / h);
    if !(0.75..1.34).contains(&(across / down)) {
        return None;
    }
    Some((w / 25.4 * UNITS, h / 25.4 * UNITS))
}

/// Each display's size in units: physical, if all tell theirs.
fn sizes(measured: &[Measured]) -> Vec<(f64, f64)> {
    let all: Option<Vec<(f64, f64)>> = measured.iter().map(physical).collect();
    all.unwrap_or_else(|| {
        measured
            .iter()
            .map(|m| {
                let scale = if (0.5..=8.0).contains(&m.scale) {
                    m.scale
                } else {
                    1.0
                };
                (
                    f64::from(m.bounds.width) / scale,
                    f64::from(m.bounds.height) / scale,
                )
            })
            .collect()
    })
}

fn round(v: f64) -> i32 {
    v.round() as i32
}

/// The displays at their `sizes`, relative to the box around them: those
/// that touch on the desktop touch here, at the same edges.
fn arrange(displays: &[Bounds], sizes: &[(f64, f64)]) -> Vec<Rect> {
    let factors = || {
        displays.iter().zip(sizes).flat_map(|(d, (w, h))| {
            [
                w / f64::from(d.width.max(1)),
                h / f64::from(d.height.max(1)),
            ]
        })
    };
    let least = factors().fold(f64::INFINITY, f64::min);
    let most = factors().fold(0.0, f64::max);
    // All alike: the desktop itself, larger or smaller. About 1: as it is.
    if most <= least * 1.02 {
        let k = (least + most) / 2.0;
        return alike(displays, if (k - 1.0).abs() <= 0.02 { 1.0 } else { k });
    }
    let mut placed: Vec<Option<Rect>> = vec![None; displays.len()];
    if let (Some(p), Some(s)) = (placed.first_mut(), sizes.first()) {
        *p = Some(sized(0, 0, *s));
    }
    // The display sharing the longest edge with one placed, each time.
    while let Some((i, r)) = next(displays, sizes, &placed) {
        let Some(p) = placed.get_mut(i) else { break };
        *p = Some(r);
    }
    let rects: Option<Vec<Rect>> = placed.into_iter().collect();
    match rects {
        Some(r) if !overlapping(&r) => normal(r),
        // Not all touch, or they don't fit together at their sizes.
        _ => alike(displays, (least + most) / 2.0),
    }
}

fn sized(x: i32, y: i32, (w, h): (f64, f64)) -> Rect {
    Rect {
        x,
        y,
        width: round(w).max(1),
        height: round(h).max(1),
    }
}

/// Every display `k` times its size; edges are rounded, so those that
/// touch still do.
fn alike(displays: &[Bounds], k: f64) -> Vec<Rect> {
    let at = |v: i32| round(f64::from(v) * k);
    normal(
        displays
            .iter()
            .map(|d| Rect {
                x: at(d.x),
                y: at(d.y),
                width: (at(d.x + d.width) - at(d.x)).max(1),
                height: (at(d.y + d.height) - at(d.y)).max(1),
            })
            .collect(),
    )
}

/// Moved so the box around them starts at 0, 0.
fn normal(mut rects: Vec<Rect>) -> Vec<Rect> {
    let x = rects.iter().map(|r| r.x).min().unwrap_or(0);
    let y = rects.iter().map(|r| r.y).min().unwrap_or(0);
    for r in &mut rects {
        *r = r.at((-x, -y));
    }
    rects
}

fn overlapping(rects: &[Rect]) -> bool {
    let over = |a: &Rect, b: &Rect| {
        (a.x + a.width).min(b.x + b.width) - a.x.max(b.x) > NEXT_TO
            && (a.y + a.height).min(b.y + b.height) - a.y.max(b.y) > NEXT_TO
    };
    rects
        .iter()
        .enumerate()
        .any(|(i, a)| rects.iter().skip(i + 1).any(|b| over(a, b)))
}

/// The display to place next, and where: flush against a placed one.
fn next(
    displays: &[Bounds],
    sizes: &[(f64, f64)],
    placed: &[Option<Rect>],
) -> Option<(usize, Rect)> {
    let mut best: Option<(i32, usize, Rect)> = None;
    for (i, ((d, size), p)) in displays.iter().zip(sizes).zip(placed).enumerate() {
        if p.is_some() {
            continue;
        }
        for (to, at) in displays.iter().zip(placed) {
            let Some(at) = at else { continue };
            let r = sized(0, 0, *size);
            let touch = |a: i32, b: i32| (a - b).abs() <= NEXT_TO;
            // Beside it, or above or below.
            let x = if touch(d.x, to.x + to.width) {
                Some(at.x + at.width)
            } else if touch(d.x + d.width, to.x) {
                Some(at.x - r.width)
            } else {
                None
            };
            let y = if touch(d.y, to.y + to.height) {
                Some(at.y + at.height)
            } else if touch(d.y + d.height, to.y) {
                Some(at.y - r.height)
            } else {
                None
            };
            let down = Along::new((to.y, to.height), (d.y, d.height));
            let across = Along::new((to.x, to.width), (d.x, d.width));
            let (shared, r) = match (x, y) {
                (Some(x), _) if down.shared > 0 => (
                    down.shared,
                    r.at((x, down.place((at.y, at.height), r.height))),
                ),
                (_, Some(y)) if across.shared > 0 => (
                    across.shared,
                    r.at((across.place((at.x, at.width), r.width), y)),
                ),
                _ => continue,
            };
            if best.as_ref().is_none_or(|b| shared > b.0) {
                best = Some((shared, i, r));
            }
        }
    }
    best.map(|(_, i, r)| (i, r))
}

/// Two displays along the edge they share (desktop coordinates): start and
/// length of the placed one, and of the other.
struct Along {
    a: (i32, i32),
    b: (i32, i32),
    /// How much of the edge they share.
    shared: i32,
}

impl Along {
    fn new(a: (i32, i32), b: (i32, i32)) -> Along {
        let shared = (a.0 + a.1).min(b.0 + b.1) - a.0.max(b.0);
        Along { a, b, shared }
    }

    /// Where the other starts, `len` long, along the placed one at `at`:
    /// lined up at the start or the end as on the desktop, or else with the
    /// middle of what they share at the same place on both.
    fn place(&self, at: (i32, i32), len: i32) -> i32 {
        let ((a, alen), (b, blen)) = (self.a, self.b);
        let near = (alen.min(blen) / 50).max(NEXT_TO);
        if (a - b).abs() <= near {
            return at.0;
        }
        if (a + alen - b - blen).abs() <= near {
            return at.0 + at.1 - len;
        }
        let middle = f64::from(a.max(b)) + f64::from(self.shared) / 2.0;
        let on = |start: i32, length: i32| (middle - f64::from(start)) / f64::from(length.max(1));
        at.0 + round(on(a, alen) * f64::from(at.1) - on(b, blen) * f64::from(len))
    }
}

/// `v` on a line from `from` (start, length) at the same place on `to`:
/// first to first, last to last.
pub(crate) fn line(v: i32, from: (i32, i32), to: (i32, i32)) -> i32 {
    let last = |n: i32| i64::from(n - 1).max(0);
    let at = i64::from(v - from.0).clamp(0, last(from.1));
    let n = last(from.1).max(1);
    let d = (at * last(to.1) * 2 + n) / (2 * n);
    to.0 + i32::try_from(d).unwrap_or(0)
}

/// `p` on one of `from` (the nearest) at the same place on its counterpart.
fn convert((x, y): (i32, i32), from: &[Rect], to: &[Rect]) -> (i32, i32) {
    let off = |r: &Rect| {
        let cx = x.clamp(r.x, r.x + (r.width - 1).max(0));
        let cy = y.clamp(r.y, r.y + (r.height - 1).max(0));
        i64::from(x - cx).abs() + i64::from(y - cy).abs()
    };
    from.iter()
        .zip(to)
        .min_by_key(|(r, _)| off(r))
        .map_or((x, y), |(f, t)| {
            (
                line(x, (f.x, f.width), (t.x, t.width)),
                line(y, (f.y, f.height), (t.y, t.height)),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(x: i32, y: i32, width: i32, height: i32, mm: Option<(u32, u32)>, scale: f64) -> Measured {
        Measured {
            bounds: Bounds {
                x,
                y,
                width,
                height,
            },
            mm,
            scale,
        }
    }

    fn rects(d: &[Measured]) -> Vec<(i32, i32, i32, i32)> {
        Screens::new(d)
            .unwrap()
            .rects
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect()
    }

    const INCH_27: Option<(u32, u32)> = Some((597, 336));

    #[test]
    fn monitors_of_one_size_are_one_size() {
        // Two 27-inch monitors: 4K at 150%, and 1440p to its right.
        let d = [
            m(0, 0, 3840, 2160, INCH_27, 1.5),
            m(3840, 0, 2560, 1440, INCH_27, 1.0),
        ];
        let same = vec![(0, 0, 2256, 1270), (2256, 0, 2256, 1270)];
        assert_eq!(rects(&d), same);
        // The other way round, and lined up at the bottom.
        let d = [
            m(0, 0, 2560, 1440, INCH_27, 1.0),
            m(-3840, -720, 3840, 2160, INCH_27, 1.5),
        ];
        assert_eq!(rects(&d), vec![(2256, 0, 2256, 1270), (0, 0, 2256, 1270)]);
        // One doesn't tell its size: by their scaling.
        let d = [
            m(0, 0, 3840, 2160, None, 1.5),
            m(3840, 0, 2560, 1440, INCH_27, 1.0),
        ];
        assert_eq!(rects(&d), vec![(0, 0, 2560, 1440), (2560, 0, 2560, 1440)]);
    }

    #[test]
    fn sizes_no_display_has_are_not_believed() {
        for mm in [(0, 0), (16, 9), (1600, 100), (9000, 5000)] {
            assert_eq!(
                rects(&[m(0, 0, 1920, 1080, Some(mm), 1.0)]),
                vec![(0, 0, 1920, 1080)],
                "{mm:?}"
            );
        }
        // On its side, with the size as if it wasn't.
        let d = [m(0, 0, 1440, 2560, INCH_27, 1.0)];
        assert_eq!(rects(&d), vec![(0, 0, 1270, 2257)]);
        // About 96 dots an inch: left as it is.
        let d = [m(0, 0, 1280, 800, Some((339, 212)), 1.0)];
        assert_eq!(rects(&d), vec![(0, 0, 1280, 800)]);
    }

    #[test]
    fn what_touches_still_touches() {
        // A laptop's small, dense panel below two monitors, off centre.
        let d = [
            m(0, 0, 2560, 1440, INCH_27, 1.0),
            m(2560, 0, 3840, 2160, INCH_27, 1.5),
            m(600, 1440, 1920, 1200, Some((302, 189)), 1.25),
        ];
        let s = Screens::new(&d).unwrap();
        let [a, b, c] = s.rects[..] else { panic!() };
        assert_eq!(b.x, a.x + a.width);
        assert_eq!((a.y, b.y), (0, 0));
        assert_eq!(c.y, a.height);
        assert!(c.x > 0 && c.x + c.width < a.width, "{c:?}");
        assert!(!overlapping(&s.rects));
        // Ones that don't touch keep their places, all scaled alike.
        let d = [
            m(0, 0, 2560, 1440, INCH_27, 1.0),
            m(5000, 0, 3840, 2160, INCH_27, 1.5),
        ];
        let s = Screens::new(&d).unwrap();
        assert!(!overlapping(&s.rects));
        assert!(s.rects[1].x > s.rects[0].width);
    }

    #[test]
    fn edges_and_places_carry_over() {
        let s = Screens::new(&[
            m(-3840, 0, 3840, 2160, INCH_27, 1.5),
            m(0, 0, 2560, 1440, INCH_27, 1.0),
        ])
        .unwrap();
        // The corners of each, both ways.
        for (d, r) in s.pairs() {
            for (px, unit) in [
                ((d.x, d.y), (r.x, r.y)),
                (
                    (d.right(), d.bottom()),
                    (r.x + r.width - 1, r.y + r.height - 1),
                ),
            ] {
                assert_eq!(s.to_units((px.0 - s.b.x, px.1 - s.b.y)), unit);
                assert_eq!(s.to_desktop(unit), px);
            }
        }
        // Halfway down either is halfway down the arrangement.
        assert_eq!(s.to_units((10, 1080)).1, 635);
        assert_eq!(s.to_units((6000, 720)).1, 635);
        // Off every display: onto the nearest.
        assert_eq!(s.to_desktop((9000, -50)), (2559, 0));
        // Plain displays: as they are.
        let plain = Screens::new(&[Measured::unknown(Bounds {
            x: 100,
            y: 50,
            width: 1920,
            height: 1080,
        })])
        .unwrap();
        for p in [(0, 0), (1, 1), (777, 333), (1919, 1079)] {
            assert_eq!(plain.to_units(p), p);
            assert_eq!(plain.to_desktop(p), (p.0 + 100, p.1 + 50));
        }
    }
}
