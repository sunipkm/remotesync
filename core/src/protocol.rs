//! Wire protocol: length-prefixed (u32 big-endian) postcard frames over a
//! mutually-authenticated TLS 1.3 stream.
//!
//! Each TCP connection carries exactly one operation: the client sends a
//! [`Msg::Request`], the server answers, and for transfers both sides then
//! run the sync exchange in `sync.rs`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 4;
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// Payload size of streamed file data.
pub const CHUNK: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Who are you? Allowed for anyone, so a device added by address can be
    /// shown by name before pairing.
    Hello { name: String },
    /// `port` is the initiator's listening port, so the accepting side can
    /// reach it later even without mDNS.
    /// `relation`: what the initiator asks for (its own device, or a
    /// contact); the answer carries what was agreed.
    Pair {
        name: String,
        port: u16,
        relation: crate::config::Relation,
    },
    /// List a directory. `""` lists the share roots.
    List { path: String },
    /// The client sends files. `dest` is a remote directory path (paired
    /// senders only); `None` lets the receiver decide where they go.
    Push(PushOffer),
    /// The client fetches `paths` (remote paths) from the server.
    /// `include_ignored`: send what the server's `.gitignore` rules would
    /// leave out too.
    Pull {
        paths: Vec<String>,
        delete: bool,
        include_ignored: bool,
    },
    /// A chat message (paired devices only).
    ChatText { id: String, ts: i64, text: String },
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
    /// the remote path `path` (`""`: all shares). Paired devices only.
    Search {
        path: String,
        query: String,
        include_hidden: bool,
    },
    /// Exchanged with every paired device about once a minute (and on
    /// changes): proves it's reachable without mDNS, and carries what the
    /// other side should know (see `SyncState`). Answered with `Msg::Sync`.
    Sync(SyncState),
    /// The receiver of a chat attachment that waited for acceptance
    /// (`Pending`) accepted it: send it now (`Accepted` + `send_blob`).
    ChatFetch { id: String },
    /// ... or declined it.
    ChatDecline { id: String },
    /// Measures the connection: `bytes` raw bytes follow, which the server
    /// discards, then answers `Accepted`. The user's own devices only.
    Probe { bytes: u64 },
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

/// What a device tells a paired device in a sync exchange.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SyncState {
    /// To a contact: the sender's owner's other devices, so the contact
    /// can reach (and accept messages from) all of them. Empty otherwise.
    pub devices: Vec<DeviceCard>,
    /// To one of the sender's own devices: its contact book, so contacts
    /// added on one device appear on all of them. Empty otherwise.
    pub contacts: Vec<ContactCard>,
    /// With `contacts`: removed contacts (ID, when), so removals spread
    /// too instead of being undone by the next sync.
    pub removed: Vec<(String, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceCard {
    pub id: String,
    pub name: String,
    pub addrs: Vec<std::net::SocketAddr>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContactCard {
    pub id: String,
    pub name: String,
    pub addrs: Vec<std::net::SocketAddr>,
    pub manual_addr: Option<String>,
    /// The person it's grouped under (by name), if any.
    pub person: Option<String>,
    pub updated_ms: i64,
}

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
        version: u32,
    },
    PairAnswer {
        accepted: bool,
        name: String,
        /// The relation agreed: at most what was asked for.
        relation: crate::config::Relation,
    },
    /// Pairing initiator's final confirmation: its user also checked the code.
    PairConfirm,
    /// Reply to `Request::Sync`: the server's state for the client.
    Sync(SyncState),
    /// A chat attachment is waiting for the receiver to accept it; it will
    /// fetch it with `ChatFetch` (or send `ChatDecline`).
    Pending,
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

pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("peer sent an oversized frame ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}

/// Reads a message and turns protocol-level `Error`/`Rejected` replies
/// into Rust errors, so callers can `?` through the happy path.
pub async fn expect_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg> {
    match read_msg(r).await? {
        Msg::Error(e) => bail!("{e}"),
        Msg::Rejected(e) => bail!("rejected: {e}"),
        m => Ok(m),
    }
}
