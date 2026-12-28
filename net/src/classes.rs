//! Congestion control by traffic class (see [`crate::transport::Class`]):
//! noq's Cubic, with room in its window for each class.
//!
//! - **Real-time and Interactive** go first within the window: Instrument
//!   and Bulk leave room in it for what they send ([`Classes::reserve`]:
//!   their peak rate over [`BUCKET`]s of the last [`PEAK_SPAN`], for a round
//!   trip, with a quarter more), so a transfer filling the window does not
//!   hold back a frame, a keystroke or a path's probes, and a few small
//!   messages (a latency measurement's) take little of a transfer's room.
//!   The streams' priorities send them first.
//! - **Instrument and Bulk** share the rest of the window, Instrument
//!   first.
//! - Nothing goes beyond the window: the path's bottleneck queues every
//!   packet alike, and data beyond the window only lengthens that queue
//!   (measured: real-time admitted beyond the window, by 80 % of the
//!   bandwidth-delay product, waited up to 17 s behind bulk data through an
//!   emulated path of 60 Mbit/s).
//! - **Cubic, not Bbr3**: from a Linux host to a Mac, the same controller on
//!   noq's Bbr3 (experimental) kept a standing queue of about 350 ms (the
//!   shortest acknowledgement of a remote desktop's frames took 362 ms, on
//!   a path of 18 ms), and frames stalled for 1 to 5 s; Cubic ran the same
//!   session without a stall.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::RttEstimator;
use noq::congestion::{
    Admit, Controller, ControllerFactory, ControllerMetrics, CubicConfig, InFlightByPriority,
};

use crate::transport::Class;

/// Real-time and Interactive data is counted in spans of this, for its rate.
const BUCKET: Duration = Duration::from_millis(100);

/// The span over which the peak rate of Real-time and Interactive data is
/// kept (a keyframe every few seconds keeps its room).
const PEAK_SPAN: Duration = Duration::from_secs(2);

/// Packets left for Real-time and Interactive besides their rate's room,
/// while they send.
const RESERVE_PACKETS: u64 = 4;

/// Makes [`Classes`] for each path.
#[derive(Debug, Default)]
pub struct ClassesConfig(Arc<CubicConfig>);

impl ControllerFactory for ClassesConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Classes {
            inner: self.0.clone().build(now, mtu),
            mtu,
            foreground: Foreground::default(),
            srtt: None,
        })
    }
}

/// The rate at which Real-time and Interactive data is sent: the bytes of
/// the current [`BUCKET`], and the most of any bucket within [`PEAK_SPAN`].
#[derive(Debug, Clone, Copy, Default)]
struct Foreground {
    bucket_start: Option<Instant>,
    bucket_bytes: u64,
    peak: u64,
    peak_at: Option<Instant>,
}

impl Foreground {
    fn sent(&mut self, now: Instant, bytes: u64) {
        if self
            .bucket_start
            .is_none_or(|t| now.saturating_duration_since(t) >= BUCKET)
        {
            self.close(now);
            self.bucket_start = Some(now);
            self.bucket_bytes = 0;
        }
        self.bucket_bytes += bytes;
    }

    /// The bucket ends: its bytes become the peak if more, or if the peak
    /// is older than [`PEAK_SPAN`].
    fn close(&mut self, now: Instant) {
        let stale = self
            .peak_at
            .is_none_or(|t| now.saturating_duration_since(t) >= PEAK_SPAN);
        if self.bucket_bytes > 0 && (stale || self.bucket_bytes >= self.peak) {
            self.peak = self.bucket_bytes;
            self.peak_at = Some(now);
        } else if stale {
            self.peak = 0;
            self.peak_at = None;
        }
    }

    /// The most bytes in a bucket lately, the current one included; 0 when
    /// nothing was sent within [`PEAK_SPAN`].
    fn per_bucket(&self, now: Instant) -> u64 {
        let current = match self.bucket_start {
            Some(t) if now.saturating_duration_since(t) < PEAK_SPAN => self.bucket_bytes,
            _ => 0,
        };
        let peak = match self.peak_at {
            Some(t) if now.saturating_duration_since(t) < PEAK_SPAN => self.peak,
            _ => 0,
        };
        current.max(peak)
    }
}

/// See the module's notes.
#[derive(Debug)]
struct Classes {
    inner: Box<dyn Controller>,
    mtu: u16,
    /// The rate of Real-time and Interactive data.
    foreground: Foreground,
    /// The smoothed round trip.
    srtt: Option<Duration>,
}

impl Classes {
    /// The room Instrument and Bulk leave in the window, for Real-time and
    /// Interactive: their peak rate for a round trip, a quarter more, and
    /// [`RESERVE_PACKETS`], at most half the window; none when they sent
    /// nothing within [`PEAK_SPAN`].
    fn reserve(&self, now: Instant) -> u64 {
        let per_bucket = self.foreground.per_bucket(now);
        if per_bucket == 0 {
            return 0;
        }
        let rtt = self.srtt.unwrap_or(BUCKET);
        let for_rtt = (u128::from(per_bucket) * rtt.as_micros() / BUCKET.as_micros())
            .min(u128::from(u64::MAX)) as u64;
        (for_rtt / 4 * 5 + RESERVE_PACKETS * u64::from(self.mtu)).min(self.window() / 2)
    }
}

impl Controller for Classes {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.inner.on_sent(now, bytes, largest_pn);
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
            self.foreground.sent(now, u64::from(bytes));
        }
        self.inner.on_packet_sent(now, bytes, pn);
    }

    fn on_cwnd_limited(&mut self) {
        self.inner.on_cwnd_limited();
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
        self.srtt = Some(rtt.get());
        self.inner.on_ack(now, sent, bytes, pn, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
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
        self.inner.on_congestion_event(
            now,
            sent,
            is_persistent_congestion,
            is_ecn,
            lost_bytes,
            largest_lost_pn,
        );
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        self.inner.on_packet_lost(lost_bytes, pn, now);
    }

    fn on_spurious_congestion_event(&mut self) {
        self.inner.on_spurious_congestion_event();
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu;
        self.inner.on_mtu_update(new_mtu);
    }

    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
        self.inner
            .on_ack_frequency_update(ack_eliciting_threshold, requested_max_ack_delay);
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
        self.inner.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Classes {
            inner: self.inner.clone_box(),
            mtu: self.mtu,
            foreground: self.foreground,
            srtt: self.srtt,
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
            inner: Arc::new(CubicConfig::default()).build(now, 1200),
            mtu: 1200,
            foreground: Foreground::default(),
            srtt: None,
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
    fn the_room_left_follows_what_real_time_and_interactive_send() {
        let t0 = Instant::now();
        let mut c = classes(t0);
        let packets = |n: u64| n * 1200;
        assert_eq!(c.reserve(t0), 0);
        // A latency measurement's small message: little room.
        c.on_packet_sent_with_priority(t0, 60, 1, priority(Class::Interactive));
        assert_eq!(c.reserve(t0), 60 / 4 * 5 + packets(4));
        // A keyframe's burst: up to half the window.
        for pn in 2..700 {
            c.on_packet_sent_with_priority(t0, 1200, pn, priority(Class::RealTime));
        }
        assert_eq!(c.reserve(t0), c.window() / 2);
        // Kept for the peak's span, then none.
        let later = t0 + Duration::from_millis(500);
        c.on_packet_sent_with_priority(later, 60, 800, priority(Class::Interactive));
        assert_eq!(c.reserve(later), c.window() / 2);
        assert_eq!(c.reserve(t0 + Duration::from_secs(3)), 0);
    }
}
