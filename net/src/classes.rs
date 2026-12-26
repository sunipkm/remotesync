//! Congestion control by traffic class (see [`crate::transport::Class`]):
//! one Bbr3 model of the path, with room for each class.
//!
//! - **Instrument and Bulk** share the congestion window, Instrument first
//!   (the streams' priorities decide which goes into each packet).
//!   Bbr3 starts afresh when they have more to send than the window lets
//!   out after [`QUIET`] without sending any of their data, whatever
//!   real-time or interactive traffic continued meanwhile: a transfer after
//!   an idle spell reaches the path's speed at once (see `restart.rs`, from
//!   which this follows), and a remote desktop's keyframe never starts Bbr3
//!   afresh. For [`OVERLAP`] after such a start, the earlier Bbr3 runs
//!   beside the fresh one, and the larger window and rate of the two apply.
//! - **Real-time and Interactive** go first within the window: while either
//!   sent data within [`FOREGROUND_RECENT`], Instrument and Bulk leave a
//!   quarter of the window free for them ([`Classes::reserve`]), so a
//!   transfer filling the window does not hold back a frame, a keystroke or
//!   a path's probes. Nothing goes beyond the window: the path's bottleneck
//!   queues every packet alike, and data beyond the window only lengthens
//!   that queue (measured: real-time admitted beyond the window, by 80 % of
//!   the bandwidth-delay product, waited up to 17 s behind bulk data
//!   through an emulated path of 60 Mbit/s).
//! - Losses and acknowledgements of every class reach the Bbr3 model, and
//!   pacing is Bbr3's, for every class.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::RttEstimator;
use noq::congestion::{
    Admit, Bbr3Config, Controller, ControllerFactory, ControllerMetrics, InFlightByPriority,
};

use crate::transport::Class;

/// How long Instrument and Bulk must have sent nothing, for more of theirs
/// than the window lets out to start Bbr3 afresh.
const QUIET: Duration = Duration::from_secs(1);

/// How long the earlier Bbr3 runs beside a fresh one.
const OVERLAP: Duration = Duration::from_secs(2);

/// Real-time or Interactive data sent this recently: Instrument and Bulk
/// leave room in the window for them.
const FOREGROUND_RECENT: Duration = Duration::from_secs(1);

/// The least room left for Real-time and Interactive, in packets.
const RESERVE_PACKETS: u64 = 16;

/// Makes [`Classes`] for each path.
#[derive(Debug, Default)]
pub struct ClassesConfig(Arc<Bbr3Config>);

impl ControllerFactory for ClassesConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Classes {
            inner: self.0.clone().build(now, mtu),
            config: self.0.clone(),
            mtu,
            before: None,
            remainder_sent: None,
            after_quiet: false,
            foreground_sent: None,
        })
    }
}

/// See the module's notes.
#[derive(Debug)]
struct Classes {
    inner: Box<dyn Controller>,
    config: Arc<Bbr3Config>,
    mtu: u16,
    /// The Bbr3 before a fresh start, until when it runs beside it.
    before: Option<(Box<dyn Controller>, Instant)>,
    /// When Instrument or Bulk data was last sent.
    remainder_sent: Option<Instant>,
    /// Instrument or Bulk data was sent after [`QUIET`] without, and Bbr3
    /// has not started afresh since.
    after_quiet: bool,
    /// When Real-time or Interactive data was last sent.
    foreground_sent: Option<Instant>,
}

/// Whether a packet of `priority` counts as Instrument or Bulk.
fn remainder(priority: Option<i32>) -> bool {
    priority.is_some_and(|p| p < Class::Interactive.priority())
}

impl Classes {
    /// Every Bbr3 running: the current one, and the one before it while it
    /// still runs beside it.
    fn each(&mut self, mut f: impl FnMut(&mut dyn Controller)) {
        f(self.inner.as_mut());
        if let Some((b, _)) = &mut self.before {
            f(b.as_mut());
        }
    }

    /// The room Instrument and Bulk leave in the window, for Real-time and
    /// Interactive: a quarter of the window (at least [`RESERVE_PACKETS`],
    /// at most half), while either sent data within [`FOREGROUND_RECENT`].
    fn reserve(&self, now: Instant) -> u64 {
        let recent = self
            .foreground_sent
            .is_some_and(|t| now.saturating_duration_since(t) < FOREGROUND_RECENT);
        if !recent {
            return 0;
        }
        let window = self.window();
        (window / 4)
            .max(RESERVE_PACKETS * u64::from(self.mtu))
            .min(window / 2)
    }
}

