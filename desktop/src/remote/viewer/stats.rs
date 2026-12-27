//! A session's statistics.

use std::time::{Duration, Instant};

/// One session's statistics, for its title: frames and bytes in the last
/// second, and the last round trip.
#[derive(Default)]
pub(super) struct Stats {
    /// Shown in the title.
    pub(super) on: bool,
    frames: u32,
    bytes: u64,
    since: Option<Instant>,
    /// Frames a second and Mbit/s over the last second.
    shown: Option<(f64, f64)>,
    /// The ping in flight, and the last round trip.
    pub(super) ping: Option<(u64, Instant)>,
    pub(super) rtt: Option<Duration>,
    pub(super) next_ping: Option<Instant>,
    /// Pings sent.
    pub(super) seq: u64,
}

impl Stats {
    pub(super) fn frame(&mut self, bytes: usize, now: Instant) {
        self.frames += 1;
        self.bytes += bytes as u64;
        self.tick(now);
    }

    /// The last second's numbers, once it's over (frames or not: a still
    /// screen sends few).
    pub(super) fn tick(&mut self, now: Instant) {
        let since = *self.since.get_or_insert(now);
        let span = now.duration_since(since).as_secs_f64();
        if span >= 1.0 {
            self.shown = Some((
                f64::from(self.frames) / span,
                self.bytes as f64 * 8.0 / span / 1e6,
            ));
            (self.frames, self.bytes, self.since) = (0, 0, Some(now));
        }
    }

    pub(super) fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some((fps, mbps)) = self.shown {
            parts.push(format!("{fps:.0} fps · {mbps:.1} Mbit/s"));
        }
        if let Some(rtt) = self.rtt {
            parts.push(format!("{} ms", rtt.as_millis()));
        }
        parts.join(" · ")
    }
}
