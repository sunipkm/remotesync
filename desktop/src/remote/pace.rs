//! Sending video at the pace the other device takes it: the frames it has
//! not acknowledged, dropping while it is behind, and the bitrate. Used by
//! remote desktop's host, and by calls' video and shared screens.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Between two requests for a keyframe: longer than an encoder takes to
/// answer one.
pub(crate) const ASK_AGAIN: Duration = Duration::from_millis(250);

/// How much later than the path's own delay (and the frame's own time to
/// send) the oldest frame not yet acknowledged may be, before the viewer
/// counts as behind.
pub(crate) const BEHIND: Duration = Duration::from_millis(300);

/// How long each of the two spans lasts over which the shortest
/// acknowledgement is kept (the path's own delay, which a new path
/// changes).
const DELAY_SPAN: Duration = Duration::from_secs(10);

/// Frames waiting for acknowledgement, at most (beyond, the oldest are
/// forgotten: a viewer that stopped acknowledging).
const WAITING_MAX: usize = 10_000;

/// The frames sent and not yet acknowledged by the viewer, and the path's
/// own delay, learnt from the acknowledgements.
#[derive(Default)]
pub(crate) struct Acks {
    /// Each frame's capture time (its `micros`), when it was sent, and when
    /// a path of the bitrate then would have it sent, after those before
    /// it: a keyframe takes a while, and those behind it wait for it.
    waiting: VecDeque<(u64, Instant, Instant)>,
    /// When such a path is done with the last frame.
    busy_until: Option<Instant>,
    /// The shortest time from sending to acknowledgement, in this span and
    /// the one before.
    shortest: Option<Duration>,
    shortest_before: Option<Duration>,
    span_since: Option<Instant>,
    /// The longest time from sending to acknowledgement since the last
    /// report.
    longest: Duration,
}

impl Acks {
    pub(crate) fn sent(&mut self, micros: u64, bytes: usize, kbps: u32, now: Instant) {
        if self.waiting.len() >= WAITING_MAX {
            self.waiting.pop_front();
        }
        let sending =
            Duration::from_micros((bytes as u64).saturating_mul(8000) / u64::from(kbps.max(1)));
        let due = self.busy_until.map_or(now, |t| t.max(now)) + sending;
        self.busy_until = Some(due);
        self.waiting.push_back((micros, now, due));
    }

    /// The viewer took the frame captured at `micros`, and those before.
    pub(crate) fn received(&mut self, micros: u64, now: Instant) {
        while let Some(&(m, at, _)) = self.waiting.front() {
            if m > micros {
                break;
            }
            self.waiting.pop_front();
            if m == micros {
                self.delay(now.saturating_duration_since(at), now);
            }
        }
    }

    fn delay(&mut self, took: Duration, now: Instant) {
        if self
            .span_since
            .is_none_or(|t| now.saturating_duration_since(t) >= DELAY_SPAN)
        {
            self.shortest_before = self.shortest.take();
            self.span_since = Some(now);
        }
        self.shortest = Some(self.shortest.map_or(took, |s| s.min(took)));
        self.longest = self.longest.max(took);
    }

    /// For the log: the longest acknowledgement since the last report, and
    /// the path's own delay.
    pub(crate) fn report(&mut self) -> String {
        let longest = std::mem::take(&mut self.longest);
        format!(
            "acknowledged within {} ms (the path {} ms)",
            longest.as_millis(),
            self.path_delay().as_millis()
        )
    }

    /// The path's own delay: the shortest acknowledgement of the last
    /// spans.
    pub(crate) fn path_delay(&self) -> Duration {
        match (self.shortest, self.shortest_before) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => Duration::ZERO,
        }
    }

    /// Whether the viewer is behind: the oldest frame not acknowledged is
    /// later than the path's delay, the time to send it and those before it
    /// at the bitrate, and `margin` ([`BEHIND`] to fall behind; a third of
    /// it, while behind, to catch up: otherwise the viewer would fall behind
    /// again at the next frame, the one after catching up being a keyframe).
    pub(crate) fn behind(&self, now: Instant, margin: Duration) -> bool {
        self.waiting
            .front()
            .is_some_and(|&(_, _, due)| now > due + self.path_delay() + margin)
    }

    /// Nothing sent before is waited for.
    #[cfg(feature = "viewer")]
    fn forget(&mut self) {
        self.waiting.clear();
        self.busy_until = None;
    }
}

/// What to do with a frame, as the viewer keeps up or not.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    Send,
    Drop,
    /// Drop it, and ask the encoder for a keyframe.
    DropAndAsk,
}

