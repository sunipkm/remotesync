//! A transfer's progress: counters, rate, and cancellation.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::Abort;
use crate::Locked;

/// Live progress for one transfer, shared with the UI.
#[derive(Default)]
pub struct Progress {
    pub total_files: AtomicU64,
    pub total_bytes: AtomicU64,
    pub done_files: AtomicU64,
    pub done_bytes: AtomicU64,
    pub current: Mutex<String>,
    pub cancelled: AtomicBool,
    /// When data started flowing, and when the transfer ended.
    span: Mutex<(Option<Instant>, Option<Instant>)>,
    /// Recent (time, done_bytes) samples for the live rate.
    samples: Mutex<VecDeque<(Instant, u64)>>,
}

/// Window for the live transfer rate: long enough to smooth over bursts
/// (per-file setup, delta computation), short enough to track changes.
const RATE_WINDOW: Duration = Duration::from_secs(3);

impl Progress {
    pub fn mark_started(&self) {
        let mut span = self.span.locked();
        if span.0.is_none() {
            span.0 = Some(Instant::now());
        }
    }

    pub fn mark_ended(&self) {
        self.span.locked().1 = Some(Instant::now());
    }

    /// Current rate in bytes/s over the last few seconds. `None` until
    /// there's enough history to say. Call it regularly (each UI frame or
    /// progress tick): calls are what record the samples.
    pub fn rate(&self) -> Option<f64> {
        let now = Instant::now();
        let done = self.done_bytes.load(Ordering::Relaxed);
        let mut q = self.samples.locked();
        if q.back()
            .is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(200))
        {
            q.push_back((now, done));
        }
        while q.len() > 2
            && q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
        {
            q.pop_front();
        }
        let (t0, b0) = *q.front()?;
        let dt = now.duration_since(t0).as_secs_f64();
        if dt < 0.5 {
            return None;
        }
        Some(done.saturating_sub(b0) as f64 / dt)
    }

    /// Estimated time left at the current rate.
    pub fn eta(&self) -> Option<Duration> {
        let rate = self.rate()?;
        if rate < 1.0 {
            return None;
        }
        let left = self
            .total_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(self.done_bytes.load(Ordering::Relaxed));
        Some(Duration::from_secs_f64(left as f64 / rate))
    }

    /// Average rate over the whole transfer, once it has ended.
    pub fn average_rate(&self) -> Option<f64> {
        let (Some(start), Some(end)) = *self.span.locked() else {
            return None;
        };
        let secs = end.duration_since(start).as_secs_f64();
        (secs > 0.05).then(|| self.done_bytes.load(Ordering::Relaxed) as f64 / secs)
    }

    /// How long data was flowing (start to end, or to now).
    pub fn elapsed(&self) -> Option<Duration> {
        let (start, end) = *self.span.locked();
        Some(end.unwrap_or_else(Instant::now).duration_since(start?))
    }

    pub(super) fn set_current(&self, s: &str) {
        *self.current.locked() = s.to_string();
    }
    pub(super) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(Abort::Local.into());
        }
        Ok(())
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    pub(super) async fn wait_cancelled(&self) {
        while !self.is_cancelled() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    pub fn fraction(&self) -> f32 {
        let total = self.total_bytes.load(Ordering::Relaxed);
        if total == 0 {
            let tf = self.total_files.load(Ordering::Relaxed);
            if tf == 0 {
                return 0.0;
            }
            return self.done_files.load(Ordering::Relaxed) as f32 / tf as f32;
        }
        (self.done_bytes.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32
    }
}
