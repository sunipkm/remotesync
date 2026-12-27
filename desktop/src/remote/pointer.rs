//! When the viewer hides this device's own pointer: the host draws its
//! pointer into the picture, and two would show. Hidden only where the
//! picture's stands in for it: in control, over the picture, and while
//! pictures arrive.

use std::time::{Duration, Instant};

use super::viewer::picture_rect;

/// The pointer moved, and no picture came for this long: the picture's
/// pointer stands still, and this device's own shows again.
const STALLED: Duration = Duration::from_millis(500);

/// This device's pointer in one of the viewer's windows.
#[derive(Default)]
pub struct LocalPointer {
    /// Over the picture, at this pixel of the host's.
    over: Option<(u32, u32)>,
    /// When it first moved since the last picture.
    moved: Option<Instant>,
}

impl LocalPointer {
    /// It moved to `at`, in a window of `window` showing a picture of
    /// `size` (all in pixels). `button`: where the session button is.
    pub fn moved(
        &mut self,
        at: (f64, f64),
        window: (u32, u32),
        size: (u32, u32),
        button: Option<(f64, f64, f64, f64)>,
        now: Instant,
    ) {
        let within = |(x, y, w, h): (f64, f64, f64, f64)| {
            at.0 >= x && at.0 < x + w && at.1 >= y && at.1 < y + h
        };
        let rect = picture_rect(size, window);
        if !within(rect) || button.is_some_and(within) {
            self.left();
            return;
        }
        let (x, y, w, h) = rect;
        let pixel = (
            ((at.0 - x) / w * f64::from(size.0)) as u32,
            ((at.1 - y) / h * f64::from(size.1)) as u32,
        );
        // Within one of the host's pixels, its pointer stays, and no
        // picture may come.
        if self.over.replace(pixel) != Some(pixel) {
            self.moved.get_or_insert(now);
        }
    }

    /// It left the window (or it is no longer known where it is).
    pub fn left(&mut self) {
        *self = LocalPointer::default();
    }

    /// A picture was shown.
    pub fn picture(&mut self) {
        self.moved = None;
    }

    /// Whether the picture's pointer stands in for it.
    pub fn hidden(&self, now: Instant) -> bool {
        self.over.is_some()
            && self
                .moved
                .is_none_or(|t| now.saturating_duration_since(t) < STALLED)
    }

    /// When it shows again unless a picture comes first.
    pub fn shows_at(&self) -> Option<Instant> {
        self.moved.map(|t| t + STALLED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: (u32, u32) = (400, 400);
    /// Shown at 0, 100, 400 wide and 200 high: two window pixels to one.
    const PICTURE: (u32, u32) = (200, 100);

    #[test]
    fn hidden_only_over_the_picture() {
        let now = Instant::now();
        let mut p = LocalPointer::default();
        assert!(!p.hidden(now), "not in the window yet");
        let button = Some((180.0, 100.0, 40.0, 18.0));
        for (at, hidden) in [
            ((200.0, 200.0), true),
            ((200.0, 50.0), false),
            ((200.0, 110.0), false),
            ((399.0, 299.0), true),
            ((200.0, 300.0), false),
        ] {
            p.moved(at, WINDOW, PICTURE, button, now);
            assert_eq!(p.hidden(now), hidden, "at {at:?}");
        }
        p.moved((200.0, 110.0), WINDOW, PICTURE, None, now);
        assert!(p.hidden(now), "no button there");
        p.left();
        assert!(!p.hidden(now));
    }

    #[test]
    fn shown_while_the_picture_stands_still() {
        let start = Instant::now();
        let mut p = LocalPointer::default();
        p.moved((200.0, 200.0), WINDOW, PICTURE, None, start);
        p.picture();
        let later = start + Duration::from_secs(60);
        assert!(p.hidden(later), "not moved: nothing to wait for");
        p.moved((200.5, 200.5), WINDOW, PICTURE, None, later);
        assert_eq!(p.shows_at(), None, "the same pixel of the host's");
        p.moved((210.0, 200.0), WINDOW, PICTURE, None, later);
        p.moved((220.0, 200.0), WINDOW, PICTURE, None, later + STALLED / 2);
        assert_eq!(p.shows_at(), Some(later + STALLED), "from the first move");
        assert!(p.hidden(later + STALLED / 2));
        assert!(!p.hidden(later + STALLED));
        p.picture();
        assert!(p.hidden(later + STALLED));
    }
}
