//! Tests of the engine, both sides in one process.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::file::receive_file;
use super::receive::{Need, need_msg};
use super::send::send_blocks;
use super::*;
use crate::protocol::Summary;
use crate::{Locked, fsutil};

/// Runs a full sender/receiver exchange over an in-memory duplex pipe.
async fn sync_dirs(src: &[PathBuf], dest: &Path, delete: bool) -> Summary {
    sync_into(src, dest, delete, false, Default::default()).await
}

async fn sync_into(
    src: &[PathBuf],
    dest: &Path,
    delete: bool,
    rename: bool,
    journal: Arc<Mutex<Journal>>,
) -> Summary {
    sync_full(src, dest, delete, rename, journal, true).await
}

/// `gitignore`: apply ignore rules on both ends (send side and
/// `delete` protection), as with the setting on and no override.
async fn sync_full(
    src: &[PathBuf],
    dest: &Path,
    delete: bool,
    rename: bool,
    journal: Arc<Mutex<Journal>>,
    gitignore: bool,
) -> Summary {
    let (mut a, mut b) = tokio::io::duplex(1 << 20);
    let manifest = fsutil::build_manifest(src, gitignore).unwrap();
    let send_prog = Arc::new(Progress::default());
    let recv_prog = Arc::new(Progress::default());
    let sp = send_prog.clone();
    let send = tokio::spawn(async move { send(&mut a, manifest, sp).await });
    let recv = receive(
        &mut b,
        ReceiveOptions {
            dest: dest.to_path_buf(),
            delete,
            journal,
            rename_existing_roots: rename,
            protect_ignored: gitignore,
        },
        recv_prog.clone(),
    )
    .await
    .unwrap();
    let sent = send.await.unwrap().unwrap();
    assert_eq!(sent.files_transferred, recv.files_transferred);
    // Progress ends at exactly 100% on both sides, whatever the mode.
    for (side, p) in [("sender", &send_prog), ("receiver", &recv_prog)] {
        assert_eq!(
            p.done_bytes.load(Ordering::Relaxed),
            p.total_bytes.load(Ordering::Relaxed),
            "{side} progress bytes"
        );
        assert_eq!(
            p.done_files.load(Ordering::Relaxed),
            p.total_files.load(Ordering::Relaxed),
            "{side} progress files"
        );
    }
    recv
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[tokio::test]
async fn full_then_noop_then_delta_then_delete() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let proj = src.path().join("proj");
    std::fs::create_dir_all(proj.join("sub/empty")).unwrap();
    let big = pseudo_random(300_000, 1);
    std::fs::write(proj.join("sub/data.bin"), &big).unwrap();
    std::fs::write(proj.join("readme.txt"), b"hello").unwrap();
    std::fs::write(proj.join("zero"), b"").unwrap();

    let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
    assert_eq!(
        (s.files_total, s.files_transferred, s.files_failed),
        (3, 3, 0)
    );
    let out = dst.path().join("proj");
    assert_eq!(std::fs::read(out.join("sub/data.bin")).unwrap(), big);
    assert!(out.join("sub/empty").is_dir());
    assert_eq!(std::fs::read(out.join("zero")).unwrap(), b"");

    // Unchanged: quick check skips everything.
    let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
    assert_eq!(s.files_transferred, 0);

    // Insert bytes near the start: a delta should carry far less than
    // the whole file.
    let mut edited = big.clone();
    edited.splice(1000..1000, b"INSERTED".iter().copied());
    std::fs::write(proj.join("sub/data.bin"), &edited).unwrap();
    let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
    assert_eq!(s.files_transferred, 1);
    assert!(s.bytes_sent < 20_000, "delta too big: {}", s.bytes_sent);
    assert_eq!(std::fs::read(out.join("sub/data.bin")).unwrap(), edited);

    // Extraneous receiver file is removed only with delete.
    std::fs::write(out.join("stale.txt"), b"x").unwrap();
    sync_dirs(std::slice::from_ref(&proj), dst.path(), false).await;
    assert!(out.join("stale.txt").exists());
    let s = sync_dirs(std::slice::from_ref(&proj), dst.path(), true).await;
    assert_eq!(s.deleted, 1);
    assert!(!out.join("stale.txt").exists());
    assert!(out.join("readme.txt").exists());
}

