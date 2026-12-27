//! Server statistics, for the admin only (the TUI's Stats tab and
//! `remotesync-server stats`): how much the relay carried, how many
//! connections, sign-ins and introductions, and the machine's load.
//!
//! Totals only, by design: nothing here says who (no accounts, device keys
//! or addresses). A sampler adds what happened each minute to the current
//! hour's totals; hours are kept for [`KEEP_HOURS`], then added to one
//! earlier total (for the cumulative column).

use remotesync_net::Locked;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 90 days of hourly totals.
pub const KEEP_HOURS: i64 = 90 * 24;
const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// Hours sent to the admin screen (for its charts).
pub const RECENT_HOURS: usize = 48;

/// One hour's totals (or a sum of hours, see [`Hour::add`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hour {
    /// Hours since 1970 (UTC).
    pub hour: i64,
    /// Bytes devices sent through the relay, and bytes it delivered.
    pub relay_in: u64,
    pub relay_out: u64,
    pub relay_packets: u64,
    /// Packets the relay couldn't deliver (recipient gone or too slow).
    pub relay_dropped: u64,
    /// Devices' connections to the API (each app and CLI run opens one).
    pub connections: u64,
    pub sign_ins: u64,
    /// Devices introduced to each other (to connect directly or by relay).
    pub introductions: u64,
    /// Devices signed in with an enrollment key.
    pub enrollments: u64,
    /// Most devices online at once, and most on the relay at once.
    pub peak_devices: u32,
    pub peak_relay: u32,
    /// Highest 1-minute load average, and most memory in use (bytes).
    pub load_max: f32,
    pub mem_used_max: u64,
}

impl Hour {
    /// Adds `o`: counts add up, peaks keep the higher.
    pub fn add(&mut self, o: &Hour) {
        self.relay_in += o.relay_in;
        self.relay_out += o.relay_out;
        self.relay_packets += o.relay_packets;
        self.relay_dropped += o.relay_dropped;
        self.connections += o.connections;
        self.sign_ins += o.sign_ins;
        self.introductions += o.introductions;
        self.enrollments += o.enrollments;
        self.peak_devices = self.peak_devices.max(o.peak_devices);
        self.peak_relay = self.peak_relay.max(o.peak_relay);
        self.load_max = self.load_max.max(o.load_max);
        self.mem_used_max = self.mem_used_max.max(o.mem_used_max);
    }

    pub fn sum<'a>(hours: impl Iterator<Item = &'a Hour>) -> Hour {
        let mut t = Hour::default();
        for h in hours {
            t.add(h);
        }
        t
    }
}

/// The machine, now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct System {
    pub load: [f32; 3],
    pub cpus: u32,
    pub mem_total: u64,
    pub mem_available: u64,
    /// This server process's memory.
    pub rss: u64,
    pub uptime_s: u64,
    /// The database's file system, and the database file.
    pub disk_total: u64,
    pub disk_free: u64,
    pub db_bytes: u64,
}

/// What the admin screen and `stats` show.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    pub system: System,
    /// Devices online and relay clients right now.
    pub devices_now: u32,
    pub relay_now: u32,
    /// The last [`RECENT_HOURS`] hours, oldest first, this hour last (so
    /// far).
    pub recent: Vec<Hour>,
    pub day: Hour,
    pub month: Hour,
    /// Since this server process started.
    pub since_start: Hour,
    /// Since the server was set up (its database).
    pub cumulative: Hour,
}

/// Counted where things happen (see `App`).
#[derive(Debug, Default)]
pub struct Counters {
    pub connections: AtomicU64,
    pub sign_ins: AtomicU64,
    pub introductions: AtomicU64,
    pub enrollments: AtomicU64,
}