impl Controller for Classes {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.each(|c| c.on_sent(now, bytes, largest_pn));
    }

    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.on_packet_sent_with_priority(now, bytes, pn, None);
    }

    fn on_packet_sent_with_priority(
        &mut self,
        now: Instant,
        bytes: u16,
        pn: u64,
        priority: Option<i32>,
    ) {
        if priority.is_some_and(|p| p >= Class::Interactive.priority()) {
            self.foreground_sent = Some(now);
        }
        if remainder(priority) {
            if self
                .remainder_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= QUIET)
            {
                self.after_quiet = true;
            }
            self.remainder_sent = Some(now);
        }
        self.each(|c| c.on_packet_sent(now, bytes, pn));
    }

    fn on_cwnd_limited(&mut self) {
        self.each(|c| c.on_cwnd_limited());
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.on_ack_with_priority(now, sent, bytes, pn, app_limited, rtt, None);
    }

    fn on_ack_with_priority(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
        _priority: Option<i32>,
    ) {
        self.each(|c| c.on_ack(now, sent, bytes, pn, app_limited, rtt));
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        if self.before.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.before = None;
        }
        // More of Instrument or Bulk to send than the window lets out, in a
        // burst that began after a quiet spell of theirs: a fresh start,
        // without the bounds of what came before. (The window held back
        // something else, a keyframe say, when they sent nothing lately.)
        let remainder_now = self
            .remainder_sent
            .is_some_and(|t| now.saturating_duration_since(t) < QUIET);
        if !app_limited && self.after_quiet && remainder_now {
            log::debug!("congestion control: a fresh start after a quiet spell of transfers");
            let fresh = self.config.clone().build(now, self.mtu);
            let before = std::mem::replace(&mut self.inner, fresh);
            self.before = Some((before, now + OVERLAP));
            self.after_quiet = false;
        }
        self.each(|c| c.on_end_acks(now, in_flight, app_limited, largest_packet_num_acked));
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    ) {
        self.each(|c| {
            c.on_congestion_event(
                now,
                sent,
                is_persistent_congestion,
                is_ecn,
                lost_bytes,
                largest_lost_pn,
            )
        });
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        self.each(|c| c.on_packet_lost(lost_bytes, pn, now));
    }

    fn on_spurious_congestion_event(&mut self) {
        self.each(|c| c.on_spurious_congestion_event());
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu;
        self.each(|c| c.on_mtu_update(new_mtu));
    }

    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
        self.each(|c| c.on_ack_frequency_update(ack_eliciting_threshold, requested_max_ack_delay));
    }

    fn admit(&self, in_flight: &InFlightByPriority, bytes: u64) -> Admit {
        let after = in_flight.total() + bytes;
        let window = self.window();
        if after > window {
            return Admit::Blocked;
        }
        if after + self.reserve(Instant::now()) <= window {
            return Admit::Any;
        }
        Admit::AtLeast(Class::Interactive.priority())
    }

    fn window(&self) -> u64 {
        match &self.before {
            Some((b, _)) => self.inner.window().max(b.window()),
            None => self.inner.window(),
        }
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.inner.metrics();
        if let Some((b, _)) = &self.before {
            let earlier = b.metrics();
            m.congestion_window = m.congestion_window.max(earlier.congestion_window);
            m.pacing_rate = match (m.pacing_rate, earlier.pacing_rate) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (x, y) => x.or(y),
            };
            m.bandwidth_estimate = match (m.bandwidth_estimate, earlier.bandwidth_estimate) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (x, y) => x.or(y),
            };
        }
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Classes {
            inner: self.inner.clone_box(),
            config: self.config.clone(),
            mtu: self.mtu,
            before: self
                .before
                .as_ref()
                .map(|(b, until)| (b.clone_box(), *until)),
            remainder_sent: self.remainder_sent,
            after_quiet: self.after_quiet,
            foreground_sent: self.foreground_sent,
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priority(c: Class) -> Option<i32> {
        Some(c.priority())
    }

    fn classes(now: Instant) -> Classes {
        Classes {
            inner: Arc::new(Bbr3Config::default()).build(now, 1200),
            config: Arc::default(),
            mtu: 1200,
            before: None,
            remainder_sent: None,
            after_quiet: false,
            foreground_sent: None,
        }
    }

    #[test]
    fn real_time_goes_first_within_the_window() {
        let now = Instant::now();
        let mut c = classes(now);
        let window = c.window();
        let interactive = Admit::AtLeast(Class::Interactive.priority());
        // Nothing goes beyond the window.
        let mut full = InFlightByPriority::default();
        full.insert(priority(Class::Bulk), window);
        assert_eq!(c.admit(&full, 1200), Admit::Blocked);
        // Without real-time traffic lately, bulk may fill the window.
        let mut most = InFlightByPriority::default();
        most.insert(priority(Class::Bulk), window - 2400);
        assert_eq!(c.admit(&most, 1200), Admit::Any);
        // With it, bulk leaves room, which real-time may use.
        c.on_packet_sent_with_priority(now, 1200, 1, priority(Class::RealTime));
        assert_eq!(c.admit(&most, 1200), interactive);
        assert_eq!(c.admit(&InFlightByPriority::default(), 1200), Admit::Any);
    }

    #[test]
    fn a_keyframe_does_not_start_afresh_but_a_transfer_after_quiet_does() {
        let t0 = Instant::now();
        let mut c = classes(t0);
        // Real-time only, held back by the window: no fresh start.
        for i in 0..100 {
            let at = t0 + Duration::from_millis(33 * i);
            c.on_packet_sent_with_priority(at, 1200, i, priority(Class::RealTime));
            c.on_end_acks(at, 0, false, None);
        }
        assert!(c.before.is_none());
        // A transfer after a quiet spell, held back: a fresh start, once.
        let at = t0 + Duration::from_secs(10);
        c.on_packet_sent_with_priority(at, 1200, 200, priority(Class::Bulk));
        c.on_end_acks(at, 0, false, None);
        assert!(c.before.is_some());
        assert!(!c.after_quiet);
    }
}