/// Frames held back while the viewer is behind, then a keyframe to start
/// again from.
#[derive(Default)]
pub(crate) struct CatchUp {
    /// Frames were dropped: none is sent until a keyframe.
    need_keyframe: bool,
    asked: Option<Instant>,
    /// Since when the viewer has been behind, while it is.
    pub(crate) behind_since: Option<Instant>,
}

impl CatchUp {
    pub(crate) fn pass(&mut self, keyframe: bool, behind: bool, now: Instant) -> Pass {
        if behind {
            self.behind_since.get_or_insert(now);
            self.need_keyframe = true;
            return Pass::Drop;
        }
        self.behind_since = None;
        if !self.need_keyframe {
            return Pass::Send;
        }
        if keyframe {
            self.need_keyframe = false;
            self.asked = None;
            return Pass::Send;
        }
        if self
            .asked
            .is_none_or(|t| now.saturating_duration_since(t) >= ASK_AGAIN)
        {
            self.asked = Some(now);
            return Pass::DropAndAsk;
        }
        Pass::Drop
    }
}

/// The encoder's bitrate as the viewer keeps up: lowered by 30 % each time
/// it falls behind (to its floor at least), raised by 10 % after
/// each [`Adapt::RAISE_AFTER`] in which it kept up, and never above the
/// bitrate the viewer asked for.
pub(crate) struct Adapt {
    requested: u32,
    current: u32,
    /// Below, the picture is hardly worth sending.
    floor: u32,
    /// When it was last cut or raised, and when last cut.
    changed: Option<Instant>,
    cut: Option<Instant>,
    /// The least time between two cuts: falling behind again at once is
    /// the same congestion, not more of it.
    cut_every: Duration,
}

impl Adapt {
    const RAISE_AFTER: Duration = Duration::from_secs(10);
    /// `cut_every` of a remote desktop.
    const CUT_EVERY: Duration = Duration::from_secs(2);

    pub(crate) fn new(kbps: u32, floor: u32) -> Adapt {
        Adapt {
            requested: kbps,
            current: kbps,
            floor,
            changed: None,
            cut: None,
            cut_every: Self::CUT_EVERY,
        }
    }

    /// The viewer asked for `kbps` (the session menu).
    pub(crate) fn asked(&mut self, kbps: u32) {
        *self = Adapt {
            cut_every: self.cut_every,
            ..Adapt::new(kbps, self.floor)
        };
    }

    /// The viewer fell behind: the lower bitrate, if it changes (at most
    /// once every `cut_every`).
    pub(crate) fn fell_behind(&mut self, now: Instant) -> Option<u32> {
        if self
            .cut
            .is_some_and(|t| now.saturating_duration_since(t) < self.cut_every)
        {
            return None;
        }
        let next = (self.current / 10 * 7).max(self.floor.min(self.requested));
        (next < self.current).then(|| {
            self.current = next;
            self.changed = Some(now);
            self.cut = Some(now);
            next
        })
    }

    /// The viewer keeps up: the higher bitrate, when it is time for one.
    pub(crate) fn keeping_up(&mut self, now: Instant) -> Option<u32> {
        let due = self
            .changed
            .is_some_and(|t| now.saturating_duration_since(t) >= Self::RAISE_AFTER);
        (due && self.current < self.requested).then(|| {
            self.current = (self.current / 10 * 11)
                .max(self.current + 100)
                .min(self.requested);
            self.changed = Some(now);
            self.current
        })
    }
}

/// How a call's camera or shared screen is sent as the other device keeps
/// up: which frames go, and at what bitrate. Shared between the threads
/// that send, read and capture; the one that captures applies the bitrate.
#[cfg(feature = "viewer")]
pub(crate) struct Pacer {
    /// What is sent, for the log.
    what: &'static str,
    /// The receiver acknowledges frames (an older one does not: all are
    /// sent, at the path's bitrate).
    on: bool,
    acks: Acks,
    catch_up: CatchUp,
    adapt: Adapt,
}

#[cfg(feature = "viewer")]
impl Pacer {
    pub(crate) fn new(what: &'static str, kbps: u32, floor: u32) -> Pacer {
        Pacer {
            what,
            on: false,
            acks: Acks::default(),
            catch_up: CatchUp::default(),
            // A call's bitrate is low, and its lag heard against the voice:
            // sooner than a remote desktop's.
            adapt: Adapt {
                cut_every: Duration::from_secs(1),
                ..Adapt::new(kbps, floor)
            },
        }
    }