/// Runs a transfer that the receiver cancels once `after` bytes have
/// arrived. Returns the receiver's journal.
async fn cancelled_run(src: &Path, dest: &Path, after: u64) -> Arc<Mutex<Journal>> {
    cancelled_run_into(src, dest, after, false, Default::default()).await
}

async fn cancelled_run_into(
    src: &Path,
    dest: &Path,
    after: u64,
    rename: bool,
    journal: Arc<Mutex<Journal>>,
) -> Arc<Mutex<Journal>> {
    let (mut a, mut b) = tokio::io::duplex(64 * 1024);
    let manifest = fsutil::build_manifest(&[src.to_path_buf()], true).unwrap();
    let sender = tokio::spawn(async move {
        let _ = send(&mut a, manifest, Arc::new(Progress::default())).await;
    });
    let prog = Arc::new(Progress::default());
    let p2 = prog.clone();
    let watcher = tokio::spawn(async move {
        while p2.done_bytes.load(Ordering::Relaxed) < after {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        p2.cancelled.store(true, Ordering::Relaxed);
    });
    let res = receive(
        &mut b,
        ReceiveOptions {
            dest: dest.to_path_buf(),
            delete: false,
            journal: journal.clone(),
            rename_existing_roots: rename,
            protect_ignored: true,
        },
        prog,
    )
    .await;
    assert!(res.is_err(), "transfer should have been cancelled");
    watcher.abort();
    drop(b);
    let _ = sender.await;
    journal
}

/// `.gitignore` rules, rsync `--filter=':- .gitignore'` style: ignored
/// files aren't sent, and `delete` doesn't remove ignored files (or
/// folders still holding them) at the destination. The override sends
/// and mirrors everything.
#[tokio::test]
async fn gitignore_rules_and_override() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let p = src.path().join("proj");
    let w = |rel: &str, data: &[u8]| {
        let f = p.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, data).unwrap();
    };
    w(".gitignore", b"target/\n*.log\n!keep.log\n");
    w("src/main.rs", b"fn main() {}");
    w("target/debug/app", b"binary");
    w("build.log", b"noise");
    w("keep.log", b"kept by negation");
    w("web/.gitignore", b"node_modules/\n");
    w("web/node_modules/x/index.js", b"dep");
    w("web/app.js", b"app");
    w(".hidden", b"hidden files are not ignored");
    w(".app.bin.remotesync-partial", b"never sent");

    let s = sync_full(
        std::slice::from_ref(&p),
        dst.path(),
        false,
        false,
        Default::default(),
        true,
    )
    .await;
    let out = dst.path().join("proj");
    for kept in [
        ".gitignore",
        "src/main.rs",
        "keep.log",
        "web/.gitignore",
        "web/app.js",
        ".hidden",
    ] {
        assert!(out.join(kept).exists(), "{kept} should be sent");
    }
    for ignored in [
        "target",
        "build.log",
        "web/node_modules",
        ".app.bin.remotesync-partial",
    ] {
        assert!(!out.join(ignored).exists(), "{ignored} should be ignored");
    }
    assert_eq!(s.files_total, 6);

    // Destination-only files: ignored ones survive --delete, the rest go.
    let dw = |rel: &str| {
        let f = out.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b"local").unwrap();
    };
    dw("target/release/app");
    dw("debug.log");
    dw("stale.txt");
    dw("old/notes.txt");
    dw("old/cache.log");
    dw(".x.remotesync-partial");
    let s = sync_full(
        std::slice::from_ref(&p),
        dst.path(),
        true,
        false,
        Default::default(),
        true,
    )
    .await;
    assert!(out.join("target/release/app").exists());
    assert!(out.join("debug.log").exists());
    assert!(
        out.join("old/cache.log").exists(),
        "ignored file in a doomed folder"
    );
    assert!(!out.join("old/notes.txt").exists());
    assert!(!out.join("stale.txt").exists());
    assert!(
        out.join(".x.remotesync-partial").exists(),
        "partials are never deleted"
    );
    assert_eq!(s.deleted, 2);

    // Override: everything is sent, and --delete mirrors exactly.
    sync_full(
        std::slice::from_ref(&p),
        dst.path(),
        true,
        false,
        Default::default(),
        false,
    )
    .await;
    assert_eq!(
        std::fs::read(out.join("target/debug/app")).unwrap(),
        b"binary"
    );
    assert!(out.join("web/node_modules/x/index.js").exists());
    assert!(out.join("build.log").exists());
    assert!(!out.join("target/release").exists());
    assert!(!out.join("debug.log").exists());
    assert!(!out.join("old").exists());
    assert!(
        !out.join(".app.bin.remotesync-partial").exists(),
        "partials are never sent"
    );
}

