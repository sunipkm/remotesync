//! Wire protocol: length-prefixed (u32 big-endian) postcard frames over a
//! mutually-authenticated TLS 1.3 stream.
//!
//! Each TCP connection carries exactly one operation: the client sends a
//! [`Msg::Request`], the server answers, and for transfers both sides then
//! run the sync exchange in `sync.rs`.

pub use remotesync_coord::version::{Version, Window};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The device-to-device protocol this build speaks, `MAJOR.MINOR`,
/// independent of the app's version (see docs/PROTOCOL.md). Devices agree
/// on the newest major both speak in the TLS handshake (ALPN
/// `remotesync/<major>`) and tell each other their full version in
/// `Hello`. A minor version only appends: new `Request`/`Msg` kinds at the
/// end of their enums, which an older device answers with
/// [`Msg::Unsupported`]. Anything else is a new major. The test
/// `wire_format_is_pinned` fails when existing messages change.
pub const PROTOCOL: Window = Window {
    current: Version::new(1, 1),
    min_major: 1,
};

/// The ALPN for protocol major `major`.
pub fn alpn(major: u32) -> Vec<u8> {
    format!("remotesync/{major}").into_bytes()
}

/// Every major this build speaks, as ALPNs, newest first (the order the TLS
/// handshake prefers them in).
pub fn alpns() -> Vec<Vec<u8>> {
    PROTOCOL.majors().map(alpn).collect()
}

/// The major an agreed ALPN stands for.
pub fn major_of(alpn: &[u8]) -> Option<u32> {
    std::str::from_utf8(alpn)
        .ok()?
        .strip_prefix("remotesync/")?
        .parse()
        .ok()
}
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// Payload size of streamed file data.
pub const CHUNK: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Who are you? (Name and protocol version.)
    Hello { name: String },
    /// List a directory. `""` lists the share roots.
    List { path: String },
    /// The client sends files. `dest` is a remote directory path (the
    /// account's own devices only); `None` lets the receiver decide.
    Push(PushOffer),
    /// The client fetches `paths` (remote paths) from the server.
    /// `include_ignored`: send what the server's `.gitignore` rules would
    /// leave out too.
    Pull {
        paths: Vec<String>,
        delete: bool,
        include_ignored: bool,
    },
    /// A chat message.
    ChatText { id: String, ts: i64, text: String },
    /// Read receipts: the user saw these messages this device sent the
    /// server. Answered `Accepted`.
    ChatRead { ids: Vec<String> },
    /// A chat attachment. The server answers `Accepted` (send the data:
    /// `Data` chunks then `FileEnd`, acknowledged by another `Accepted`)
    /// or `Done` (already received, e.g. a retry after a lost ack).
    ChatFile {
        id: String,
        ts: i64,
        name: String,
        size: u64,
    },
    /// Find entries whose name contains `query` (case-insensitive) below
    /// the remote path `path` (`""`: all shares). Own devices only.
    Search {
        path: String,
        query: String,
        include_hidden: bool,
    },
    /// Exchanged with every known device about once a minute: proves it's
    /// reachable (also while the account server is down). Answered with
    /// `Msg::Sync`.
    Sync(SyncState),
    /// The receiver of a chat attachment that waited for acceptance
    /// (`Pending`) accepted it: send it now (`Accepted` + `send_blob`).
    ChatFetch { id: String },
    /// ... or declined it.
    ChatDecline { id: String },
    /// Measures the connection: `bytes` raw bytes follow, which the server
    /// discards, then answers `Accepted`. The user's own devices only.
    Probe { bytes: u64 },
    /// A message of a conversation with a collaborator, copied to another
    /// of the account's devices. `peer`: the collaborator's device it's
    /// with. With `media`, the receiver answers `Accepted` and the
    /// attachment follows (`send_blob`, acknowledged with `Accepted`), or
    /// `Done` if it has it; without, just `Accepted`. Own devices only.
    ChatCopy {
        peer: String,
        msg: crate::chat::Message,
        media: bool,
    },
    /// Copies of the messages with collaborators since `since` (ms), in
    /// pages: oldest first, after `after` (the last page's last message's
    /// time and ID). The first page also carries the deletions made since.
    /// Answered with `Msg::ChatPage`. Own devices only.
    ChatCatchUp {
        since: i64,
        after: Option<(i64, String)>,
    },
    /// Chat deletions made on another of the account's devices, to carry
    /// out here too. Answered `Accepted`. Own devices only.
    ChatDeleted {
        deletions: Vec<crate::chat::Deletion>,
    },
    /// An attachment another of the account's devices has: `Accepted`, then
    /// `send_blob` (acknowledged with `Accepted`), or `Error`.
    ChatMedia { peer: String, id: String },
    /// A stream for a service a host program registered (`service.rs`),
    /// e.g. `nasd.ingest/1`: answered `Accepted` (the stream is the
    /// service's from then on) or `Rejected`.
    Service { name: String },
    /// Latency (1.1): answered `Accepted`, then every 8 bytes the asker
    /// sends come straight back, until it closes. Own devices only.
    Echo,
    /// Download speed (1.1): answered `Accepted`, then `bytes` raw bytes.
    /// Own devices only.
    Fill { bytes: u64 },
}

