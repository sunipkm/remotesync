//! Traffic classes, and telling a heavy stream from a light one.

use std::time::Instant;

/// A stream's traffic class: the order in which the streams of one
/// connection are sent when it has more to send than its window admits.
/// Each class is a QUIC stream priority, sent highest first; streams of one
/// class take turns. The values leave room for a class between two of
/// them, or below [`Class::Bulk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Remote desktop, calls, keyboard and mouse: late data is worth less
    /// than dropped data.
    RealTime,
    /// Small exchanges that someone waits for: SSH, chat, presence,
    /// control.
    Interactive,
    /// Instruments' streams of records and files, ahead of other data.
    Instrument,
    /// Transfers and synchronization: throughput. A stream starts in it.
    Bulk,
}

impl Class {
    /// Its QUIC stream priority.
    pub const fn priority(self) -> i32 {
        match self {
            Class::RealTime => i32::MAX,
            Class::Interactive => 10_000,
            Class::Instrument => 1_000,
            Class::Bulk => 99,
        }
    }
}

/// What an interactive stream may send at once and stay interactive (see
/// [`Stream::yield_when_heavy`](super::Stream::yield_when_heavy)): a terminal's screens, a page.
pub(super) const LIGHT_BURST: u64 = 1 << 20;
/// And steadily, in bytes a second (1 Mbit/s).
const LIGHT_RATE: u64 = 125_000;

/// Tells an interactive stream (typing) from one that carries bulk data (a
/// file copied over SSH) by what it sends: an allowance of [`LIGHT_BURST`]
/// that refills at [`LIGHT_RATE`]. Used up, the stream is heavy, until half
/// of it is back (some 4 s of near silence).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Meter {
    left: u64,
    at: Instant,
    heavy: bool,
}

impl Meter {
    pub(super) fn new(now: Instant) -> Meter {
        Meter {
            left: LIGHT_BURST,
            at: now,
            heavy: false,
        }
    }

    /// `bytes` were sent: the class the stream changes to, if it does.
    pub(super) fn sent(&mut self, bytes: u64, now: Instant) -> Option<Class> {
        let ms = now.saturating_duration_since(self.at).as_millis();
        let back = u64::try_from(ms)
            .unwrap_or(u64::MAX)
            .saturating_mul(LIGHT_RATE)
            / 1000;
        // (Kept until it makes a byte: many small writes in a row.)
        if back > 0 {
            self.left = self.left.saturating_add(back).min(LIGHT_BURST);
            self.at = now;
        }
        let light_again = self.heavy && self.left >= LIGHT_BURST / 2;
        self.left = self.left.saturating_sub(bytes);
        if !self.heavy && self.left == 0 {
            self.heavy = true;
            Some(Class::Bulk)
        } else if light_again && self.left > 0 {
            self.heavy = false;
            Some(Class::Interactive)
        } else {
            None
        }
    }
}
