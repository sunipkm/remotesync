//! Statistics by the hour (see `crate::stats`).

use anyhow::Result;

use super::{Db, STATS, STATS_EARLIER, all, get, put};

/// Sorts in time order as text.
fn hour_key(hour: i64) -> String {
    format!("{hour:012}")
}

impl Db {
    // ── statistics ──

    pub fn put_stats_hour(&self, h: &crate::stats::Hour) -> Result<()> {
        self.write(|w| put(&mut w.open_table(STATS)?, &hour_key(h.hour), h))
    }

    /// The kept hours, oldest first.
    pub fn stats_hours(&self) -> Result<Vec<crate::stats::Hour>> {
        Ok(self
            .read_all(STATS)?
            .into_iter()
            .filter(|(k, _)| k != STATS_EARLIER)
            .map(|(_, h)| h)
            .collect())
    }

    /// The hours no longer kept, added up (for the cumulative totals).
    pub fn stats_earlier(&self) -> Result<crate::stats::Hour> {
        Ok(self.read(STATS, STATS_EARLIER)?.unwrap_or_default())
    }

    /// Drops the hours before `hour`, adding them to the earlier total.
    pub fn drop_stats_before(&self, hour: i64) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(STATS)?;
            let mut earlier: crate::stats::Hour = get(&t, STATS_EARLIER)?.unwrap_or_default();
            let old: Vec<(String, crate::stats::Hour)> = all::<crate::stats::Hour>(&t)?
                .into_iter()
                .filter(|(k, h)| k != STATS_EARLIER && h.hour < hour)
                .collect();
            if old.is_empty() {
                return Ok(());
            }
            for (k, h) in &old {
                earlier.add(h);
                t.remove(k.as_str())?;
            }
            earlier.hour = 0;
            put(&mut t, STATS_EARLIER, &earlier)
        })
    }
}