/// A drop into Downloads where the folder name was taken gets renamed
/// (`set (2)`); resuming it must continue there, not start `set (3)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_drop_continues_into_renamed_folder() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dir = src.path().join("set");
    std::fs::create_dir_all(&dir).unwrap();
    let data = pseudo_random(20 * 1024 * 1024, 5);
    std::fs::write(dir.join("big.bin"), &data).unwrap();
    std::fs::write(dir.join("small.txt"), b"hello").unwrap();
    std::fs::create_dir_all(dst.path().join("set")).unwrap();

    let journal =
        cancelled_run_into(&dir, dst.path(), 2 * 1024 * 1024, true, Default::default()).await;
    assert_eq!(journal.locked().roots["set"], "set (2)");
    let target = dst.path().join("set (2)/big.bin");
    let kept = std::fs::metadata(partial_path(&target)).unwrap().len();

    let s = sync_into(std::slice::from_ref(&dir), dst.path(), false, true, journal).await;
    assert_eq!(std::fs::read(&target).unwrap(), data);
    assert!(
        !dst.path().join("set (3)").exists(),
        "resume started a new copy"
    );
    assert!(
        s.bytes_sent < data.len() as u64 - kept + 1024 * 1024,
        "resume re-sent {} bytes",
        s.bytes_sent
    );
}

