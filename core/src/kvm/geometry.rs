//! Where screens touch: their edges, where the pointer crosses, and where
//! it can leave this computer.

use remotesync_input::{Bounds, Desktop, Exit, Side};

use super::*;

/// After input crosses an edge, the pointer has to get this far from every
/// edge it could leave by before it can leave again (pixels).
const REARM: i32 = 10;

/// Screens this close count as touching (layout units).
const TOUCH: i32 = 2;

pub(super) const EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

impl Edge {
    /// Whether (x, y) is on this edge of the display `r`.
    pub(super) fn holds(self, r: &Rect, (x, y): (i32, i32)) -> bool {
        match self {
            Edge::Left => x <= r.x,
            Edge::Right => x >= r.x + r.width - 1,
            Edge::Top => y <= r.y,
            Edge::Bottom => y >= r.y + r.height - 1,
        }
    }

    /// One step out through this edge from (x, y).
    pub(super) fn beyond(self, (x, y): (i32, i32)) -> (i32, i32) {
        match self {
            Edge::Left => (x - 1, y),
            Edge::Right => (x + 1, y),
            Edge::Top => (x, y - 1),
            Edge::Bottom => (x, y + 1),
        }
    }

    /// Whether moving by (dx, dy) pushes out through this edge.
    pub(super) fn outward(self, dx: i32, dy: i32) -> bool {
        match self {
            Edge::Left => dx < 0,
            Edge::Right => dx > 0,
            Edge::Top => dy < 0,
            Edge::Bottom => dy > 0,
        }
    }
}

