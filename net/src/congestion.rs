//! Congestion control for what RemoteSync sends over QUIC on local and
//! punched paths: quinn's BBR, with a floor under its window.
//!
//! BBR's window follows what the connection has carried lately. Video, input
//! and small messages come in bursts with pauses between, and quinn's BBR
//! takes them for a slow path: after a quiet spell, or a lost packet with
//! little in flight, the window falls to a few packets. The next burst then
//! waits while it grows again (measured: 0.5 to 3 seconds between two
//! computers whose link had 100 Mbit/s free, a remote desktop's picture
//! standing still). A quiet spell says nothing about the path: the window
//! stays at what a new connection may send at once, unless packets are lost.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Bbr, BbrConfig, Controller, ControllerFactory, ControllerMetrics};
use quinn_proto::RttEstimator;

/// The smallest window, in packets (BBR's own).
const FEWEST_PACKETS: u64 = 4;

/// Makes [`Steady`] for each connection.
#[derive(Debug, Default)]
pub struct SteadyConfig(Arc<BbrConfig>);

impl ControllerFactory for SteadyConfig {
    fn build(self: Arc<Self>, _now: Instant, mtu: u16) -> Box<dyn Controller> {
        let inner = Bbr::new(self.0.clone(), mtu);
        Box::new(Steady {
            floor: Floor::new(inner.initial_window(), mtu),
            inner,
            acked: 0,
            lost: false,
            rtt: Duration::ZERO,
        })
    }
}

/// The least the window is, whatever BBR makes of the traffic.
#[derive(Clone, Debug)]
struct Floor {
    bytes: u64,
    /// What a new connection may send at once: never more than this.
    most: u64,
    least: u64,
    /// When it was last lowered.
    cut: Option<Instant>,
}

impl Floor {
    fn new(initial_window: u64, mtu: u16) -> Floor {
        Floor {
            bytes: initial_window,
            most: initial_window,
            least: FEWEST_PACKETS * u64::from(mtu),
            cut: None,
        }
    }

    /// Packets were lost: less, once a round trip.
    fn lost(&mut self, now: Instant, rtt: Duration) {
        if self
            .cut
            .is_none_or(|at| now.saturating_duration_since(at) > rtt)
        {
            self.cut = Some(now);
            self.bytes = (self.bytes * 7 / 10).max(self.least);
        }
    }

    /// `bytes` arrived, and none were lost: up again.
    fn arrived(&mut self, bytes: u64) {
        self.bytes = (self.bytes + bytes).min(self.most);
    }

    /// Nothing gets through: as little as BBR's least.
    fn collapse(&mut self) {
        self.bytes = self.least;
    }
}

/// See the module's notes.
#[derive(Clone)]
struct Steady {
    inner: Bbr,
    floor: Floor,
    /// Since the last batch of acknowledgements ended.
    acked: u64,
    lost: bool,
    rtt: Duration,
}

impl Controller for Steady {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.acked += bytes;
        self.rtt = rtt.get();
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        let acked = std::mem::take(&mut self.acked);
        if std::mem::take(&mut self.lost) {
            self.floor.lost(now, self.rtt);
        } else {
            self.floor.arrived(acked);
        }
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.lost |= lost_bytes > 0;
        if is_persistent_congestion {
            self.floor.collapse();
        }
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.floor.least = FEWEST_PACKETS * u64::from(new_mtu);
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.inner.window().max(self.floor.bytes)
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.inner.metrics();
        m.congestion_window = self.window();
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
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

    const MTU: u16 = 1200;

    #[test]
    fn the_floor_follows_losses_not_quiet() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let rtt = Duration::from_millis(10);
        let mut f = Floor::new(240_000, MTU);
        f.arrived(60);
        assert_eq!(f.bytes, 240_000, "no more than a new connection's");
        f.lost(at(0), rtt);
        assert_eq!(f.bytes, 168_000);
        f.lost(at(5), rtt);
        assert_eq!(f.bytes, 168_000, "once a round trip");
        f.arrived(2_000);
        assert_eq!(f.bytes, 170_000, "and up with what arrives");
        for n in 1..40 {
            f.lost(at(n * 20), rtt);
        }
        assert_eq!(f.bytes, 4_800, "never less than four packets");
        f.arrived(1_000_000);
        f.collapse();
        assert_eq!(f.bytes, 4_800);
    }

    #[test]
    fn a_new_connections_window_is_bbrs() {
        let c = Arc::new(SteadyConfig::default()).build(Instant::now(), MTU);
        assert_eq!(c.window(), c.initial_window());
    }
}