    /// The receiver acknowledges frames from here on.
    pub(crate) fn acknowledged(&mut self) {
        self.on = true;
    }

    /// What to do with the encoder's next frame.
    pub(crate) fn pass(&mut self, keyframe: bool, now: Instant) -> Pass {
        if !self.on {
            return Pass::Send;
        }
        let before = self.catch_up.behind_since;
        let margin = if before.is_some() { BEHIND / 3 } else { BEHIND };
        let behind = self.acks.behind(now, margin);
        let pass = self.catch_up.pass(keyframe, behind, now);
        match (before, self.catch_up.behind_since) {
            (None, Some(_)) => {
                let cut = self
                    .adapt
                    .fell_behind(now)
                    .map(|k| format!(", at {k} kbit/s then"))
                    .unwrap_or_default();
                log::info!(
                    "{}: the other device fell behind: frames are dropped until it catches up{cut}",
                    self.what
                );
            }
            (Some(t), None) => log::info!(
                "{}: the other device caught up after {} ms",
                self.what,
                now.saturating_duration_since(t).as_millis()
            ),
            _ => {}
        }
        pass
    }

    /// A frame was handed to the connection.
    pub(crate) fn sent(&mut self, micros: u64, bytes: usize, now: Instant) {
        if self.on {
            self.acks.sent(micros, bytes, self.adapt.current, now);
        }
    }

    /// The receiver took the frame captured at `micros`.
    pub(crate) fn received(&mut self, micros: u64, now: Instant) {
        self.acks.received(micros, now);
    }

    /// The bitrate to encode at now, where the path allows `limit`.
    pub(crate) fn kbps(&mut self, limit: u32, now: Instant) -> u32 {
        if limit != self.adapt.requested {
            // Another path: what the last one carried says nothing of it.
            self.adapt.asked(limit);
        } else if self.on && self.catch_up.behind_since.is_none() {
            self.adapt.keeping_up(now);
        }
        self.adapt.current
    }

    /// Frames were dropped, and no keyframe was sent since: the receiver
    /// shows an older picture.
    pub(crate) fn owes_picture(&self) -> bool {
        self.catch_up.need_keyframe
    }

    /// A new encoder, whose frames count their time from its own start.
    pub(crate) fn restarted(&mut self) {
        self.acks.forget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_viewer_is_behind_when_its_acknowledgements_lag() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut acks = Acks::default();
        // 20 ms to acknowledge: the path's delay.
        acks.sent(0, 10_000, 20_000, t0);
        acks.received(0, ms(20));
        assert_eq!(acks.path_delay(), Duration::from_millis(20));
        assert!(!acks.behind(ms(20), BEHIND));
        // A frame waiting 200 ms is not behind; 400 ms is.
        acks.sent(33_333, 10_000, 20_000, ms(33));
        assert!(!acks.behind(ms(233), BEHIND));
        assert!(acks.behind(ms(400), BEHIND));
        // A keyframe of 750 KB takes 300 ms to send at 20 Mbit/s: allowed.
        let mut acks = Acks::default();
        acks.sent(0, 750_000, 20_000, t0);
        assert!(!acks.behind(ms(550), BEHIND));
        assert!(acks.behind(ms(650), BEHIND));
        // The frame behind the keyframe is waited for as long as it is.
        acks.sent(1, 1_000, 20_000, ms(33));
        acks.received(0, ms(300));
        assert!(!acks.behind(ms(550), BEHIND));
        // Acknowledging a later frame clears those before it.
        acks.sent(33_333, 1_000, 20_000, ms(33));
        acks.sent(66_666, 1_000, 20_000, ms(66));
        acks.received(66_666, ms(700));
        assert!(acks.waiting.is_empty());
        assert!(!acks.behind(ms(5_000), BEHIND));
        assert!(acks.report().starts_with("acknowledged within 634 ms"));
    }

