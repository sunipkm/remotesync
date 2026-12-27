//! Tests of what an outbox holds, spills and drops.

use std::path::Path;

use bytes::Bytes;
use remotesync_stream::proto::{Boundary, Format, Memory};

use super::encoding::{decode_records, encode_records};
use super::*;

#[test]
fn making_room_drops_records_not_yet_sent() {
    let dir = tempfile::tempdir().unwrap();
    let mut def = Open::records("nas", "gps", Format::Jsonl, Boundary::Hour);
    def.memory = Memory {
        items: Some(10),
        bytes: None,
    };
    let ob = Outbox::open(dir.path().join("gps"), def, "nas".into()).unwrap();
    for i in 0..40 {
        ob.push_record(i, Clock::Network, vec![i as u8]).unwrap();
    }
    // Records 1-6 are sent: their segment stays; the next is dropped.
    ob.set_sent(6);
    let (from, to) = ob.drop_oldest_unsent().unwrap().unwrap();
    assert!(from > 6 && to >= from, "{from}-{to}");
    assert_eq!(ob.take_dropped(), vec![(from, to)]);
    let left: Vec<u64> = ob
        .records_after(0, 100, usize::MAX)
        .unwrap()
        .iter()
        .map(|r| r.seq)
        .collect();
    assert!(left.contains(&1) && !left.contains(&from));
}

fn outbox(dir: &Path, durable: bool, items: u64) -> Arc<Outbox> {
    let mut def = Open::records("nas", "gps", Format::Jsonl, Boundary::Hour);
    def.durable = durable;
    def.memory = Memory {
        items: Some(items),
        bytes: None,
    };
    Outbox::open(dir.to_path_buf(), def, "id".into()).unwrap()
}

fn push(ob: &Outbox, n: u64) {
    for k in 0..n {
        ob.push_record(k as i64, Clock::Network, vec![k as u8])
            .unwrap();
    }
}

#[test]
fn beyond_memory_records_go_to_disk_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let ob = outbox(dir.path(), true, 4);
    push(&ob, 10);
    let h = ob.held();
    assert!(h.disk_records > 0 && h.memory_items <= 4, "{h:?}");
    let got = ob.records_after(0, 100, usize::MAX).unwrap();
    assert_eq!(
        got.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<_>>()
    );
    // Acknowledged: gone, from disk too.
    ob.ack(7).unwrap();
    assert_eq!(ob.records_after(0, 100, usize::MAX).unwrap().len(), 3);
    ob.ack(10).unwrap();
    assert_eq!(ob.held().disk_records, 0);
}

#[test]
fn without_durability_the_oldest_are_dropped_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let ob = outbox(dir.path(), false, 3);
    push(&ob, 6);
    assert_eq!(
        ob.records_after(0, 100, usize::MAX)
            .unwrap()
            .iter()
            .map(|r| r.seq)
            .collect::<Vec<_>>(),
        [4, 5, 6]
    );
    assert_eq!(ob.take_dropped(), [(1, 3)]);
    assert_eq!(ob.held().dropped, 3);
}

#[test]
fn numbers_only_increase_across_restarts_and_what_was_held_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let ob = outbox(dir.path(), true, 100);
    push(&ob, 3);
    ob.persist().unwrap();
    drop(ob);
    let ob = outbox(dir.path(), true, 100);
    assert_eq!(ob.records_after(0, 10, usize::MAX).unwrap().len(), 3);
    push(&ob, 1);
    let last = ob
        .records_after(0, 10, usize::MAX)
        .unwrap()
        .last()
        .unwrap()
        .seq;
    assert!(last > 3, "{last}");
    // A receiver ahead of the numbers (records sent from memory, then a
    // crash): new ones are numbered after it.
    ob.ack(5_000_000).unwrap();
    push(&ob, 1);
    assert!(ob.records_after(0, 10, usize::MAX).unwrap()[0].seq > 5_000_000);
}

#[test]
fn files_spill_into_the_backlog_folder_with_their_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut def = Open::files("nas", "camera", remotesync_stream::proto::Every::Day);
    def.memory = Memory {
        items: Some(1),
        bytes: None,
    };
    let ob = Outbox::open(dir.path().to_path_buf(), def, "id".into()).unwrap();
    for n in ["a.fits", "b.fits", "c.fits"] {
        ob.push_file(
            n.into(),
            1_700_000_000_000,
            Clock::Network,
            3,
            FileData::Bytes(Bytes::from_static(b"abc")),
        )
        .unwrap();
    }
    let spilled = dir.path().join("files").join("a.fits");
    assert_eq!(std::fs::read(&spilled).unwrap(), b"abc");
    let m = std::fs::metadata(&spilled).unwrap().modified().unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
        1_700_000_000_000
    );
    assert_eq!(ob.files().len(), 1);
    assert_eq!(
        FileData::Bytes(Bytes::from_static(b"abc")).hash(3).unwrap(),
        blake3::hash(b"abc").to_hex().to_string()
    );
}

#[test]
fn batches_encode_and_decode() {
    let recs = vec![Rec {
        seq: 0,
        time_ms: -5,
        clock: Clock::Gps,
        data: b"xyz".to_vec(),
    }];
    assert_eq!(decode_records(&encode_records(&recs), false).unwrap(), recs);
    assert!(decode_records(&encode_records(&recs)[..5], false).is_err());
}