/// Files over `DELTA_MAX` resume in block mode: the partial is taken
/// over (renamed, not copied) and only the missing part is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_file_resumes_in_block_mode() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dir = src.path().join("set");
    std::fs::create_dir_all(&dir).unwrap();
    let data = pseudo_random((DELTA_MAX + 12 * 1024 * 1024) as usize, 9);
    std::fs::write(dir.join("huge.bin"), &data).unwrap();
    std::fs::write(dir.join("small.txt"), b"small").unwrap();

    cancelled_run(&dir, dst.path(), 40 * 1024 * 1024).await;
    let target = dst.path().join("set/huge.bin");
    let kept = std::fs::metadata(partial_path(&target)).unwrap().len();
    assert!(kept > 0 && kept < data.len() as u64);

    let s = sync_dirs(std::slice::from_ref(&dir), dst.path(), false).await;
    assert_eq!(std::fs::read(&target).unwrap(), data);
    assert!(!partial_path(&target).exists());
    let remaining = data.len() as u64 - kept;
    assert!(
        s.bytes_sent < remaining + 2 * 1024 * 1024,
        "block resume sent {} bytes for {remaining} missing",
        s.bytes_sent
    );
    let leftovers: Vec<_> = std::fs::read_dir(dst.path().join("set"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_transfer_resumes_from_partial() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dir = src.path().join("set");
    std::fs::create_dir_all(&dir).unwrap();
    let data = pseudo_random(20 * 1024 * 1024, 3);
    std::fs::write(dir.join("big.bin"), &data).unwrap();

    let journal = cancelled_run(&dir, dst.path(), 2 * 1024 * 1024).await;
    let target = dst.path().join("set/big.bin");
    let partial = partial_path(&target);
    assert!(
        !target.exists(),
        "an incomplete file is never moved into place"
    );
    let kept = std::fs::metadata(&partial).expect("partial kept").len();
    assert!(
        kept > 0 && kept < data.len() as u64,
        "partial has {kept} bytes"
    );
    {
        let j = journal.locked();
        assert_eq!(j.partials, vec![partial.clone()]);
        assert_eq!(j.created_dirs, vec![dst.path().join("set")]);
    }

    // Resume: only (roughly) the missing part is sent.
    let s = sync_dirs(std::slice::from_ref(&dir), dst.path(), false).await;
    assert_eq!(std::fs::read(&target).unwrap(), data);
    assert!(!partial.exists(), "partial removed once complete");
    let remaining = data.len() as u64 - kept;
    assert!(
        s.bytes_sent < remaining + 1024 * 1024,
        "resume sent {} bytes for {remaining} missing",
        s.bytes_sent
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_transfer_keeps_partial() {
    // The whole receive future dropped mid-file (disconnect, or the
    // cancel watchdog giving up): no code after an await runs, so only
    // the drop guard can keep the data.
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let file = src.path().join("big.bin");
    std::fs::write(&file, pseudo_random(20 * 1024 * 1024, 5)).unwrap();
    let (mut a, mut b) = tokio::io::duplex(64 * 1024);
    let manifest = fsutil::build_manifest(std::slice::from_ref(&file), true).unwrap();
    let sender = tokio::spawn(async move {
        let _ = send(&mut a, manifest, Arc::new(Progress::default())).await;
    });
    let prog = Arc::new(Progress::default());
    let journal: Arc<Mutex<Journal>> = Default::default();
    let fut = receive(
        &mut b,
        ReceiveOptions {
            dest: dst.path().to_path_buf(),
            delete: false,
            journal: journal.clone(),
            rename_existing_roots: false,
            protect_ignored: true,
        },
        prog.clone(),
    );
    let p2 = prog.clone();
    tokio::select! {
        _ = fut => panic!("should not finish"),
        _ = async { while p2.done_bytes.load(Ordering::Relaxed) < 2 << 20 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await; } } => {}
    }
    drop(b);
    let _ = sender.await;
    let partial = partial_path(&dst.path().join("big.bin"));
    assert!(std::fs::metadata(&partial).unwrap().len() > 0);
    assert_eq!(journal.locked().partials, vec![partial]);
    // No stray temp files.
    let names: Vec<String> = std::fs::read_dir(dst.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![".big.bin.remotesync-partial".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_removes_only_what_the_transfer_created() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dir = src.path().join("set");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("a-small.txt"), b"small").unwrap();
    std::fs::write(dir.join("keep.txt"), b"new version").unwrap();
    std::fs::write(dir.join("sub/z-big.bin"), pseudo_random(20 << 20, 9)).unwrap();
    // A file the receiver already had: an update must never be undone.
    std::fs::create_dir_all(dst.path().join("set")).unwrap();
    std::fs::write(dst.path().join("set/keep.txt"), b"old").unwrap();

    let journal = cancelled_run(&dir, dst.path(), 2 << 20).await;
    assert!(dst.path().join("set/a-small.txt").exists());
    let removed = journal.locked().discard();
    assert!(removed >= 3, "removed {removed}");
    assert!(!dst.path().join("set/a-small.txt").exists());
    assert!(!dst.path().join("set/sub").exists());
    assert!(!partial_path(&dst.path().join("set/sub/z-big.bin")).exists());
    assert!(
        dst.path().join("set/keep.txt").exists(),
        "pre-existing file kept"
    );
    assert!(journal.locked().is_empty());
}

#[test]
fn block_mode_patches_in_place() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let f = src.path().join("big.bin");
        let dst_f = dst.path().join("big.bin");
        let mut data = pseudo_random(3 * 1024 * 1024 + 123, 7);
        std::fs::write(&dst_f, &data).unwrap();
        data[1_500_000] ^= 0xff;
        data.extend_from_slice(b"tail");
        std::fs::write(&f, &data).unwrap();

        // Drive the block path directly (the receiver only picks it for
        // files over DELTA_MAX, too big for a unit test).
        let Msg::NeedBlocks {
            block_size, hashes, ..
        } = need_msg(0, Need::Blocks, &dst_f, 0).unwrap()
        else {
            panic!()
        };
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let entry = fsutil::build_manifest(std::slice::from_ref(&f), true)
            .unwrap()
            .entries
            .remove(0);
        let prog = Progress::default();
        let sender = {
            let f = f.clone();
            tokio::spawn(async move {
                let p = Progress::default();
                send_blocks(&mut a, 0, entry.size, &f, block_size, &hashes, &p)
                    .await
                    .unwrap()
            })
        };
        let Msg::FileBegin { mode, .. } = expect_msg(&mut b).await.unwrap() else {
            panic!()
        };
        let journal = Mutex::new(Journal::default());
        let wire = receive_file(&mut b, mode, &entry, &dst_f, None, &journal, &prog)
            .await
            .unwrap()
            .unwrap();
        let sent = sender.await.unwrap();
        assert_eq!(wire, sent);
        assert!(sent <= 2 * 1024 * 1024, "sent {sent}");
        assert_eq!(std::fs::read(&dst_f).unwrap(), data);
    });
}
