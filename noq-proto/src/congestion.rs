//! Logic for controlling the rate at which data is sent

use crate::connection::RttEstimator;
use crate::{Duration, Instant};
use alloc::{boxed::Box, sync::Arc};
use core::any::Any;

mod bbr3;
mod cubic;
mod new_reno;

pub use bbr3::{Bbr3, Bbr3Config};
pub use cubic::{Cubic, CubicConfig};
pub use new_reno::{NewReno, NewRenoConfig};

/// Common interface for different congestion controllers
pub trait Controller: Send + Sync + core::fmt::Debug {
    /// One or more packets were just sent
    #[allow(unused_variables)]
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {}

    /// One packet was just sent
    #[allow(unused_variables)]
    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {}

    /// The connection had data to send but was blocked by the congestion window
    ///
    /// Reports the spec's `C.is_cwnd_limited` signal to the controller: the sender fully utilized
    /// the congestion window at this point in the current round trip.
    fn on_cwnd_limited(&mut self) {}

    /// Packet deliveries were confirmed
    ///
    /// `app_limited` indicates whether the connection was blocked on outgoing
    /// application data prior to receiving these acknowledgements.
    #[allow(unused_variables)]
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
    }

    /// RemoteSync: one packet was just sent, with the highest stream priority among its frames
    /// (`i32::MAX` for a packet with datagrams; `None` for a packet with neither).
    ///
    /// Defaults to [`Self::on_packet_sent`].
    fn on_packet_sent_with_priority(
        &mut self,
        now: Instant,
        bytes: u16,
        pn: u64,
        priority: Option<i32>,
    ) {
        let _ = priority;
        self.on_packet_sent(now, bytes, pn)
    }

    /// RemoteSync: a packet's delivery was confirmed, with its priority as
    /// [`Self::on_packet_sent_with_priority`] received it.
    ///
    /// Defaults to [`Self::on_ack`].
    #[allow(clippy::too_many_arguments)]
    fn on_ack_with_priority(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
        priority: Option<i32>,
    ) {
        let _ = priority;
        self.on_ack(now, sent, bytes, pn, app_limited, rtt)
    }

    /// RemoteSync: whether a packet of `bytes` may be sent now, given the bytes in flight by
    /// priority, and which streams it may carry ([`Admit`]).
    ///
    /// Defaults to the congestion window for every packet, as noq-proto checks it.
    fn admit(&self, in_flight: &InFlightByPriority, bytes: u64) -> Admit {
        if in_flight.total() + bytes <= self.window() {
            Admit::Any
        } else {
            Admit::Blocked
        }
    }

    /// Packets are acked in batches, all with the same `now` argument. This indicates one of those
    /// batches has completed.
    #[allow(unused_variables)]
    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
    }

    /// Packets were deemed lost or marked congested
    ///
    /// `in_persistent_congestion` indicates whether all packets sent within the persistent
    /// congestion threshold period ending when the most recent packet in this batch was sent were
    /// lost.
    /// `lost_bytes` indicates how many bytes were lost. This value will be 0 for ECN triggers.
    /// `largest_lost_pn` indicates the packet number of the packet with the highest packet number
    /// in the congestion event.
    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    );

    /// One packet was just lost
    #[allow(unused_variables)]
    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {}

    /// Packets were incorrectly deemed lost
    ///
    /// This function is called when all packets that were deemed lost (for instance because
    /// of packet reordering) are acknowledged after the congestion event was raised.
    fn on_spurious_congestion_event(&mut self) {}

    /// The known MTU for the current network path has been updated
    fn on_mtu_update(&mut self, new_mtu: u16);

    /// The peer's ACK-frequency parameters have changed
    ///
    /// `ack_eliciting_threshold` is the number of ack-eliciting packets the peer may receive
    /// before being required to send an immediate ACK (per the QUIC ACK frequency extension).
    /// `requested_max_ack_delay` is the maximum delay we asked the peer to wait before sending
    /// an ACK when the threshold hasn't been reached.
    ///
    /// Controllers can use this to refine estimates that depend on peer ACK behavior (e.g.
    /// BBR's offload budget).
    #[allow(unused_variables)]
    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
    }

    /// Number of ack-eliciting bytes that may be in flight
    fn window(&self) -> u64;

    /// Retrieve implementation-specific metrics used to populate connection statistics and `qlog`
    /// traces when they are enabled. This is also used to alter the pacing of the connection with
    /// `pacing_rate` and `send_quantum`.
    fn metrics(&self) -> ControllerMetrics {
        ControllerMetrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: None,
            send_quantum: None,
            bandwidth_estimate: None,
        }
    }

    /// Duplicate the controller's state
    fn clone_box(&self) -> Box<dyn Controller>;

    /// Initial congestion window
    fn initial_window(&self) -> u64;

    /// Returns Self for use in down-casting to extract implementation details
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
}

/// Common congestion controller metrics used both for logging purposes
/// but also to alter the pacing of the connection with
/// `pacing_rate` and `send_quantum`
#[derive(Default)]
#[non_exhaustive]
pub struct ControllerMetrics {
    /// Congestion window (bytes)
    pub congestion_window: u64,
    /// Slow start threshold (bytes)
    pub ssthresh: Option<u64>,
    /// Pacing rate (bytes/s)
    pub pacing_rate: Option<u64>,
    /// Send Quantum (bytes) used to control the size of packet bursts
    pub send_quantum: Option<u64>,
    /// Estimated sustainable path bandwidth (bits/s).
    pub bandwidth_estimate: Option<u64>,
}

/// RemoteSync: the answer of [`Controller::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// A packet may be sent, carrying any stream's data.
    Any,
    /// A packet may be sent, carrying only the data of streams of this priority or higher, and
    /// datagrams.
    AtLeast(i32),
    /// No packet may be sent.
    Blocked,
}

/// RemoteSync: the bytes in flight on a path, by the priority each packet was sent with (see
/// [`Controller::on_packet_sent_with_priority`]).
#[derive(Debug, Clone, Default)]
pub struct InFlightByPriority {
    total: u64,
    /// The bytes of each priority with any in flight; few priorities are in use at once.
    by: alloc::vec::Vec<(Option<i32>, u64)>,
}

impl InFlightByPriority {
    /// All bytes in flight.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// The bytes in flight of packets with priority `priority` or higher.
    pub fn at_least(&self, priority: i32) -> u64 {
        self.by
            .iter()
            .filter(|(p, _)| p.is_some_and(|p| p >= priority))
            .map(|(_, b)| b)
            .sum()
    }

    /// Counts `bytes` sent with `priority` (noq-proto does, for each packet sent).
    pub fn insert(&mut self, priority: Option<i32>, bytes: u64) {
        self.total += bytes;
        match self.by.iter_mut().find(|(p, _)| *p == priority) {
            Some((_, b)) => *b += bytes,
            None => self.by.push((priority, bytes)),
        }
    }

    /// No longer counts `bytes` sent with `priority` (acknowledged, lost or abandoned).
    pub fn remove(&mut self, priority: Option<i32>, bytes: u64) {
        self.total = self.total.saturating_sub(bytes);
        if let Some((_, b)) = self.by.iter_mut().find(|(p, _)| *p == priority) {
            *b = b.saturating_sub(bytes);
        }
        self.by.retain(|(_, b)| *b > 0);
    }
}

/// Constructs controllers on demand
pub trait ControllerFactory {
    /// Construct a fresh `Controller`
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller>;
}

const BASE_DATAGRAM_SIZE: u64 = 1200;