impl Counters {
    pub fn bump(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// Everything counted so far by this process (monotonic).
#[derive(Debug, Clone, Copy, Default)]
struct Totals {
    relay_in: u64,
    relay_out: u64,
    relay_packets: u64,
    relay_dropped: u64,
    connections: u64,
    sign_ins: u64,
    introductions: u64,
    enrollments: u64,
}

pub struct Stats {
    pub counters: Counters,
    relay: OnceLock<Arc<iroh_relay::server::Metrics>>,
    /// Counted totals at the last sample.
    last: Mutex<Totals>,
    /// Kept hours, oldest first; the last one is the current hour.
    hours: Mutex<Vec<Hour>>,
    /// Peaks since the process started.
    peaks: Mutex<Hour>,
    /// The hours no longer kept, added up.
    earlier: Mutex<Hour>,
}

pub fn hour_now() -> i64 {
    crate::db::now_ms().div_euclid(3_600_000)
}

impl Stats {
    /// With the hours kept in the database, and the earlier ones' sum.
    pub fn new(kept: Vec<Hour>, earlier: Hour) -> Stats {
        Stats {
            counters: Counters::default(),
            relay: OnceLock::new(),
            last: Mutex::new(Totals::default()),
            hours: Mutex::new(kept),
            peaks: Mutex::new(Hour::default()),
            earlier: Mutex::new(earlier),
        }
    }

    /// The relay's own counters (bytes, packets, clients).
    pub fn set_relay(&self, m: Arc<iroh_relay::server::Metrics>) {
        let _ = self.relay.set(m);
    }

    fn totals(&self) -> Totals {
        let c = &self.counters;
        let mut t = Totals {
            connections: c.connections.load(Ordering::Relaxed),
            sign_ins: c.sign_ins.load(Ordering::Relaxed),
            introductions: c.introductions.load(Ordering::Relaxed),
            enrollments: c.enrollments.load(Ordering::Relaxed),
            ..Default::default()
        };
        if let Some(m) = self.relay.get() {
            t.relay_in = m.bytes_recv.get();
            t.relay_out = m.bytes_sent.get();
            t.relay_packets = m.send_packets_recv.get();
            t.relay_dropped =
                m.send_packets_dropped.get() + m.send_packets_dropped_recipient_queue.get();
        }
        t
    }

    /// Relay clients connected now.
    pub fn relay_now(&self) -> u32 {
        self.relay
            .get()
            .map(|m| m.accepts.get().saturating_sub(m.disconnects.get()) as u32)
            .unwrap_or(0)
    }

    /// Adds what happened since the last sample to the current hour.
    /// Returns the hour to save, and hours older than [`KEEP_HOURS`] to
    /// drop (none, or the cutoff).
    pub fn sample(&self, devices_now: u32, system: &System) -> (Hour, Option<i64>) {
        let now = self.totals();
        let d = {
            let mut last = self.last.locked();
            let d = Totals {
                relay_in: now.relay_in.saturating_sub(last.relay_in),
                relay_out: now.relay_out.saturating_sub(last.relay_out),
                relay_packets: now.relay_packets.saturating_sub(last.relay_packets),
                relay_dropped: now.relay_dropped.saturating_sub(last.relay_dropped),
                connections: now.connections.saturating_sub(last.connections),
                sign_ins: now.sign_ins.saturating_sub(last.sign_ins),
                introductions: now.introductions.saturating_sub(last.introductions),
                enrollments: now.enrollments.saturating_sub(last.enrollments),
            };
            *last = now;
            d
        };
        let minute = Hour {
            hour: hour_now(),
            relay_in: d.relay_in,
            relay_out: d.relay_out,
            relay_packets: d.relay_packets,
            relay_dropped: d.relay_dropped,
            connections: d.connections,
            sign_ins: d.sign_ins,
            introductions: d.introductions,
            enrollments: d.enrollments,
            peak_devices: devices_now,
            peak_relay: self.relay_now(),
            load_max: system.load[0],
            mem_used_max: system.mem_total.saturating_sub(system.mem_available),
        };
        self.peaks.locked().add(&Hour { hour: 0, ..minute });
        let mut hours = self.hours.locked();
        let mut dropped = None;
        let current = match hours.last_mut() {
            Some(h) if h.hour == minute.hour => {
                h.add(&minute);
                *h
            }
            _ => {
                hours.push(minute);
                let cutoff = minute.hour - KEEP_HOURS;
                if hours.first().is_some_and(|h| h.hour < cutoff) {
                    let mut earlier = self.earlier.locked();
                    for h in hours.iter().filter(|h| h.hour < cutoff) {
                        earlier.add(h);
                    }
                    hours.retain(|h| h.hour >= cutoff);
                    dropped = Some(cutoff);
                }
                minute
            }
        };
        (current, dropped)
    }

    pub fn view(&self, devices_now: u32, system: System) -> View {
        let hours = self.hours.locked();
        let now = hour_now();
        let within = |n: i64| hours.iter().filter(move |h| h.hour > now - n);
        let t = self.totals();
        let peaks = *self.peaks.locked();
        let mut cumulative = *self.earlier.locked();
        for h in hours.iter() {
            cumulative.add(h);
        }
        cumulative.hour = 0;
        View {
            system,
            devices_now,
            relay_now: self.relay_now(),
            recent: within(RECENT_HOURS as i64).copied().collect(),
            day: Hour::sum(within(24)),
            month: Hour::sum(within(24 * 30)),
            since_start: Hour {
                relay_in: t.relay_in,
                relay_out: t.relay_out,
                relay_packets: t.relay_packets,
                relay_dropped: t.relay_dropped,
                connections: t.connections,
                sign_ins: t.sign_ins,
                introductions: t.introductions,
                enrollments: t.enrollments,
                ..peaks
            },
            cumulative,
        }
    }
}

/// Runs the sampler: every minute, into the current hour, saved.
pub fn spawn_sampler(app: Arc<crate::App>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let system = system(&app.cfg.database);
            let (hour, dropped) = app.stats.sample(app.devices_online(), &system);
            if let Err(e) = app.db.put_stats_hour(&hour) {
                log::warn!("saving statistics: {e:#}");
            }
            if let Some(cutoff) = dropped
                && let Err(e) = app.db.drop_stats_before(cutoff)
            {
                log::warn!("dropping old statistics: {e:#}");
            }
        }
    });
}