impl Rect {
    pub(super) fn contains(&self, (x, y): (i32, i32)) -> bool {
        self.contains_x(x) && self.contains_y(y)
    }
    pub(super) fn at(&self, (dx, dy): (i32, i32)) -> Rect {
        Rect {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }
    pub(super) fn contains_y(&self, y: i32) -> bool {
        (self.y..self.y + self.height).contains(&y)
    }
    pub(super) fn contains_x(&self, x: i32) -> bool {
        (self.x..self.x + self.width).contains(&x)
    }
}

/// Where the pointer goes when it leaves the display `from` through `edge`
/// at `at` (all in the arrangement's coordinates): the display beyond (its
/// key in `displays`) and the point it enters at, just inside that
/// display's facing edge. None if no display touches that edge there.
pub(super) fn crossing<K: Clone>(
    from: &Rect,
    edge: Edge,
    (gx, gy): (i32, i32),
    displays: &[(K, Rect)],
) -> Option<(K, (i32, i32))> {
    displays.iter().find_map(|(k, r)| {
        let entry = match edge {
            Edge::Right if (r.x - (from.x + from.width)).abs() <= TOUCH && r.contains_y(gy) => {
                (r.x + 1, gy)
            }
            Edge::Left if (r.x + r.width - from.x).abs() <= TOUCH && r.contains_y(gy) => {
                (r.x + r.width - 2, gy)
            }
            Edge::Bottom if (r.y - (from.y + from.height)).abs() <= TOUCH && r.contains_x(gx) => {
                (gx, r.y + 1)
            }
            Edge::Top if (r.y + r.height - from.y).abs() <= TOUCH && r.contains_x(gx) => {
                (gx, r.y + r.height - 2)
            }
            _ => return None,
        };
        Some((k.clone(), entry))
    })
}

/// A computer's displays relative to the box around them, and that box.
/// Where the pointer can leave this computer: each stretch of one of
/// `mine`'s edges that one of `others` touches (arrangement coordinates,
/// this computer's desktop box at 0, 0), in desktop coordinates (`b`: the
/// desktop box).
pub(super) fn exits(b: Bounds, mine: &[Rect], others: &[Rect]) -> Vec<Exit> {
    let mut out = Vec::new();
    for r in mine {
        let display = Bounds {
            x: b.x + r.x,
            y: b.y + r.y,
            width: r.width,
            height: r.height,
        };
        for d in others {
            // Overlap along an edge: (side, first, last), arrangement
            // coordinates.
            let vertical = (r.y.max(d.y), (r.y + r.height).min(d.y + d.height) - 1);
            let horizontal = (r.x.max(d.x), (r.x + r.width).min(d.x + d.width) - 1);
            let sides = [
                (
                    (d.x - (r.x + r.width)).abs() <= TOUCH,
                    Side::Right,
                    vertical,
                    b.y,
                ),
                (
                    (d.x + d.width - r.x).abs() <= TOUCH,
                    Side::Left,
                    vertical,
                    b.y,
                ),
                (
                    (d.y - (r.y + r.height)).abs() <= TOUCH,
                    Side::Bottom,
                    horizontal,
                    b.x,
                ),
                (
                    (d.y + d.height - r.y).abs() <= TOUCH,
                    Side::Top,
                    horizontal,
                    b.x,
                ),
            ];
            for (touching, side, (from, to), offset) in sides {
                if touching && from <= to {
                    let e = Exit {
                        display,
                        side,
                        from: from + offset,
                        to: to + offset,
                    };
                    if !out.contains(&e) {
                        out.push(e);
                    }
                }
            }
        }
    }
    out
}

/// The box around `displays` (relative to their computer's desktop box).
pub(super) fn bounding(displays: &[Rect]) -> Option<Rect> {
    let x0 = displays.iter().map(|d| d.x).min()?;
    let y0 = displays.iter().map(|d| d.y).min()?;
    let x1 = displays.iter().map(|d| d.x + d.width).max()?;
    let y1 = displays.iter().map(|d| d.y + d.height).max()?;
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// A computer at `at` whose displays change from `old` to `new` (its real
/// monitors replacing a guess, say): how far to move it so that a right or
/// bottom edge that touched one of `others` still does. (A left or top
/// edge stays where it is anyway.)
pub(super) fn keep_touching(
    at: (i32, i32),
    old: &[Rect],
    new: &[Rect],
    others: &[Rect],
) -> (i32, i32) {
    let (Some(o), Some(n)) = (bounding(old), bounding(new)) else {
        return (0, 0);
    };
    let o = o.at(at);
    let n = n.at(at);
    let right = others.iter().any(|r| {
        (r.x - (o.x + o.width)).abs() <= TOUCH && r.y < o.y + o.height && o.y < r.y + r.height
    });
    let bottom = others.iter().any(|r| {
        (r.y - (o.y + o.height)).abs() <= TOUCH && r.x < o.x + o.width && o.x < r.x + r.width
    });
    (
        if right {
            (o.x + o.width) - (n.x + n.width)
        } else {
            0
        },
        if bottom {
            (o.y + o.height) - (n.y + n.height)
        } else {
            0
        },
    )
}

/// Whether the pointer is within [`REARM`] of an edge of a display with
/// none of this computer's beyond (where it could leave). Unknown
/// (Wayland, away from the barriers): no.
pub(super) fn near_outer_edge(desktop: &dyn Desktop) -> bool {
    let (Some((b, mine)), Ok((px, py))) = (local_displays(desktop), desktop.pointer()) else {
        return false;
    };
    let (x, y) = (px - b.x, py - b.y);
    let Some(on) = mine.iter().find(|d| d.contains((x, y))) else {
        return false;
    };
    EDGES.iter().any(|&e| {
        // How far from that edge, and the point on it.
        let (gap, at) = match e {
            Edge::Left => (x - on.x, (on.x, y)),
            Edge::Right => (on.x + on.width - 1 - x, (on.x + on.width - 1, y)),
            Edge::Top => (y - on.y, (x, on.y)),
            Edge::Bottom => (on.y + on.height - 1 - y, (x, on.y + on.height - 1)),
        };
        gap <= REARM && !mine.iter().any(|d| d.contains(e.beyond(at)))
    })
}

pub(super) fn local_displays(desktop: &dyn Desktop) -> Option<(Bounds, Vec<Rect>)> {
    let displays = desktop.displays().ok()?;
    let b = remotesync_input::around(&displays)?;
    let local = displays
        .iter()
        .map(|d| Rect {
            x: d.x - b.x,
            y: d.y - b.y,
            width: d.width,
            height: d.height,
        })
        .collect();
    Some((b, local))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn real_monitors_keep_a_screen_flush() {
        let guess = [r(0, 0, 1920, 1080)];
        let real = [r(0, 0, 1800, 1169)];
        let me = [r(0, 0, 3440, 1440)];
        // Left of this computer: its right edge stays on ours.
        assert_eq!(keep_touching((-1920, 200), &guess, &real, &me), (120, 0));
        // Above: its bottom edge stays on our top.
        assert_eq!(keep_touching((500, -1080), &guess, &real, &me), (0, -89));
        // Right of us, or below: its left or top edge is the touching one.
        assert_eq!(keep_touching((3440, 0), &guess, &real, &me), (0, 0));
        assert_eq!(keep_touching((0, 1440), &guess, &real, &me), (0, 0));
    }

    #[test]
    fn exits_where_screens_touch() {
        // Two monitors side by side (the desktop box at -1920, 0), and a
        // device to the right of the second, lower down and shorter.
        let b = Bounds {
            x: -1920,
            y: 0,
            width: 3840,
            height: 1080,
        };
        let mine = [r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)];
        let others = [r(3840, 500, 1280, 800)];
        let e = exits(b, &mine, &others);
        assert_eq!(
            e,
            vec![Exit {
                display: Bounds {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080
                },
                side: Side::Right,
                from: 500,
                to: 1079,
            }]
        );
        // Below the first monitor, overlapping it partly.
        let e = exits(b, &mine, &[r(-300, 1080, 1000, 700)]);
        assert_eq!(e.len(), 1);
        assert_eq!(
            (e[0].side, e[0].from, e[0].to),
            (Side::Bottom, -1920, -1221)
        );
        // Not touching: nothing.
        assert!(exits(b, &mine, &[r(5000, 0, 100, 100)]).is_empty());
    }

    #[test]
    fn edges() {
        let d = r(0, 0, 1920, 1080);
        assert!(Edge::Right.holds(&d, (1919, 500)));
        assert!(!Edge::Right.holds(&d, (1918, 500)));
        assert!(Edge::Top.holds(&d, (10, 0)));
        assert!(Edge::Left.outward(-3, 0));
        assert!(!Edge::Left.outward(3, 0));
        assert_eq!(Edge::Bottom.beyond((5, 1079)), (5, 1080));
    }

    #[test]
    fn crosses_where_displays_touch() {
        let me = r(0, 0, 1920, 1080);
        // A smaller display to the right, its top 300 down.
        let mac = r(1920, 300, 1440, 900);
        let others = [("mac", mac)];
        // Leaving at y 500: enters at the same height, just inside.
        assert_eq!(
            crossing(&me, Edge::Right, (1919, 500), &others),
            Some(("mac", (1921, 500)))
        );
        // Above its top: nothing beyond there.
        assert_eq!(crossing(&me, Edge::Right, (1919, 100), &others), None);
        // Nothing to the left.
        assert_eq!(crossing(&me, Edge::Left, (0, 500), &others), None);
        // And back from it at y 950.
        assert_eq!(
            crossing(&mac, Edge::Left, (1920, 950), &[("", me)]),
            Some(("", (1918, 950)))
        );
    }

    #[test]
    fn crosses_above_and_below_and_on_to_a_third() {
        let me = r(0, 0, 1920, 1080);
        let laptop = r(400, -800, 1280, 800);
        let others = [("laptop", laptop), ("tablet", r(1680, -800, 1000, 700))];
        assert_eq!(
            crossing(&me, Edge::Top, (500, 0), &others),
            Some(("laptop", (500, -2)))
        );
        // From the laptop's right edge on to the tablet beside it.
        assert_eq!(
            crossing(&laptop, Edge::Right, (1679, -700), &others),
            Some(("tablet", (1681, -700)))
        );
        // Below the laptop is this computer again.
        assert_eq!(
            crossing(&laptop, Edge::Bottom, (450, -1), &[("", me)]),
            Some(("", (450, 1)))
        );
    }

    #[test]
    fn crosses_from_each_monitor_of_several() {
        // This computer: a 1920×1080 display and a taller one to its right.
        // The laptop sits in the space below the first, so it's reached
        // from the first's bottom and from the tall one's left edge.
        let wide = r(0, 0, 1920, 1080);
        let tall = r(1920, 0, 1440, 2560);
        let laptop = [("laptop", r(0, 1080, 1920, 1080))];
        assert_eq!(
            crossing(&wide, Edge::Bottom, (500, 1079), &laptop),
            Some(("laptop", (500, 1081)))
        );
        assert_eq!(
            crossing(&tall, Edge::Left, (1920, 2000), &laptop),
            Some(("laptop", (1918, 2000)))
        );
        // Higher up the tall one's left edge is the wide display (this
        // computer's own): no device there.
        assert_eq!(crossing(&tall, Edge::Left, (1920, 500), &laptop), None);
    }
}
