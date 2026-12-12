//! Logging: env_logger as usual (to the journal under systemd), plus the
//! latest lines kept in memory for the admin screen.

use remotesync_net::Locked;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use crate::admin::LogLine;

const KEEP: usize = 500;

struct Tee {
    inner: env_logger::Logger,
    lines: Mutex<VecDeque<LogLine>>,
}

static LOG: OnceLock<&'static Tee> = OnceLock::new();

/// Installs the logger: `RUST_LOG`, or `default_filter` when unset.
pub fn init(default_filter: &str) {
    let inner =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_filter))
            .build();
    let max = inner.filter();
    let tee: &'static Tee = Box::leak(Box::new(Tee {
        inner,
        lines: Mutex::new(VecDeque::with_capacity(KEEP)),
    }));
    if log::set_logger(tee).is_ok() {
        log::set_max_level(max);
        let _ = LOG.set(tee);
    }
}

/// The latest lines, oldest first (empty if [`init`] wasn't called).
pub fn recent() -> Vec<LogLine> {
    LOG.get()
        .map(|t| t.lines.locked().iter().cloned().collect())
        .unwrap_or_default()
}

impl log::Log for Tee {
    fn enabled(&self, m: &log::Metadata) -> bool {
        self.inner.enabled(m)
    }

    fn log(&self, record: &log::Record) {
        if !self.inner.matches(record) {
            return;
        }
        let target = record.target();
        let text = if target.starts_with("remotesync_server") {
            record.args().to_string()
        } else {
            format!("{target}: {}", record.args())
        };
        {
            let mut l = self.lines.locked();
            if l.len() == KEEP {
                l.pop_front();
            }
            l.push_back(LogLine {
                ms: crate::db::now_ms(),
                level: record.level().to_string(),
                text,
            });
        }
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}