/// Reads the machine's state (Linux; elsewhere mostly zeros).
pub fn system(database: &std::path::Path) -> System {
    let mut s = System {
        cpus: std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1),
        db_bytes: std::fs::metadata(database).map(|m| m.len()).unwrap_or(0),
        ..Default::default()
    };
    if let Ok(l) = std::fs::read_to_string("/proc/loadavg") {
        for (load, v) in s.load.iter_mut().zip(l.split_whitespace()) {
            *load = v.parse().unwrap_or(0.0);
        }
    }
    let kb = |text: &str, key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v * 1024)
            .unwrap_or(0)
    };
    if let Ok(m) = std::fs::read_to_string("/proc/meminfo") {
        s.mem_total = kb(&m, "MemTotal:");
        s.mem_available = kb(&m, "MemAvailable:");
    }
    if let Ok(m) = std::fs::read_to_string("/proc/self/status") {
        s.rss = kb(&m, "VmRSS:");
    }
    if let Ok(u) = std::fs::read_to_string("/proc/uptime") {
        s.uptime_s = u
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0) as u64;
    }
    #[cfg(unix)]
    if let Some((total, free)) = database.parent().and_then(disk) {
        s.disk_total = total;
        s.disk_free = free;
    }
    s
}

/// Total and available bytes of the file system holding `dir` (rustix:
/// a safe call, made directly to the kernel on Linux).
#[cfg(unix)]
fn disk(dir: &std::path::Path) -> Option<(u64, u64)> {
    let st = rustix::fs::statvfs(dir).ok()?;
    Some((st.f_blocks * st.f_frsize, st.f_bavail * st.f_frsize))
}

/// "1.4 GB", "830 kB".
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS.get(u).unwrap_or(&""))
    }
}

