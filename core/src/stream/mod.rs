//! Streams (docs/STREAMS.md): data from one device into files on
//! another, which keeps them in its repository. This part carries whole
//! files from a watched folder; each file is deleted on the sender (or
//! moved to a folder of sent files) only after the receiver has it in its
//! repository.
//!
//! The receiver writes each file in its staging folder, checks its BLAKE3
//! hash, and renames it into the repository, so a file appears there
//! complete or not at all. The sender keeps no state: after any failure it
//! offers its files again, and the receiver answers "have it" for those it
//! already holds, or the byte to continue from.

#[cfg(unix)]
mod handover;
#[cfg(unix)]
pub(crate) mod local;
pub mod outbox;
pub mod receive;
pub use remotesync_stream::records;
pub mod room;
pub mod send;
pub mod wire;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::node::Node;

/// The device-to-device service.
pub const SERVICE: &str = "remotesync.stream/1";

/// Longest stream name.
pub const NAME_MAX: usize = 64;

/// The streams of this device: where incoming ones go, and the folders it
/// sends from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamSettings {
    /// Incoming streams are written here; none: they are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<PathBuf>,
    /// Open files are written here first (default: `.staging` inside the
    /// repository, so the move into it is a rename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging: Option<PathBuf>,
    /// Folders whose files are sent as streams.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watches: Vec<Watch>,
    /// The most memory one program stream may keep (MiB; none: the
    /// default, [`MEMORY_MAX_MIB`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_mib: Option<u64>,
    /// Incoming streams are handed over to the program connected as their
    /// consumer (such as NASd), instead of written into the repository.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handover: bool,
    /// Making room and rate limits, by stream name.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub options: std::collections::BTreeMap<String, room::StreamOptions>,
}

/// The most memory one program stream may keep by default (MiB).
pub const MEMORY_MAX_MIB: u64 = 512;

impl StreamSettings {
    /// The most memory one program stream may keep, in bytes.
    pub fn memory_max(&self) -> u64 {
        self.memory_max_mib.unwrap_or(MEMORY_MAX_MIB) << 20
    }

    /// The staging folder in use, if there is a repository.
    pub fn staging_dir(&self) -> Option<PathBuf> {
        let repo = self.repository.as_ref()?;
        Some(
            self.staging
                .clone()
                .unwrap_or_else(|| repo.join(".staging")),
        )
    }
}

/// A folder whose complete files are sent to a device as a stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    /// The receiving device's ID.
    pub device: String,
    /// The stream's name.
    pub name: String,
    pub folder: PathBuf,
    /// The folders the receiver groups files in.
    #[serde(default)]
    pub every: Every,
    /// Sent files are moved here, instead of deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<PathBuf>,
    /// This device's clock was set from GPS (the system can't tell).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gps_clock: bool,
    /// A file is complete once unchanged this long (seconds).
    #[serde(default = "settle_default")]
    pub settle_seconds: u64,
}

fn settle_default() -> u64 {
    5
}

pub use remotesync_stream::proto::Every;

/// The folder for a file of time `ms` (Unix milliseconds, UTC).
pub fn folder(every: Every, ms: i64) -> PathBuf {
    let t: DateTime<Utc> = DateTime::from_timestamp_millis(ms).unwrap_or_default();
    match every {
        Every::None => PathBuf::new(),
        Every::Day => PathBuf::from(t.format("%Y%m%d").to_string()),
        Every::Hour => {
            PathBuf::from(t.format("%Y%m%d").to_string()).join(t.format("%Y%m%d%H0000").to_string())
        }
    }
}

/// Where the sender's clock comes from (as comic-dashboard's `TimeSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    /// Synchronized by NTP.
    Network,
    /// Set from GPS, as the program that set it reports.
    Gps,
    Unknown,
}

impl Clock {
    /// Whether times by this clock are used for grouping (else the time of
    /// arrival is).
    pub fn known(self) -> bool {
        self != Clock::Unknown
    }

    /// This device's clock: `gps` when a program reported setting it from
    /// GPS; else whether NTP keeps it (on Linux, as `timedatectl` says; on
    /// other systems, which synchronize by default, assumed).
    pub fn here(gps: bool) -> Clock {
        if gps {
            return Clock::Gps;
        }
        if cfg!(target_os = "linux") {
            let synced = std::process::Command::new("timedatectl")
                .args(["show", "-p", "NTPSynchronized", "--value"])
                .output()
                .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"yes");
            return if synced {
                Clock::Network
            } else {
                Clock::Unknown
            };
        }
        Clock::Network
    }
}

