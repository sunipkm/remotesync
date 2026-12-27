//! Wire protocol: length-prefixed (u32 big-endian) postcard frames over a
//! mutually-authenticated TLS 1.3 stream.
//!
//! Each TCP connection carries exactly one operation: the client sends a
//! [`Msg::Request`], the server answers, and for transfers both sides then
//! run the sync exchange in `sync.rs`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use remotesync_coord::version::{Version, Window};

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
mod tests {
    use super::*;

    #[test]
    fn requests_and_services_have_their_traffic_classes() {
        use crate::transport::Class;
        let service = |name: &str| Request::Service { name: name.into() }.class();
        assert_eq!(service("remotesync.desktop/1"), Class::RealTime);
        assert_eq!(service("remotesync.input/2"), Class::RealTime);
        assert_eq!(service("remotesync.tunnel/1"), Class::Interactive);
        assert_eq!(service("remotesync.stream/1"), Class::Instrument);
        assert_eq!(service("nasd.ingest/1"), Class::Bulk);
        assert_eq!(service("remotesync.unknown/1"), Class::Bulk);
        assert_eq!(Request::Echo.class(), Class::Interactive);
        assert_eq!(Request::Fill { bytes: 1 }.class(), Class::Bulk);
        assert_eq!(
            Request::ChatText {
                id: String::new(),
                ts: 0,
                text: String::new()
            }
            .class(),
            Class::Interactive
        );
        // Sent first to last.
        let order = [
            Class::RealTime,
            Class::Interactive,
            Class::Instrument,
            Class::Bulk,
        ]
        .map(Class::priority);
        assert!(order.windows(2).all(|w| w[0] > w[1]), "{order:?}");
        assert!(
            Class::Bulk.priority() > 0,
            "above a stream left unclassified"
        );
    }

    /// One sample of every message kind, by name.
    fn samples() -> Vec<(&'static str, Msg)> {
        use crate::chat::{Body, Deletion, FileKind, Message, Status};
        let s = |x: &str| x.to_string();
        let msg = Message {
            id: s("m1"),
            ts: 1_700_000_000_000,
            outgoing: true,
            body: Body::File {
                name: s("a.jpg"),
                size: 9,
                kind: FileKind::Image,
            },
            status: Status::Failed(s("x")),
            path: Some("/p".into()),
            receipt: true,
        };
        let entry = DirEntry {
            name: s("d"),
            is_dir: true,
            size: 1,
            mtime: 2,
            hidden: false,
        };
        let r = |name, req| (name, Msg::Request(req));
        vec![
            r("req.hello", Request::Hello { name: s("n") }),
            r("req.list", Request::List { path: s("p") }),
            r(
                "req.push",
                Request::Push(PushOffer {
                    sender_name: s("n"),
                    dest: Some(s("d")),
                    items: vec![s("i")],
                    total_files: 1,
                    total_bytes: 2,
                    delete: true,
                    include_ignored: false,
                }),
            ),
            r(
                "req.pull",
                Request::Pull {
                    paths: vec![s("p")],
                    delete: false,
                    include_ignored: true,
                },
            ),
            r(
                "req.chat_text",
                Request::ChatText {
                    id: s("i"),
                    ts: -1,
                    text: s("hi"),
                },
            ),
            r("req.chat_read", Request::ChatRead { ids: vec![s("i")] }),
            r(
                "req.chat_file",
                Request::ChatFile {
                    id: s("i"),
                    ts: 3,
                    name: s("f"),
                    size: 4,
                },
            ),
            r(
                "req.search",
                Request::Search {
                    path: s("p"),
                    query: s("q"),
                    include_hidden: true,
                },
            ),
            r("req.sync", Request::Sync(SyncState::default())),
            r("req.chat_fetch", Request::ChatFetch { id: s("i") }),
            r("req.chat_decline", Request::ChatDecline { id: s("i") }),
            r("req.probe", Request::Probe { bytes: 5 }),
            r("req.echo", Request::Echo),
            r("req.fill", Request::Fill { bytes: 5 }),
            r(
                "req.chat_copy",
                Request::ChatCopy {
                    peer: s("p"),
                    msg: msg.clone(),
                    media: true,
                },
            ),
            r(
                "req.chat_catch_up",
                Request::ChatCatchUp {
                    since: 6,
                    after: Some((7, s("i"))),
                },
            ),
            r(
                "req.chat_deleted",
                Request::ChatDeleted {
                    deletions: vec![
                        Deletion::Message {
                            peer: s("p"),
                            id: s("i"),
                            at: 8,
                        },
                        Deletion::Range {
                            peer: s("p"),
                            from: 1,
                            to: 2,
                            at: 3,
                        },
                    ],
                },
            ),
            r(
                "req.chat_media",
                Request::ChatMedia {
                    peer: s("p"),
                    id: s("i"),
                },
            ),
            r("req.service", Request::Service { name: s("x/1") }),
            (
                "hello",
                Msg::Hello {
                    name: s("n"),
                    version: Version::new(1, 0),
                },
            ),
            ("sync", Msg::Sync(SyncState::default())),
            ("pending", Msg::Pending),
            ("chat_page", Msg::ChatPage(vec![1, 2])),
            ("listing", Msg::Listing(vec![entry.clone()])),
            ("accepted", Msg::Accepted),
            ("awaiting_approval", Msg::AwaitingApproval),
            ("rejected", Msg::Rejected(s("r"))),
            ("error", Msg::Error(s("e"))),
            (
                "entries",
                Msg::Entries(vec![FileEntry {
                    path: s("p"),
                    kind: EntryKind::File,
                    size: 1,
                    mtime_s: 2,
                    mtime_ns: 3,
                    mode: 0o644,
                }]),
            ),
            ("entries_end", Msg::EntriesEnd),
            (
                "file_begin",
                Msg::FileBegin {
                    idx: 1,
                    mode: XferMode::Full,
                },
            ),
            ("data", Msg::Data(vec![9, 8])),
            (
                "block",
                Msg::Block {
                    offset: 1,
                    data: vec![2],
                },
            ),
            ("file_end", Msg::FileEnd { hash: [7; 32] }),
            (
                "file_failed",
                Msg::FileFailed {
                    idx: 1,
                    reason: s("r"),
                },
            ),
            ("done", Msg::Done),
            ("plan", Msg::Plan { files: 1, bytes: 2 }),
            ("need_full", Msg::NeedFull { idx: 1 }),
            (
                "need_delta",
                Msg::NeedDelta {
                    idx: 1,
                    signature: vec![3],
                },
            ),
            (
                "need_blocks",
                Msg::NeedBlocks {
                    idx: 1,
                    block_size: 2,
                    hashes: vec![[4; 32]],
                },
            ),
            ("needs_end", Msg::NeedsEnd),
            (
                "summary",
                Msg::Summary(Summary {
                    files_total: 1,
                    files_transferred: 2,
                    files_failed: 3,
                    bytes_sent: 4,
                    bytes_logical: 5,
                    deleted: 6,
                }),
            ),
            ("cancelled", Msg::Cancelled),
            (
                "search_results",
                Msg::SearchResults {
                    hits: vec![SearchHit {
                        path: s("p"),
                        entry,
                    }],
                    truncated: true,
                },
            ),
            (
                "unsupported",
                Msg::Unsupported {
                    version: Version::new(1, 0),
                },
            ),
        ]
    }