fn duration(s: u64) -> String {
    match s {
        s if s < 3600 => format!("{} min", s / 60),
        s if s < 2 * 86_400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// The machine, in two parts: load and memory; disk, database, uptime.
pub fn system_lines(s: &System) -> [String; 2] {
    let used = s.mem_total.saturating_sub(s.mem_available);
    [
        format!(
            "load {:.2} {:.2} {:.2} ({} CPU{}) · memory {} of {} (server {})",
            s.load[0],
            s.load[1],
            s.load[2],
            s.cpus,
            if s.cpus == 1 { "" } else { "s" },
            bytes(used),
            bytes(s.mem_total),
            bytes(s.rss),
        ),
        format!(
            "disk {} free of {} · database {} · up {}",
            bytes(s.disk_free),
            bytes(s.disk_total),
            bytes(s.db_bytes),
            duration(s.uptime_s),
        ),
    ]
}

/// The machine, on one line.
pub fn system_line(s: &System) -> String {
    system_lines(s).join(" · ")
}

/// The totals as rows: (label, this hour, 24 h, 30 days, session,
/// cumulative).
pub fn rows(v: &View) -> Vec<[String; 6]> {
    let hour = v.recent.last().copied().unwrap_or_default();
    let cols = [hour, v.day, v.month, v.since_start, v.cumulative];
    let row = |label: &str, f: &dyn Fn(&Hour) -> String| {
        [
            label.to_string(),
            f(&cols[0]),
            f(&cols[1]),
            f(&cols[2]),
            f(&cols[3]),
            f(&cols[4]),
        ]
    };
    vec![
        row("Relayed in", &|h| bytes(h.relay_in)),
        row("Relayed out", &|h| bytes(h.relay_out)),
        row("Packets relayed", &|h| h.relay_packets.to_string()),
        row("Packets dropped", &|h| h.relay_dropped.to_string()),
        row("Connections", &|h| h.connections.to_string()),
        row("Sign-ins", &|h| h.sign_ins.to_string()),
        row("Introductions", &|h| h.introductions.to_string()),
        row("Key sign-ins", &|h| h.enrollments.to_string()),
        row("Peak devices", &|h| h.peak_devices.to_string()),
        row("Peak on relay", &|h| h.peak_relay.to_string()),
        row("Peak load", &|h| format!("{:.2}", h.load_max)),
        row("Peak memory", &|h| bytes(h.mem_used_max)),
    ]
}

/// "this hour" is the clock hour so far; 24 hours and 30 days end with it.
/// "session": since this server process started.
pub const COLUMNS: [&str; 6] = [
    "",
    "this hour",
    "24 hours",
    "30 days",
    "session",
    "cumulative",
];

/// `remotesync-server stats`.
pub fn report(v: &View, running: bool) -> String {
    let mut out = format!("Server   {}\n", system_line(&v.system));
    if running {
        out += &format!(
            "Now      {} device{} online, {} on the relay\n",
            v.devices_now,
            if v.devices_now == 1 { "" } else { "s" },
            v.relay_now
        );
    } else {
        out += "Now      the server is not running (stored totals only)\n";
    }
    out += "\n";
    let mut rows = rows(v);
    if !running {
        for r in &mut rows {
            r[4] = "-".into();
        }
    }
    let line = |r: &[String; 6]| {
        format!(
            "{:<17}{:>12}{:>12}{:>12}{:>12}{:>13}\n",
            r[0], r[1], r[2], r[3], r[4], r[5]
        )
    };
    out += &line(&COLUMNS.map(String::from));
    for r in &rows {
        out += &line(r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_add_up_into_hours() {
        let s = Stats::new(vec![], Hour::default());
        let sys = System {
            load: [0.5, 0.4, 0.3],
            mem_total: 1000,
            mem_available: 400,
            ..Default::default()
        };
        Counters::bump(&s.counters.connections);
        Counters::bump(&s.counters.connections);
        Counters::bump(&s.counters.sign_ins);
        let (h, dropped) = s.sample(3, &sys);
        assert_eq!((h.connections, h.sign_ins, h.peak_devices), (2, 1, 3));
        assert_eq!(h.mem_used_max, 600);
        assert!(dropped.is_none());
        // The next minute adds only what's new; peaks keep the highest.
        Counters::bump(&s.counters.connections);
        let (h, _) = s.sample(1, &sys);
        assert_eq!((h.connections, h.sign_ins, h.peak_devices), (3, 1, 3));
        let v = s.view(1, sys);
        assert_eq!(v.recent.len(), 1);
        assert_eq!(v.day.connections, 3);
        assert_eq!(v.since_start.connections, 3);
        assert_eq!(v.since_start.peak_devices, 3);
    }

    #[test]
    fn old_hours_go() {
        let old = Hour {
            hour: hour_now() - KEEP_HOURS - 5,
            connections: 9,
            ..Default::default()
        };
        let recent = Hour {
            hour: hour_now() - 2,
            connections: 4,
            ..Default::default()
        };
        let earlier = Hour {
            connections: 100,
            peak_devices: 7,
            ..Default::default()
        };
        let s = Stats::new(vec![old, recent], earlier);
        let (_, dropped) = s.sample(0, &System::default());
        assert_eq!(dropped, Some(hour_now() - KEEP_HOURS));
        let v = s.view(0, System::default());
        assert_eq!(v.month.connections, 4, "the old hour is gone");
        assert_eq!(v.cumulative.connections, 113, "but counted");
        assert_eq!(v.cumulative.peak_devices, 7);
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1_400_000_000), "1.4 GB");
    }
}
