//! Congestion control on iroh's paths: noq's Bbr3, started afresh when a
//! path has more to send after a quiet spell.
//!
//! After a loss, Bbr3 holds its rate under a bound of 0.7 times the rate of
//! that moment, and lifts the bound only when it next probes for more,
//! every 2 to 3 seconds of sending. On a connection that carried little
//! for a while (presence, synchronisation, keep-alives), each loss lowers
//! the bound further: a transfer that starts then is held far below the
//! path's speed until the next probe (measured between two computers on
//! gigabit Ethernet: 13 MB/s for up to 3.6 s, then 117 MB/s). A fresh
//! Bbr3 starts in its startup phase instead, which doubles the rate every
//! round trip from the start. For [`OVERLAP`] after such a start, the
//! earlier Bbr3 runs beside it, and the larger window and rate of the two
//! apply: the fresh one's window starts small, and on a long path a burst
//! (a remote desktop's key frame) would otherwise wait for it to grow.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::RttEstimator;
use noq::congestion::{Bbr3Config, Controller, ControllerFactory, ControllerMetrics};

/// How long a path must have had less to send than it could, for more to
/// send to start Bbr3 afresh.
const QUIET: Duration = Duration::from_secs(1);

/// How long the earlier Bbr3 runs beside a fresh one.
const OVERLAP: Duration = Duration::from_secs(2);

/// Makes [`Restarting`] for each path.
#[derive(Debug, Default)]
pub struct RestartingConfig(Arc<Bbr3Config>);

impl ControllerFactory for RestartingConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Restarting {
            inner: self.0.clone().build(now, mtu),
            config: self.0.clone(),
            mtu,
            quiet_since: Some(now),
            last_sent: None,
            before: None,
        })
    }
}

/// See the module's notes.
#[derive(Debug)]
struct Restarting {
    inner: Box<dyn Controller>,
    config: Arc<Bbr3Config>,
    mtu: u16,
    /// Since when the path has had less to send than it could, if it has.
    quiet_since: Option<Instant>,
    last_sent: Option<Instant>,
    /// The Bbr3 before a fresh start, until when it runs beside it.
    before: Option<(Box<dyn Controller>, Instant)>,
}

impl Restarting {
    /// Whether the path has been quiet for [`QUIET`]: less to send than it
    /// could, or nothing sent at all.
    /// Every Bbr3 running: the current one, and the one before it while it
    /// still runs beside it.
    fn each(&mut self, mut f: impl FnMut(&mut dyn Controller)) {
        f(self.inner.as_mut());
        if let Some((b, _)) = &mut self.before {
            f(b.as_mut());
        }
    }

    fn was_quiet(&self, now: Instant) -> bool {
        self.quiet_since
            .is_some_and(|t| now.saturating_duration_since(t) >= QUIET)
            || self
                .last_sent
                .is_some_and(|t| now.saturating_duration_since(t) >= QUIET)
    }
}

impl Controller for Restarting {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        if self
            .last_sent
            .is_some_and(|t| now.saturating_duration_since(t) >= QUIET)
        {
            // After a silence: quiet since it began.
            self.quiet_since = self.quiet_since.or(self.last_sent);
        }
        self.last_sent = Some(now);
        self.each(|c| c.on_sent(now, bytes, largest_pn));
    }

    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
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
        if app_limited {
            self.quiet_since = self.quiet_since.or(Some(now));
        } else {
            if self.was_quiet(now) {
                // More to send than the window lets out, after a quiet spell:
                // a fresh start, without the bounds of what came before.
                log::debug!("congestion control: a fresh start after a quiet spell");
                let fresh = self.config.clone().build(now, self.mtu);
                let before = std::mem::replace(&mut self.inner, fresh);
                self.before = Some((before, now + OVERLAP));
            }
            self.quiet_since = None;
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
        }
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Restarting {
            inner: self.inner.clone_box(),
            config: self.config.clone(),
            mtu: self.mtu,
            quiet_since: self.quiet_since,
            last_sent: self.last_sent,
            before: self
                .before
                .as_ref()
                .map(|(b, until)| (b.clone_box(), *until)),
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
