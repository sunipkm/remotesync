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
//! A program that takes over incoming streams (a consumer, such as NASd)
//! sends `Consume` instead, and receives `Consuming`. The daemon then sends
//! it [`Incoming`] messages for every stream it receives, and the consumer
//! answers with [`Taken`] messages; both name the stream by `sid`. The
//! daemon acknowledges data to the sender only after the consumer's answer
//! says the data is in place.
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

/// Largest file handed over to a consumer in memory.
pub const MEMORY_MAX: u64 = 256 << 20;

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
    /// This program takes over incoming streams (see [`Incoming`]).
    Consume {
        #[serde(default)]
        protocol: u32,
    },
    /// This program offers live topics and commands to other devices (see
    /// `remotesync_stream::bus`).
    Provide {
        #[serde(default)]
        protocol: u32,
    },
    /// This program follows the topics of `device`, and calls its commands
    /// (see `remotesync_stream::bus`).
    Follow {
        #[serde(default)]
        protocol: u32,
        device: String,
        topics: Vec<String>,
        every_ms: u64,
    },
    /// Who is behind a connection that this program accepted: `from` is the
    /// connection's other end, as the program sees it. The daemon answers
    /// [`Reply::Caller`] and closes the connection.
    Caller {
        #[serde(default)]
        protocol: u32,
        from: std::net::SocketAddr,
    },
}

/// A device that reaches a port of this device through RemoteSync, as the
/// daemon verified it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    /// The device's ID and name.
    pub device: String,
    pub device_name: String,
    /// The GitHub login of the person the device belongs to; none for a
    /// managed device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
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
    /// The answer to `Provide` and `Follow`.
    Bus {
        protocol: u32,
    },
    /// The answer to `Caller`; none: the connection did not come through
    /// RemoteSync, but from a program on this device.
    Caller {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caller: Option<Caller>,
    },
    /// The program is the consumer of incoming streams now.
    Consuming {
        protocol: u32,
        /// The daemon hands files over in memory, if asked
        /// ([`Taken::Memory`]).
        #[serde(default)]
        memory: bool,
    },
}

/// A file the sender deleted, undelivered, to make room.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LostFile {
    /// Relative to the sender's folder, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Its time (Unix ms).
    pub time_ms: i64,
    /// BLAKE3, hex.
    pub hash: String,
}

/// From the daemon to the consumer of incoming streams.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Incoming {
    /// A stream opened. `dir` is its folder, relative to the consumer's
    /// root (`<device name>@<short ID>/<stream>`). The consumer answers
    /// `Accept` or `Refuse`.
    Opened {
        sid: u64,
        /// The sending device's ID and name.
        peer: String,
        peer_name: String,
        name: String,
        dir: String,
        content: Content,
    },
    /// A whole file offered: `rel`, its path relative to the consumer's
    /// root (its stream's folder, the time folder and its path), its size,
    /// modification time and BLAKE3 hash. The consumer answers `Have`,
    /// `WriteTo` or `Fail`.
    Offer {
        sid: u64,
        rel: String,
        size: u64,
        mtime_ms: i64,
        hash: String,
    },
    /// The file of the last `WriteTo` is complete, matches its hash and is
    /// on disk. The consumer answers `Placed` or `Fail`.
    Written { sid: u64 },
    /// The file of the last `Memory` is complete and matches its hash. It
    /// travels with this message as a sealed memory file (see
    /// `remotesync_stream::shared`). The consumer answers `Placed` or
    /// `Fail`.
    Memory { sid: u64 },
    /// The data written for the last `WriteTo` is not the offered file:
    /// the consumer discards it.
    Discard { sid: u64 },
    /// `count` records numbered from `first`, in `bytes` bytes that follow
    /// (see [`encode_records`]). Their times are the sender's when its clock
    /// is known, else their arrival.
    Records {
        sid: u64,
        first: u64,
        count: u32,
        bytes: u32,
    },
    /// The sender lost records `from..=to`.
    Dropped { sid: u64, from: u64, to: u64 },
    /// The sender deleted these files, undelivered, to make room.
    Lost { sid: u64, files: Vec<LostFile> },
    /// The stream ended; `error` says why, if it failed.
    Closed {
        sid: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// From the consumer to the daemon, about stream `sid`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Taken {
    /// The consumer takes the stream; for records, `last` is the last
    /// record number it has (none: none yet).
    Accept {
        sid: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last: Option<u64>,
    },
    /// The consumer refuses the stream; `retry`: a refusal that may pass.
    Refuse { sid: u64, why: String, retry: bool },
    /// For an offer: the consumer has the file already.
    Have { sid: u64 },
    /// For an offer: write the file from byte `offset` into the file
    /// descriptor that travels with this message.
    WriteTo { sid: u64, offset: u64 },
    /// For an offer: hand the file over in memory (`Incoming::Memory`), for
    /// a consumer that also passes it on to other programs. Files of at
    /// most [`MEMORY_MAX`] bytes, and only if `Consuming` said `memory`. A
    /// transfer that is interrupted starts again.
    Memory { sid: u64 },
    /// For an offer, or after `Written`: not taken; `retry`: a failure that
    /// may pass (the sender tries again later).
    Fail { sid: u64, why: String, retry: bool },
    /// After `Written` or `Memory`: the file is in place.
    Placed { sid: u64 },
    /// Records up to `through` are on disk.
    Through { sid: u64, through: u64 },
}

/// Records as they follow `Incoming::Records`: each its time (Unix ms,
/// i64), its length (u32), little-endian, then its data.
pub fn encode_records<'a>(records: impl IntoIterator<Item = (i64, &'a [u8])>) -> Vec<u8> {
    let mut out = Vec::new();
    for (time_ms, data) in records {
        out.extend_from_slice(&time_ms.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// The records of [`encode_records`]: (time, data).
pub fn decode_records(mut b: &[u8]) -> std::io::Result<Vec<(i64, Vec<u8>)>> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed records");
    let mut out = Vec::new();
    while !b.is_empty() {
        let (time, rest) = b.split_first_chunk::<8>().ok_or_else(bad)?;
        let (len, rest) = rest.split_first_chunk::<4>().ok_or_else(bad)?;
        let len = u32::from_le_bytes(*len) as usize;
        let (data, rest) = rest.split_at_checked(len).ok_or_else(bad)?;
        out.push((i64::from_le_bytes(*time), data.to_vec()));
        b = rest;
    }
    Ok(out)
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

    #[test]
    fn records_for_a_consumer_read_back() {
        let b = encode_records([(1, &b"a"[..]), (-2, &b""[..]), (3, &b"xyz"[..])]);
        assert_eq!(
            decode_records(&b).unwrap(),
            [(1, b"a".to_vec()), (-2, vec![]), (3, b"xyz".to_vec())]
        );
        assert!(decode_records(&b[..b.len() - 1]).is_err());
    }
}
