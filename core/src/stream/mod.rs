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

mod cli;
#[cfg(unix)]
mod handover;
#[cfg(unix)]
pub(crate) mod local;
pub mod outbox;
pub mod receive;
pub mod room;
pub mod send;
pub mod wire;

pub(crate) use cli::{cli, upload};
pub use remotesync_stream::proto::Every;
pub use remotesync_stream::records;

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