impl Request {
    /// The traffic class of the stream it opens (see
    /// [`crate::transport::Class`]): small exchanges someone waits for are
    /// interactive, files and measurements bulk, a service's as its name
    /// says ([`crate::service::class_of`]).
    pub fn class(&self) -> crate::transport::Class {
        use crate::transport::Class;
        match self {
            Request::Service { name } => crate::service::class_of(name),
            Request::Hello { .. }
            | Request::List { .. }
            | Request::ChatText { .. }
            | Request::ChatRead { .. }
            | Request::Search { .. }
            | Request::Sync(_)
            | Request::ChatDecline { .. }
            | Request::ChatCopy { media: false, .. }
            | Request::ChatCatchUp { .. }
            | Request::ChatDeleted { .. }
            | Request::Echo => Class::Interactive,
            Request::Push(_)
            | Request::Pull { .. }
            | Request::ChatFile { .. }
            | Request::ChatFetch { .. }
            | Request::Probe { .. }
            | Request::ChatCopy { media: true, .. }
            | Request::ChatMedia { .. }
            | Request::Fill { .. } => Class::Bulk,
        }
    }
}

/// Puts `s` in the traffic class of `req`, on either device. A tunnel is
/// interactive while it is light, and bulk while it carries a lot (a large
/// copy over SSH).
pub fn classify(s: &mut crate::transport::Stream, req: &Request) {
    match req {
        Request::Service { name } if name == crate::tunnel::SERVICE => s.yield_when_heavy(),
        _ => s.set_class(req.class()),
    }
}

/// Opens an operation on `s`: puts the stream in the request's traffic
/// class, then sends the request.
pub async fn write_request(s: &mut crate::transport::Stream, req: Request) -> Result<()> {
    classify(s, &req);
    write_msg(s, &Msg::Request(req)).await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushOffer {
    pub sender_name: String,
    pub dest: Option<String>,
    /// Top-level item names, for the receiver's accept prompt.
    pub items: Vec<String>,
    pub total_files: u64,
    pub total_bytes: u64,
    pub delete: bool,
    /// The sender included files its `.gitignore` rules exclude, and the
    /// receiver shouldn't protect such files from `delete` either.
    pub include_ignored: bool,
}

/// The payload of a sync exchange (nothing yet; reachability is the point).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SyncState {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    /// Hidden on the device it lives on (dotfile, or the platform's
    /// hidden flag), which only that device can tell.
    pub hidden: bool,
}

/// A recursive search match: its full remote path, and the entry itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchHit {
    pub path: String,
    pub entry: DirEntry,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
}

