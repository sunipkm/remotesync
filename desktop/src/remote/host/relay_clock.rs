//! The relay's time limit on a session.

use std::time::{Duration, Instant};

use crate::remote::wire;

/// Time a session spent on the relay, against [`wire::RELAY_SECONDS`].
#[derive(Default)]
pub(super) struct RelayClock {
    /// Before the current stretch on the relay.
    used: Duration,
    /// Since when the current stretch has run.
    since: Option<Instant>,
    /// What the viewer was last told (seconds left), to tell it again only
    /// when that changes by the minute, or the path changes.
    told: Option<Option<u32>>,
}

/// What the viewer needs to know.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RouteNews {
    /// Through the relay with this much time left, or direct (None).
    Left(Option<u32>),
    TimeUp,
}

impl RelayClock {
    pub(super) fn update(&mut self, relayed: bool, now: Instant) -> Option<RouteNews> {
        match (relayed, self.since) {
            (true, None) => self.since = Some(now),
            (false, Some(since)) => {
                self.used += now.saturating_duration_since(since);
                self.since = None;
            }
            _ => {}
        }
        let used = self.used
            + self
                .since
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
        let limit = Duration::from_secs(u64::from(wire::RELAY_SECONDS));
        if relayed && used >= limit {
            return Some(RouteNews::TimeUp);
        }
        let left = relayed.then(|| (limit - used).as_secs() as u32);
        // Told again on a change of path, and once a minute on the relay
        // (the viewer counts down by itself in between).
        let news = match (self.told, left) {
            (None, None) => None,
            (Some(None), None) => None,
            (Some(Some(was)), Some(now)) if was.div_ceil(60) == now.div_ceil(60) => None,
            _ => Some(RouteNews::Left(left)),
        };
        if news.is_some() {
            self.told = Some(left);
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_time_adds_up_across_stretches_and_ends_the_session() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut c = RelayClock::default();
        assert_eq!(c.update(false, at(0)), None, "direct: nothing to say");
        assert_eq!(c.update(true, at(10)), Some(RouteNews::Left(Some(300))));
        assert_eq!(c.update(true, at(30)), None, "same minute");
        assert_eq!(c.update(true, at(70)), Some(RouteNews::Left(Some(240))));
        assert_eq!(
            c.update(false, at(100)),
            Some(RouteNews::Left(None)),
            "direct again"
        );
        // 90 s used; 210 s more on the relay end it.
        assert_eq!(c.update(true, at(200)), Some(RouteNews::Left(Some(210))));
        assert_eq!(c.update(true, at(409)), Some(RouteNews::Left(Some(1))));
        assert_eq!(c.update(true, at(410)), Some(RouteNews::TimeUp));
    }
}
