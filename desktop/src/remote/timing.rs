//! How a session goes, for the log: a line every 30 seconds and at its end,
//! on both sides, to tell where a picture that isn't smooth comes from.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(30);

/// Frames the host let go of because the connection was behind.
#[derive(Default)]
pub struct Dropped(AtomicU32);

impl Dropped {
    pub fn one(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take(&self) -> u32 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// Frames passing one point (sent, arrived, drawn).
pub struct Timing {
    since: Instant,
    last: Option<Instant>,
    frames: u32,
    keyframes: u32,
    /// The largest frame, in bytes.
    largest: usize,
    /// The longest time between two frames, and that one took.
    gap: Duration,
    took: Duration,
}

impl Timing {
    pub fn new(now: Instant) -> Timing {
        Timing {
            since: now,
            last: None,
            frames: 0,
            keyframes: 0,
            largest: 0,
            gap: Duration::ZERO,
            took: Duration::ZERO,
        }
    }

    /// A frame of `bytes` passed at `now`, which took `took`.
    pub fn frame(&mut self, now: Instant, keyframe: bool, bytes: usize, took: Duration) {
        if let Some(last) = self.last.replace(now) {
            self.gap = self.gap.max(now.saturating_duration_since(last));
        }
        self.frames += 1;
        self.keyframes += u32::from(keyframe);
        self.largest = self.largest.max(bytes);
        self.took = self.took.max(took);
    }

    /// Whether it's time for a line.
    pub fn due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= EVERY
    }

    /// The line, and counting starts again; None if nothing passed.
    pub fn line(&mut self, now: Instant) -> Option<String> {
        let mut done = std::mem::replace(self, Timing::new(now));
        // The next gap counts from the last frame.
        self.last = done.last.take();
        if done.frames == 0 {
            return None;
        }
        let seconds = now.saturating_duration_since(done.since).as_secs_f64();
        Some(format!(
            "{} frames in {seconds:.0} s ({} full, the largest {} KB), at most {} ms apart, \
             the slowest took {} ms",
            done.frames,
            done.keyframes,
            done.largest / 1000,
            done.gap.as_millis(),
            done.took.as_millis()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_says_how_frames_passed() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let took = Duration::from_millis;
        let mut t = Timing::new(t0);
        t.frame(at(100), true, 300_000, took(20));
        t.frame(at(133), false, 9_000, took(1));
        t.frame(at(333), false, 9_000, took(1));
        assert!(!t.due(at(29_000)));
        assert!(t.due(at(30_000)));
        assert_eq!(
            t.line(at(30_000)).unwrap(),
            "3 frames in 30 s (1 full, the largest 300 KB), at most 200 ms apart, \
             the slowest took 20 ms"
        );
        assert_eq!(t.line(at(60_000)), None, "nothing since");
        t.frame(at(60_333), false, 1, took(0));
        assert!(t.line(at(61_000)).unwrap().contains("60000 ms apart"));
    }
}