/// A stream name: 1 to [`NAME_MAX`] letters, digits, `.`, `_` or `-`, not
/// starting with a dot.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= NAME_MAX
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !ok {
        bail!("stream name {name:?}: letters, digits, '.', '_' and '-', not starting with '.'");
    }
    Ok(())
}

/// A sender's relative path (`/`-separated), checked: it stays inside the
/// stream's folder, and no part starts with a dot (hidden names are the
/// receiver's: staging, temporary files).
pub fn relative_path(path: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.split('/') {
        let p = Path::new(part);
        let fine = !part.is_empty()
            && !part.starts_with('.')
            && part.len() <= 255
            && !part.contains('\\')
            && !part.chars().any(char::is_control)
            && matches!(
                p.components().collect::<Vec<_>>()[..],
                [Component::Normal(_)]
            );
        if !fine {
            bail!("path {path:?}");
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() || path.len() > 4096 {
        bail!("path {path:?}");
    }
    Ok(out)
}

impl Node {
    /// Receives streams (with a repository), sends the watched folders,
    /// and takes programs' records and files on the stream socket.
    pub fn start_streams(self: &Arc<Self>) {
        self.start_stream_receiver();
        self.load_outboxes();
        self.start_stream_senders();
        #[cfg(unix)]
        self.start_stream_socket();
        #[cfg(unix)]
        self.start_bus();
    }
}

/// `remotesync stream upload`: sends a folder's files once, and keeps them.
pub(crate) async fn upload(node: &Node, device: &str, name: &str, folder: PathBuf) -> Result<()> {
    use crate::Locked;
    use crate::term::{errln, outln};
    check_name(name)?;
    let id = node
        .config
        .locked()
        .find_device(device)
        .ok_or_else(|| anyhow::anyhow!("no device {device:?}"))?;
    let folder = crate::term::absolute(folder)?;
    if !folder.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let w = Watch {
        device: id,
        name: name.to_string(),
        folder,
        every: Every::None,
        sent: None,
        gps_clock: false,
        settle_seconds: 0,
    };
    let mut told = std::time::Instant::now();
    let done = node
        .upload(&w, |u, files, bytes| {
            if told.elapsed().as_secs() >= 5 {
                told = std::time::Instant::now();
                errln!(
                    "{} of {files} files, {} of {} MB",
                    u.files.len(),
                    u.bytes / 1_000_000,
                    bytes / 1_000_000
                );
            }
        })
        .await?;
    outln!(
        "{} files, {:.1} MB: {device} has received all of them",
        done.files.len(),
        done.bytes as f64 / 1e6
    );
    Ok(())
}

/// `remotesync stream`.
pub(crate) fn cli(node: &Arc<Node>, cmd: crate::cli::StreamCmd) -> Result<()> {
    use crate::Locked;
    use crate::cli::StreamCmd;
    use crate::term::outln;
    match cmd {
        StreamCmd::Status => {}
        StreamCmd::Repository { folder, off } => {
            let folder = match (folder, off) {
                (_, true) => None,
                (Some(f), false) => {
                    let f = crate::term::absolute(f)?;
                    std::fs::create_dir_all(&f)?;
                    Some(f)
                }
                (None, false) => bail!("a folder, or --off"),
            };
            node.config.locked().streams.repository = folder;
            node.save_config()?;
        }
        StreamCmd::Staging { folder } => {
            let folder = folder.map(crate::term::absolute).transpose()?;
            node.config.locked().streams.staging = folder;
            node.save_config()?;
        }
        StreamCmd::Room {
            name,
            mib,
            priority,
            off,
        } => {
            check_name(&name)?;
            let keep = match (mib, off) {
                (_, true) => None,
                (Some(m), false) if m > 0 => Some(m),
                _ => bail!("a size in MiB, or --off"),
            };
            let mut cfg = node.config.locked();
            let o = cfg.streams.options.entry(name.clone()).or_default();
            o.keep_free_mib = keep;
            o.priority = if keep.is_some() { priority } else { 0 };
            if *o == room::StreamOptions::default() {
                cfg.streams.options.remove(&name);
            }
            drop(cfg);
            node.save_config()?;
        }
        StreamCmd::Rate { name, kib, off } => {
            check_name(&name)?;
            let rate = match (kib, off) {
                (_, true) => None,
                (Some(k), false) if k > 0 => Some(k),
                _ => bail!("a rate in KiB/s, or --off"),
            };
            let mut cfg = node.config.locked();
            let o = cfg.streams.options.entry(name.clone()).or_default();
            o.rate_kib = rate;
            if *o == room::StreamOptions::default() {
                cfg.streams.options.remove(&name);
            }
            drop(cfg);
            node.save_config()?;
        }
        StreamCmd::Handover { state } => {
            node.config.locked().streams.handover = state == "on";
            node.save_config()?;
        }
        StreamCmd::Memory { mib } => {
            if mib == Some(0) {
                bail!("at least 1 MiB");
            }
            node.config.locked().streams.memory_max_mib = mib;
            node.save_config()?;
        }
        StreamCmd::Watch {
            device,
            name,
            folder,
            every,
            sent,
            gps_clock,
            settle,
        } => {
            check_name(&name)?;
            let id = node
                .config
                .locked()
                .find_device(&device)
                .ok_or_else(|| anyhow::anyhow!("no device {device:?}"))?;
            let folder = crate::term::absolute(folder)?;
            if !folder.is_dir() {
                bail!("{} is not a folder", folder.display());
            }
            let sent = sent.map(crate::term::absolute).transpose()?;
            if let Some(s) = &sent {
                std::fs::create_dir_all(s)?;
            }
            let w = Watch {
                device: id,
                name: name.clone(),
                folder,
                every,
                sent,
                gps_clock,
                settle_seconds: settle,
            };
            let mut cfg = node.config.locked();
            cfg.streams.watches.retain(|x| x.name != name);
            cfg.streams.watches.push(w);
            drop(cfg);
            node.save_config()?;
        }
        StreamCmd::Send {
            device,
            name,
            format,
            every,
            pack,
            gps_clock,
        } => return send_stdin(&device, &name, &format, &every, pack, gps_clock),
        StreamCmd::Upload { .. } => bail!("an upload is not a setting"),
        StreamCmd::Unwatch { name } => {
            let mut cfg = node.config.locked();
            let before = cfg.streams.watches.len();
            cfg.streams.watches.retain(|x| x.name != name);
            if cfg.streams.watches.len() == before {
                bail!("no stream {name:?}");
            }
            drop(cfg);
            node.save_config()?;
        }
    }
    let cfg = node.config.locked().clone();
    if cfg.streams.handover {
        #[cfg(unix)]
        let connected = handover::link(&node.home).is_some();
        #[cfg(not(unix))]
        let connected = false;
        outln!(
            "Incoming streams: handed over to the program taking them ({})",
            if connected {
                "connected"
            } else {
                "none connected: streams are held"
            }
        );
    } else {
        match &cfg.streams.repository {
            Some(r) => outln!(
                "Incoming streams: {} (staging {})",
                r.display(),
                cfg.streams.staging_dir().unwrap_or_default().display()
            ),
            None => outln!("Incoming streams: rejected (no repository)"),
        }
    }
    outln!(
        "Program streams: up to {} MiB of memory each",
        cfg.streams.memory_max() >> 20
    );
    let peer_name = |id: &str| {
        cfg.peer(id)
            .map_or_else(|| id.to_string(), |p| p.name.clone())
    };
    let ago = |ms: i64| {
        if ms <= 0 {
            return "never".to_string();
        }
        let s = ((chrono::Utc::now().timestamp_millis() - ms) / 1000).max(0);
        match s {
            0..60 => format!("{s} s ago"),
            60..3600 => format!("{} min ago", s / 60),
            3600..86400 => format!("{} h ago", s / 3600),
            _ => format!("{} days ago", s / 86400),
        }
    };
    let mut states = send::status(node);
    // Watched folders not yet looked at.
    for w in &cfg.streams.watches {
        if !states.iter().any(|s| s.name == w.name) {
            states.push(send::Status {
                name: w.name.clone(),
                device: w.device.clone(),
                ..Default::default()
            });
        }
    }
    states.sort_by(|a, b| a.name.cmp(&b.name));
    if !states.is_empty() || !cfg.streams.options.is_empty() {
        outln!("\nOutgoing:");
    }
    for s in &states {
        let source = match cfg.streams.watches.iter().find(|w| w.name == s.name) {
            Some(w) => w.folder.display().to_string(),
            None => "from programs".to_string(),
        };
        outln!("  {} → {} ({source})", s.name, peer_name(&s.device));
        outln!(
            "    {}; waiting {} item(s), {} bytes{}; delivered {}, last {}",
            if s.connected { "Sending" } else { "Idle" },
            s.backlog_files,
            s.backlog_bytes,
            if s.oldest_ms > 0 {
                format!(" (oldest {})", ago(s.oldest_ms))
            } else {
                String::new()
            },
            s.delivered,
            ago(s.last_delivery_ms)
        );
        if s.dropped > 0 || s.lost > 0 {
            outln!(
                "    Dropped {} record(s); deleted {} file(s) to make room",
                s.dropped,
                s.lost
            );
        }
        if let Some(o) = cfg.streams.options.get(&s.name) {
            for line in room::describe(o) {
                outln!("    {line}");
            }
        }
        if let Some(e) = &s.last_error {
            outln!("    Last error: {e}");
        }
    }
    for (name, o) in &cfg.streams.options {
        if !states.iter().any(|s| &s.name == name) {
            outln!("  {name} (not running): {}", room::describe(o).join("; "));
        }
    }
    let incoming = receive::in_status(node);
    if !incoming.is_empty() {
        outln!("\nIncoming:");
    }
    for s in &incoming {
        outln!(
            "  {} ← {}: {}; {}, last {}",
            s.name,
            peer_name(&s.device),
            if s.connected { "Receiving" } else { "Idle" },
            if s.records {
                format!("records through {}", s.received)
            } else {
                format!("{} file(s)", s.received)
            },
            ago(s.last_ms)
        );
        if s.dropped > 0 || s.lost > 0 {
            outln!(
                "    The sender dropped {} record(s) and deleted {} file(s)",
                s.dropped,
                s.lost
            );
        }
        if let Some(e) = &s.last_error {
            outln!("    Last error: {e}");
        }
    }
    Ok(())
}

/// `remotesync stream send`: standard input's lines as records.
#[cfg(unix)]
fn send_stdin(
    device: &str,
    name: &str,
    format: &str,
    every: &str,
    pack: bool,
    gps_clock: bool,
) -> Result<()> {
    use remotesync_stream::proto::{Boundary, Content, Format, Open};
    use std::io::BufRead;
    let format = match format {
        "jsonl" => Format::Jsonl,
        "raw" => Format::Raw,
        "binary" => Format::Binary,
        other => bail!("--format {other:?}: jsonl, raw or binary"),
    };
    let boundary = match every.split_once(':') {
        None if every == "hour" => Boundary::Hour,
        None if every == "day" => Boundary::Day,
        None if every == "each" => Boundary::Each,
        Some(("records", n)) => Boundary::Records(n.parse()?),
        Some(("bytes", n)) => Boundary::Bytes(n.parse()?),
        _ => bail!("--every {every:?}: hour, day, records:N, bytes:N or each"),
    };
    let mut open = Open::records(device, name, format, boundary);
    open.gps_clock = gps_clock;
    if let Content::Records { pack: p, .. } = &mut open.content {
        *p = pack;
    }
    let mut s = remotesync_stream::Stream::open(&open)
        .map_err(|e| anyhow::anyhow!("{e} (RemoteSync may not be running)"))?;
    for line in std::io::stdin().lock().split(b'\n') {
        let mut line = line?;
        if format == Format::Raw {
            line.push(b'\n');
        } else if line.is_empty() {
            continue;
        }
        s.record(&line)?;
    }
    s.flush()?;
    Ok(())
}

#[cfg(not(unix))]
fn send_stdin(_: &str, _: &str, _: &str, _: &str, _: bool, _: bool) -> Result<()> {
    bail!("stream send requires the stream socket, which is not supported on this system")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths_are_checked() {
        assert!(check_name("gps-obs").is_ok() && check_name("cam.1_a").is_ok());
        for bad in ["", ".hidden", "a/b", "a b", &"x".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            relative_path("a/b.fits").unwrap(),
            Path::new("a").join("b.fits")
        );
        for bad in [
            "",
            "/abs",
            "a/../b",
            "..",
            "a//b",
            ".staging/x",
            "a/.part",
            "a\\b",
        ] {
            assert!(relative_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn folders_name_a_full_date_and_time() {
        // 2026-12-17 13:45:10 UTC.
        let ms = 1_797_515_110_000;
        assert_eq!(folder(Every::None, ms), PathBuf::new());
        assert_eq!(folder(Every::Day, ms), PathBuf::from("20261217"));
        assert_eq!(
            folder(Every::Hour, ms),
            Path::new("20261217").join("20261217130000")
        );
    }
}
