//! Tests of the messages and their store.

use super::*;

#[test]
fn finds_links() {
    let parts = split_links("see https://example.com/a?b=1, and http://x.io.");
    assert_eq!(
        parts,
        vec![
            (false, "see "),
            (true, "https://example.com/a?b=1"),
            (false, ", and "),
            (true, "http://x.io"),
            (false, "."),
        ]
    );
    assert_eq!(split_links("no links"), vec![(false, "no links")]);
    assert_eq!(split_links("https://"), vec![(false, "https://")]);
}

#[test]
fn store_roundtrip_and_dedupe() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::new(dir.path());
    let m = Message {
        id: "a".into(),
        ts: 1,
        outgoing: true,
        body: Body::Text("hi".into()),
        status: Status::Sending,
        path: None,
        receipt: false,
    };
    s.add("peer", m).unwrap();
    assert_eq!(
        s.messages("peer").len(),
        1,
        "added once, not read back twice"
    );
    s.set_status("peer", "a", Status::Delivered).unwrap();
    // One holder at a time: the next store opens it after this one.
    drop(s);
    let mut s2 = Store::new(dir.path());
    assert_eq!(s2.messages("peer").len(), 1);
    assert_eq!(s2.messages("peer")[0].status, Status::Delivered);
    assert!(s2.contains("peer", "a"));
}

/// Another process has the history, as the version before while it closes:
/// nothing to show, nothing changed, and all of it there once it is free.
#[test]
fn history_held_by_another_process_is_read_later() {
    let dir = tempfile::tempdir().unwrap();
    let m = |id: &str| Message {
        id: id.into(),
        ts: 1,
        outgoing: false,
        body: Body::Text("hi".into()),
        status: Status::Read,
        path: None,
        receipt: true,
    };
    let mut before = Store::new(dir.path());
    before.add("peer", m("a")).unwrap();

    let mut s = Store::new(dir.path());
    assert!(!s.open_again(), "not wanted yet");
    assert!(s.messages("peer").is_empty());
    assert!(s.add("peer", m("b")).is_err());
    assert!(s.delete_chat("peer").is_err(), "not known to be empty");
    assert!(!s.open_again(), "still held");
    assert!(s.is_held_elsewhere());
    drop(before);

    // Read by something else first: it is still told.
    assert_eq!(s.messages("peer").len(), 1);
    assert!(!s.is_held_elsewhere());
    assert!(s.open_again());
    assert!(!s.open_again(), "told once");
    assert_eq!(s.messages("peer").len(), 1);
    assert!(s.contains("peer", "a"));
}

#[test]
fn delete_chat_removes_history_and_media() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::new(dir.path());
    let m = Message {
        id: "a".into(),
        ts: 1,
        outgoing: false,
        body: Body::Text("hi".into()),
        status: Status::Received,
        path: None,
        receipt: false,
    };
    s.add("peer", m).unwrap();
    s.unread.insert("peer".into(), 1);
    let media = s.media_dir("peer");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("pic.png"), b"x").unwrap();

    s.delete_chat("peer").unwrap();
    assert!(!media.exists());
    assert!(!s.unread.contains_key("peer"));
    // Deleting a chat that never existed is fine.
    s.delete_chat("nobody").unwrap();
    drop(s);
    assert!(Store::new(dir.path()).messages("peer").is_empty());
}