/// One item of a transfer manifest. `path` is relative to the destination
/// directory, `/`-separated, and starts with the top-level item's name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_s: i64,
    pub mtime_ns: u32,
    /// Unix permission bits; 0 when the sender has none (Windows).
    pub mode: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum XferMode {
    /// Whole file follows as `Data` chunks.
    Full,
    /// An rsync delta (rolling checksum + strong hash, `fast_rsync`
    /// format) against the receiver's copy follows as `Data` chunks.
    Delta,
    /// Only blocks whose hash differs from the receiver's follow, as
    /// `Block` messages (used for large files).
    Blocks,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Msg {
    Request(Request),

    // ---- responses
    Hello {
        name: String,
        /// The newest protocol version this device speaks.
        version: Version,
    },
    /// Reply to `Request::Sync`: the server's state for the client.
    Sync(SyncState),
    /// A chat attachment is waiting for the receiver to accept it; it will
    /// fetch it with `ChatFetch` (or send `ChatDecline`).
    Pending,
    /// Reply to `ChatCatchUp`: a [`ChatPage`], deflate-compressed
    /// ([`pack`]); chat text shrinks to about a quarter.
    ChatPage(Vec<u8>),
    Listing(Vec<DirEntry>),
    Accepted,
    /// The receiver is asking its user; an `Accepted`/`Rejected` follows.
    AwaitingApproval,
    Rejected(String),
    Error(String),

    // ---- sync: sender -> receiver
    Entries(Vec<FileEntry>),
    EntriesEnd,
    FileBegin {
        idx: u32,
        mode: XferMode,
    },
    #[serde(with = "serde_bytes")]
    Data(Vec<u8>),
    Block {
        offset: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    FileEnd {
        hash: [u8; 32],
    },
    FileFailed {
        idx: u32,
        reason: String,
    },
    Done,

    // ---- sync: receiver -> sender
    /// How much the receiver needs, so both sides can show progress.
    Plan {
        files: u64,
        bytes: u64,
    },
    NeedFull {
        idx: u32,
    },
    NeedDelta {
        idx: u32,
        #[serde(with = "serde_bytes")]
        signature: Vec<u8>,
    },
    NeedBlocks {
        idx: u32,
        block_size: u32,
        hashes: Vec<[u8; 32]>,
    },
    NeedsEnd,
    Summary(Summary),
    /// Either side: the user cancelled; the connection closes next.
    Cancelled,
    SearchResults {
        hits: Vec<SearchHit>,
        /// More matched than were returned (result cap or time limit).
        truncated: bool,
    },
    /// The request is of a kind this device doesn't know (the other one is
    /// newer); `version` is the protocol it speaks. New kinds go below.
    Unsupported {
        version: Version,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Summary {
    pub files_total: u64,
    pub files_transferred: u64,
    pub files_failed: u64,
    /// Bytes that actually crossed the wire as file content.
    pub bytes_sent: u64,
    /// Logical size of all transferred files.
    pub bytes_logical: u64,
    pub deleted: u64,
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, msg: &Msg) -> Result<()> {
    let bytes = postcard::to_stdvec(msg)?;
    if bytes.len() > MAX_FRAME {
        bail!("frame too large ({} bytes)", bytes.len());
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

/// A read's error in words for people: a connection that ended within a
/// message says so (its kind stays), not "failed to fill whole buffer".
pub fn closed(e: std::io::Error) -> std::io::Error {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        std::io::Error::new(e.kind(), "the connection closed")
    } else {
        e
    }
}

pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.map_err(closed)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("peer sent an oversized frame ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.map_err(closed)?;
    Ok(postcard::from_bytes(&buf)?)
}

/// Reads a stream's first message (its request). `None`: a whole frame
/// arrived but isn't a message this build knows, i.e. a newer device's
/// request; answer it with [`Msg::Unsupported`].
pub async fn read_request<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Msg>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.map_err(closed)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("peer sent an oversized frame ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.map_err(closed)?;
    Ok(postcard::from_bytes(&buf).ok())
}

/// Reads a message and turns protocol-level `Error`/`Rejected` replies
/// into Rust errors, so callers can `?` through the happy path.
pub async fn expect_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg> {
    match read_msg(r).await? {
        Msg::Error(e) => bail!("{e}"),
        Msg::Rejected(e) => Err(crate::service::Rejected(e).into()),
        Msg::Unsupported { version } => {
            bail!(
                "the other device's RemoteSync (protocol {version}) does not support this: update it"
            )
        }
        m => Ok(m),
    }
}

/// One page of a chat catch-up between the account's devices.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatPage {
    /// (collaborator's device, message), oldest first.
    pub copies: Vec<(String, crate::chat::Message)>,
    /// Deletions since the catch-up's `since` (first page only).
    pub deletions: Vec<crate::chat::Deletion>,
    /// Another page follows.
    pub more: bool,
}

/// postcard, then deflate.
pub fn pack<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(miniz_oxide::deflate::compress_to_vec(
        &postcard::to_stdvec(value)?,
        6,
    ))
}

/// The reverse of [`pack`], refusing anything that would unpack past
/// [`MAX_FRAME`] (a small frame mustn't become a huge allocation).
pub fn unpack<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let raw = miniz_oxide::inflate::decompress_to_vec_with_limit(bytes, MAX_FRAME)
        .map_err(|e| anyhow::anyhow!("bad compressed frame: {e:?}"))?;
    Ok(postcard::from_bytes(&raw)?)
}

#[cfg(test)]
mod tests;
