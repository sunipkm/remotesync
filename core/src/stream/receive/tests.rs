//! Tests of naming and placing files.

use remotesync_stream::records::{free_name, place};

#[test]
fn taken_names_get_another() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("img.fits");
    assert_eq!(free_name(&a), a);
    std::fs::write(&a, b"1").unwrap();
    assert_eq!(free_name(&a), dir.path().join("img~1.fits"));
}

#[test]
fn placing_keeps_the_time_and_never_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join(".x.part");
    std::fs::write(&part, b"data").unwrap();
    let dest = dir.path().join("a").join("b.bin");
    let at = place(&part, &dest, Some(1_700_000_000_000)).unwrap();
    assert_eq!(at, dest);
    assert!(!part.exists());
    let m = std::fs::metadata(&dest).unwrap().modified().unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
        1_700_000_000_000
    );
    std::fs::write(&part, b"other").unwrap();
    assert_eq!(
        place(&part, &dest, None).unwrap(),
        dir.path().join("a").join("b~1.bin")
    );
}
