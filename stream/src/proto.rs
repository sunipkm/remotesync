//! The local protocol between a program and the RemoteSync daemon, on the
//! stream socket. Each message is JSON, preceded by its length (u32,
//! big-endian); a record's or an inline file's bytes follow its message. A
//! file handed over as a file descriptor travels with its message
//! (`SCM_RIGHTS`).
//!
//! The program sends `Open` and receives `Opened` or `Refused`; then any
//! number of `Record` and `File`, and `Flush` when it wants to know the
//! daemon holds them all (`Flushed`). The daemon answers `Error` and
//! closes the connection when something is wrong.
//!
//! `Open` carries the program's [`PROTOCOL`], and the daemon refuses a
//! version other than its own. Additions that older programs can ignore
//! (a new field with a default) keep the version; anything else raises it.

use serde::{Deserialize, Serialize};

/// The socket's file name in RemoteSync's home.
pub const SOCKET_FILE: &str = "stream.sock";
/// The version of this protocol.
pub const PROTOCOL: u32 = 1;
/// Largest message.
pub const MAX_FRAME: usize = 64 << 10;
/// Largest record.
pub const RECORD_MAX: u32 = 64 << 20;
/// Largest file whose bytes follow its message; a larger one travels as a
/// file descriptor.
pub const INLINE_MAX: u64 = 64 << 20;

/// A message as sent: its length, then its JSON.
pub fn frame<T: Serialize>(msg: &T) -> std::io::Result<Vec<u8>> {
    let json = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    let mut out = (json.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&json);
    Ok(out)
}

/// From the program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Request {
    Open(Open),
    /// A record of `len` bytes, which follow; timed by the daemon if
    /// `time_ms` is unset.
    Record {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_ms: Option<i64>,
        len: u32,
    },
    /// A whole file of `len` bytes: they follow, or (`fd`) it travels as a
    /// file descriptor.
    File {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_ms: Option<i64>,
        len: u64,
        #[serde(default)]
        fd: bool,
    },
    Flush,
}

/// What a program opens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Open {
    /// The program's [`PROTOCOL`] (none: 0, which no daemon accepts).
    #[serde(default)]
    pub protocol: u32,
    /// The receiving device: its name or ID.
    pub device: String,
    /// The stream's name (letters, digits, `.`, `_`, `-`).
    pub name: String,
    pub content: Content,
    /// What stays in memory before items are written to disk. The daemon
    /// may grant less (its limit per stream); `Opened` says what it granted.
    #[serde(default)]
    pub memory: Memory,
    /// Items beyond the memory budget, and those in memory when the daemon
    /// stops, are written to disk (on by default). Off: they are dropped.
    #[serde(default = "yes")]
    pub durable: bool,
    /// The program set this device's clock from GPS.
    #[serde(default)]
    pub gps_clock: bool,
}

fn yes() -> bool {
    true
}

impl Open {
    /// A stream of records.
    pub fn records(device: &str, name: &str, format: Format, boundary: Boundary) -> Open {
        Open {
            protocol: PROTOCOL,
            device: device.into(),
            name: name.into(),
            content: Content::Records {
                format,
                boundary,
                pack: false,
                header: None,
            },
            memory: Memory::default(),
            durable: true,
            gps_clock: false,
        }
    }

    /// A stream of whole files, grouped in folders `every` day or hour.
    pub fn files(device: &str, name: &str, every: Every) -> Open {
        Open {
            protocol: PROTOCOL,
            device: device.into(),
            name: name.into(),
            content: Content::Files { every },
            memory: Memory::default(),
            durable: true,
            gps_clock: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Files {
        #[serde(default)]
        every: Every,
    },
    Records {
        format: Format,
        boundary: Boundary,
        /// Finished days are packed into `YYYYMMDD.tar.gz`.
        #[serde(default)]
        pack: bool,
        /// Describes the data, at the start of each file (binary and JSONL).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<String>,
    },
}

/// The memory budget of a stream's outbox: the items, or bytes, kept in
/// memory (whichever is reached first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl Default for Memory {
    /// 64 MiB.
    fn default() -> Memory {
        Memory {
            items: None,
            bytes: Some(64 << 20),
        }
    }
}

/// How the receiver writes records (the `datastor` layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// `.bin`: `FRME` frames, the header frame first.
    Binary,
    /// `.json`: one JSON value per line, the header line first.
    Jsonl,
    /// `.raw`: the records' bytes, one after another.
    Raw,
}

/// Where the receiver ends a file of records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// Every UTC hour: `YYYYMMDD/YYYYMMDDHH0000.ext`.
    Hour,
    /// Every UTC day: `YYYYMMDD/YYYYMMDD000000.ext`.
    Day,
    /// Every N records.
    Records(u64),
    /// Once a file reaches N bytes.
    Bytes(u64),
    /// One file per record.
    Each,
}

/// Which folders the receiver groups a stream's files in, by their time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Every {
    /// No grouping: the sender's paths as they are.
    #[default]
    None,
    /// `YYYYMMDD/`.
    Day,
    /// `YYYYMMDD/YYYYMMDDHH0000/`.
    Hour,
}

impl std::str::FromStr for Every {
    type Err = String;
    fn from_str(s: &str) -> Result<Every, String> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "none" => Every::None,
            "day" => Every::Day,
            "hour" => Every::Hour,
            _ => return Err(format!("{s:?}: day, hour or none")),
        })
    }
}

/// From the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Reply {
    /// The daemon's [`PROTOCOL`], and the stream's memory budget: what the
    /// program asked for, within the daemon's limit (or, if the stream was
    /// already open, its budget).
    Opened {
        protocol: u32,
        memory: Memory,
    },
    Refused {
        why: String,
    },
    Flushed,
    Error {
        why: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_read_back() {
        let open = Open::records("nas", "gps", Format::Jsonl, Boundary::Records(1000));
        let json = serde_json::to_string(&Request::Open(open.clone())).unwrap();
        assert_eq!(
            serde_json::from_str::<Request>(&json).unwrap(),
            Request::Open(open)
        );
        // Defaults: a 64 MiB memory budget, durable.
        let o: Open =
            serde_json::from_str(r#"{"device":"nas","name":"cam","content":{"kind":"files"}}"#)
                .unwrap();
        assert!(o.durable && o.memory.bytes == Some(64 << 20));
        // A program that does not say its version is not one this daemon knows.
        assert_eq!(o.protocol, 0);
        assert_eq!(o.content, Content::Files { every: Every::None });
    }
}