    #[test]
    fn the_bitrate_follows_whether_the_viewer_keeps_up() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut a = Adapt::new(20_000, 1_000);
        // Nothing to raise before it fell behind.
        assert_eq!(a.keeping_up(s(60)), None);
        assert_eq!(a.fell_behind(s(0)), Some(14_000));
        // Falling behind again at once: no further cut.
        assert_eq!(a.fell_behind(s(1)), None);
        assert_eq!(a.fell_behind(s(2)), Some(9_800));
        // Raised only after 10 s of keeping up, and not past the request.
        assert_eq!(a.keeping_up(s(5)), None);
        assert_eq!(a.keeping_up(s(12)), Some(10_780));
        for i in 2..40 {
            a.keeping_up(s(12 + 10 * i));
        }
        assert_eq!(a.current, 20_000);
        // Never below the floor; the menu's choice starts over.
        for i in 0..20 {
            a.fell_behind(s(1_000 + 2 * i));
        }
        assert_eq!(a.current, 1_000);
        a.asked(5_000);
        assert_eq!((a.current, a.requested), (5_000, 5_000));
    }

    #[test]
    fn frames_are_dropped_until_a_keyframe_after_falling_behind() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut c = CatchUp::default();
        assert_eq!(c.pass(false, false, t0), Pass::Send);
        assert_eq!(c.pass(true, true, ms(10)), Pass::Drop);
        assert_eq!(c.pass(false, true, ms(20)), Pass::Drop);
        // Caught up: a keyframe is asked for, again only after a while.
        assert_eq!(c.pass(false, false, ms(30)), Pass::DropAndAsk);
        assert_eq!(c.pass(false, false, ms(60)), Pass::Drop);
        assert_eq!(c.pass(false, false, ms(300)), Pass::DropAndAsk);
        assert_eq!(c.pass(true, false, ms(310)), Pass::Send);
        assert_eq!(c.pass(false, false, ms(320)), Pass::Send);
        assert!(c.behind_since.is_none());
    }

    /// A call's video over a path of changing speed, 40 ms long: frames of
    /// the bitrate's size, 30 a second, one after the other on the path.
    /// Returns each second's bitrate and longest delay of a frame.
    #[cfg(feature = "viewer")]
    fn simulate(limit: u32, path: impl Fn(u64) -> u32, seconds: u64) -> Vec<(u32, u64)> {
        let t0 = Instant::now();
        let mut p = Pacer::new("test", limit, 200);
        p.acknowledged();
        // Acknowledgements on their way: when they arrive, and of what.
        let mut coming: VecDeque<(u64, u64)> = VecDeque::new();
        let (mut free_at, mut keyframe) = (0u64, true);
        let mut out = Vec::new();
        for second in 0..seconds {
            let (mut kbps, mut longest) = (0, 0);
            for i in 0..30 {
                let us = second * 1_000_000 + i * 33_333;
                let now = t0 + Duration::from_micros(us);
                while let Some(&(at, m)) = coming.front().filter(|(at, _)| *at <= us) {
                    p.received(m, t0 + Duration::from_micros(at));
                    coming.pop_front();
                }
                kbps = p.kbps(limit, now);
                let mut bytes = u64::from(kbps) * 1000 / 8 / 30;
                if keyframe {
                    bytes *= 5;
                }
                match p.pass(keyframe, now) {
                    Pass::Send => {
                        p.sent(us, bytes as usize, now);
                        free_at = free_at.max(us) + bytes * 8000 / u64::from(path(second));
                        longest = longest.max(free_at + 20_000 - us);
                        coming.push_back((free_at + 40_000, us));
                        keyframe = false;
                    }
                    Pass::Drop => {}
                    Pass::DropAndAsk => keyframe = true,
                }
            }
            out.push((kbps, longest / 1000));
        }
        out
    }

    #[cfg(feature = "viewer")]
    #[test]
    fn a_call_follows_a_path_that_slows_and_recovers() {
        let path = |s| if (20..80).contains(&s) { 500 } else { 10_000 };
        let seconds = simulate(1_200, path, 200);
        println!("{seconds:?}");
        let (before, rest) = seconds.split_at(20);
        assert!(before.iter().all(|&(k, ms)| k == 1_200 && ms < 100));
        let (slow, after) = rest.split_at(60);
        assert!(slow.iter().all(|&(_, ms)| ms < 1_500), "never far behind");
        assert!(slow.iter().skip(10).all(|&(k, _)| k <= 700), "{slow:?}");
        assert_eq!(after.last().unwrap().0, 1_200, "back to the full bitrate");
    }

    #[cfg(feature = "viewer")]
    #[test]
    fn a_receiver_that_does_not_acknowledge_is_sent_everything() {
        let t0 = Instant::now();
        let mut p = Pacer::new("test", 1_200, 200);
        for s in 0..60 {
            let now = t0 + Duration::from_secs(s);
            assert_eq!(p.pass(false, now), Pass::Send);
            p.sent(s, 5_000, now);
            assert_eq!(p.kbps(1_200, now), 1_200);
        }
        assert_eq!(p.kbps(500, t0), 500, "the relay's");
    }
}
