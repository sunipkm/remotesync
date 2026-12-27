//! Tests of the pace and of scanning folders.

use super::*;

#[tokio::test]
async fn a_rate_limit_paces_what_is_sent() {
    let start = std::time::Instant::now();
    let mut pace = Pace::new(Some(1000));
    for _ in 0..4 {
        pace.after(128 << 10).await;
    }
    // 512 KiB at 1000 KiB/s: about half a second.
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(500), "{took:?}");
    assert!(took < Duration::from_millis(900), "{took:?}");
    let mut none = Pace::new(None);
    none.after(1 << 30).await;
}

#[test]
fn scanning_takes_complete_visible_files_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path();
    std::fs::create_dir_all(f.join("sub")).unwrap();
    std::fs::create_dir_all(f.join("sent")).unwrap();
    let at = |p: &str, ms: u64| {
        std::fs::write(f.join(p), p).unwrap();
        let t = std::time::UNIX_EPOCH + Duration::from_millis(ms);
        std::fs::File::options()
            .write(true)
            .open(f.join(p))
            .unwrap()
            .set_modified(t)
            .unwrap();
    };
    at("b.fits", 2_000);
    at("sub/a.fits", 1_000);
    at(".b.fits.tmp", 500);
    at("sent/old.fits", 100);
    std::fs::write(f.join("fresh.fits"), b"x").unwrap();
    let w = Watch {
        device: "d".into(),
        name: "camera".into(),
        folder: f.to_path_buf(),
        every: Default::default(),
        sent: Some(f.join("sent")),
        gps_clock: false,
        settle_seconds: 5,
    };
    let rels: Vec<String> = scan(&w).into_iter().map(|x| x.rel).collect();
    assert_eq!(rels, ["sub/a.fits", "b.fits"]);
}