#[test]
fn statuses_and_read_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::new(dir.path());
    let msg = |id: &str, outgoing: bool, status: Status| Message {
        id: id.into(),
        ts: 1,
        outgoing,
        body: Body::Text("hi".into()),
        status,
        path: None,
        receipt: false,
    };
    // Outgoing: waiting for an offline device, then read by it.
    s.add("dev", msg("out", true, Status::Waiting)).unwrap();
    assert_eq!(s.waiting("dev").len(), 1);
    assert_eq!(
        s.read_by_peer("dev", &["out".into(), "nope".into()])
            .unwrap(),
        ["out"]
    );
    assert_eq!(s.get("dev", "out").unwrap().status, Status::Read);
    assert!(s.waiting("dev").is_empty());
    // Incoming: seen here, receipt due until the sender confirms it.
    s.add("dev", msg("in", false, Status::Received)).unwrap();
    assert_eq!(s.mark_seen("dev").unwrap(), ["in"]);
    assert_eq!(s.get("dev", "in").unwrap().status, Status::Read);
    assert_eq!(s.receipts_due("dev"), ["in"]);
    s.receipts_sent("dev", &["in".into()]).unwrap();
    assert!(s.receipts_due("dev").is_empty());
    // A copy can move a message forward to read, never back.
    assert!(!s.merge("dev", msg("out", true, Status::Delivered)).unwrap());
    drop(s);
    // All of it survives a restart.
    let mut s = Store::new(dir.path());
    assert!(s.get("dev", "in").unwrap().receipt);
}

#[test]
fn deletions_stay_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::new(dir.path());
    let msg = |id: &str, ts: i64| Message {
        id: id.into(),
        ts,
        outgoing: true,
        body: Body::Text(format!("hi {id}")),
        status: Status::Delivered,
        path: None,
        receipt: false,
    };
    for (id, ts) in [("a", 10), ("b", 20), ("c", 30), ("d", 40)] {
        s.add("dev", msg(id, ts)).unwrap();
    }
    // One message; then a range [15, 35): b and c.
    let one = s.delete("dev", "a").unwrap();
    let range = s.delete_range("dev", 15, 35, true).unwrap();
    let ids: Vec<String> = s.messages("dev").iter().map(|m| m.id.clone()).collect();
    assert_eq!(ids, ["d"]);
    // Copies (from another device) don't bring them back...
    for (id, ts) in [("a", 10), ("b", 20), ("c", 30)] {
        assert!(!s.merge("dev", msg(id, ts)).unwrap(), "{id} came back");
    }
    // ...but a new message outside the range is fine.
    assert!(s.merge("dev", msg("e", 50)).unwrap());
    // Both are passed on; a retention limit isn't.
    s.delete_range("dev", 0, 12, false).unwrap();
    assert_eq!(s.deletions_since(0), vec![one.clone(), range.clone()]);
    // Applying another device's deletion, and the catch-up position,
    // survive a restart.
    let theirs = Deletion::Message {
        peer: "dev".into(),
        id: "d".into(),
        at: 1,
    };
    assert!(s.apply(&theirs, true).unwrap());
    s.set_caught_up("other", 1234).unwrap();
    drop(s);
    let mut s = Store::new(dir.path());
    assert_eq!(s.caught_up("other"), 1234);
    assert_eq!(s.caught_up("nobody"), 0);
    assert!(!s.merge("dev", msg("d", 40)).unwrap());
    let ids: Vec<String> = s.messages("dev").iter().map(|m| m.id.clone()).collect();
    assert_eq!(ids, ["e"]);
    // Deleting the chat: everything up to now, and its received media.
    s.delete_chat("dev").unwrap();
    assert!(s.messages("dev").is_empty());
    assert!(!s.merge("dev", msg("e", 50)).unwrap());
}

#[test]
fn usage_counts_the_database_and_received_media() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::new(dir.path());
    assert_eq!(s.usage(), (0, 0));
    s.add(
        "dev",
        Message {
            id: "a".into(),
            ts: 1,
            outgoing: false,
            body: Body::Text("hi".into()),
            status: Status::Received,
            path: None,
            receipt: false,
        },
    )
    .unwrap();
    let media = s.media_dir("dev");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("a.png"), vec![0u8; 1000]).unwrap();
    std::fs::write(media.join("b.png"), vec![0u8; 500]).unwrap();
    let (db, attachments) = s.usage();
    assert!(db > 0);
    assert_eq!(attachments, 1500);
}
