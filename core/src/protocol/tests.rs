//! Tests of the messages: their encoding is pinned in `wire-v1.txt`.

use super::*;
use remotesync_coord::version::Version;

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
    let pinned = include_str!("../wire-v1.txt");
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