    /// The protocol's major-version contract: what a 1.x device sends must
    /// mean the same to every other 1.x device. Each pinned line (in
    /// `wire-v<major>.txt`) must still encode exactly so; new message kinds
    /// (a minor version) are appended to the file. A pinned line that no
    /// longer matches is a breaking change: that takes a new major version
    /// (and a new file).
    #[test]
    fn wire_format_is_pinned() {
        assert_eq!(
            PROTOCOL.current.major, 1,
            "a new major needs a new wire-vN.txt"
        );
        let pinned = include_str!("wire-v1.txt");
        let now: Vec<(String, String)> = samples()
            .into_iter()
            .map(|(name, m)| {
                let hex: String = postcard::to_stdvec(&m)
                    .unwrap()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                (name.to_string(), hex)
            })
            .collect();
        let mut broken = Vec::new();
        for line in pinned
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        {
            let (name, hex) = line.split_once(' ').unwrap();
            match now.iter().find(|(n, _)| n == name) {
                Some((_, h)) if h == hex => {}
                Some((_, h)) => broken.push(format!("{name}: pinned {hex}, now {h}")),
                None => broken.push(format!("{name}: no longer sampled")),
            }
        }
        assert!(
            broken.is_empty(),
            "BREAKING wire change (needs a new major protocol version):\n{}",
            broken.join("\n")
        );
        let new: Vec<String> = now
            .iter()
            .filter(|(n, _)| !pinned.lines().any(|l| l.split(' ').next() == Some(n)))
            .map(|(n, h)| format!("{n} {h}"))
            .collect();
        assert!(
            new.is_empty(),
            "new message kinds: append these lines to core/src/wire-v1.txt and raise \
             PROTOCOL's minor version:\n{}",
            new.join("\n")
        );
    }

    /// A newer device's request (a kind appended in a later minor) reads
    /// as unknown, not as an error, so it can be answered `Unsupported`.
    #[tokio::test]
    async fn unknown_requests_are_told_apart() {
        // Msg::Request (0), then a Request variant index far past the end.
        let frame = [0u8, 0x7f, 1, 2, 3];
        let mut wire = (frame.len() as u32).to_be_bytes().to_vec();
        wire.extend_from_slice(&frame);
        assert!(read_request(&mut &wire[..]).await.unwrap().is_none());
        let mut ok = Vec::new();
        write_msg(&mut ok, &Msg::Request(Request::Probe { bytes: 1 }))
            .await
            .unwrap();
        assert!(matches!(
            read_request(&mut &ok[..]).await.unwrap(),
            Some(Msg::Request(Request::Probe { bytes: 1 }))
        ));
    }

    #[test]
    fn packed_pages_round_trip_and_bombs_are_refused() {
        let page = ChatPage {
            copies: vec![],
            deletions: vec![crate::chat::Deletion::Range {
                peer: "dev".into(),
                from: 0,
                to: 10,
                at: 5,
            }],
            more: true,
        };
        let back: ChatPage = unpack(&pack(&page).unwrap()).unwrap();
        assert!(back.more);
        assert_eq!(back.deletions, page.deletions);
        // Something tiny that would unpack past the frame limit.
        let bomb = miniz_oxide::deflate::compress_to_vec(&vec![0u8; MAX_FRAME + 1], 9);
        assert!(bomb.len() < 1 << 20);
        assert!(unpack::<ChatPage>(&bomb).is_err());
        assert!(unpack::<ChatPage>(b"not deflate").is_err());
    }
}
