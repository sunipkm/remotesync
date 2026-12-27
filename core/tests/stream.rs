//! Streams end to end: a manager (a NAS) takes a camera's files, which
//! arrive in its repository, grouped by day, and leave the camera.
//!
//! `cargo test -p remotesync-core --test stream`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::config::Relation;
use remotesync_core::node::Node;
use remotesync_server::{App, auth, config, db::Db};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn server() -> (remotesync_server::Running, String) {
    let api = free_port();
    let public = format!("http://127.0.0.1:{api}");
    let cfg = config::Config {
        public_url: public.clone(),
        listen: format!("127.0.0.1:{api}").parse().unwrap(),
        database: "unused".into(),
        cert: None,
        key: None,
        github: None,
        relay: Some(config::Relay {
            url: public.clone(),
            quic_listen: None,
            client_rate: None,
            punch_listen: Some(vec!["127.0.0.1:0".parse().unwrap(); 2]),
        }),
        limits: Default::default(),
        admin_socket: None,
        releases: String::new(),
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
        ..Default::default()
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

fn device(name: &str, dir: &tempfile::TempDir) -> Arc<Node> {
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    node
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn a_cameras_files_reach_the_nas() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

/// A NAS (a manager with a repository) and a camera of its fleet with
/// Stream In on the NAS; and another managed device without it.
struct Lab {
    _server: remotesync_server::Running,
    nas: Arc<Node>,
    camera: Arc<Node>,
    other: Arc<Node>,
    dirs: Vec<tempfile::TempDir>,
    repo: std::path::PathBuf,
    cid: String,
    nid: String,
}

async fn lab() -> Lab {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Who};
    use remotesync_coord::proto::Role;
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, url) = server().await;
    running
        .app
        .admin(Request::CreateService { name: "lab".into() })
        .unwrap();
    let svc = running.app.db.account_by_login("lab").unwrap().unwrap();
    let admin_key = |name: &str, manage| {
        let out = running
            .app
            .admin(Request::CreateKey {
                account: svc.id,
                name: name.into(),
                hours: 1,
                role: Role::Both,
                manage,
            })
            .unwrap();
        out.split_whitespace().next().unwrap().to_string()
    };
    let signed_in = |node: &Arc<Node>| {
        let st = node.account.locked();
        st.status == Status::Online && st.remote().is_some()
    };
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (nas, camera, other) = (
        device("lab-nas", &dirs[0]),
        device("camera", &dirs[1]),
        device("other-box", &dirs[2]),
    );
    // Keys enroll managed devices: headless ones.
    for d in [&nas, &camera, &other] {
        d.cli.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    nas.sign_in_with(&url, Some(admin_key("lab-nas-key", true)))
        .unwrap();
    other
        .sign_in_with(&url, Some(admin_key("other-key", false)))
        .unwrap();
    until("the NAS signed in", || signed_in(&nas)).await;
    let caps = Caps {
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(nas.id().to_string()),
            gets: Gets::default(),
            extra: Default::default(),
        }]),
        ..Caps::preset(Role::Sender)
    };
    nas.create_enroll_key("camera-key", 1, Role::Sender, Some(caps))
        .unwrap();
    let mut key = None;
    until("the fleet key", || {
        key = nas.account.locked().new_key.take().map(|k| k.key);
        key.is_some()
    })
    .await;
    camera.sign_in_with(&url, key).unwrap();
    until("all signed in", || signed_in(&camera) && signed_in(&other)).await;
    let (cid, nid) = (camera.id().to_string(), nas.id().to_string());
    until("the NAS and the camera know each other", || {
        nas.config.locked().relation(&cid) == Some(Relation::Device)
            && camera.config.locked().relation(&nid) == Some(Relation::Device)
    })
    .await;

    // The NAS: a repository, and Stream In for the camera.
    let repo = dirs[0].path().join("inbox");
    nas.config.locked().streams.repository = Some(repo.clone());
    let nas_key = nas.account.locked().me.as_ref().unwrap().key.clone();
    nas.set_device_caps(
        &nas_key,
        Caps {
            manage: true,
            stream_in: true,
            accept: Accept::Selection(vec![Entry {
                who: Who::Device(cid.clone()),
                gets: Gets {
                    stream_in: true,
                    ..Gets::default()
                },
                extra: Default::default(),
            }]),
            ..Caps::preset(Role::Both)
        },
    )
    .unwrap();
    until("the NAS accepts the camera's streams", || {
        nas.config.locked().my_caps().is_some_and(
            |c| matches!(&c.accept, Accept::Selection(es) if es.iter().any(|e| e.gets.stream_in)),
        )
    })
    .await;
    nas.start_streams();
    camera.start_streams();
    other.start_streams();

    Lab {
        _server: running,
        nas,
        camera,
        other,
        dirs,
        repo,
        cid,
        nid,
    }
}

async fn run() {
    use remotesync_core::stream::{Every, Watch};
    let Lab {
        _server,
        nas: _nas,
        camera,
        other,
        dirs,
        repo,
        cid,
        nid,
    } = lab().await;
    // The camera's folder: two images, one of 2026-12-17.
    let out = dirs[1].path().join("out");
    std::fs::create_dir_all(out.join("night")).unwrap();
    let image = |rel: &str, bytes: &[u8], ms: u64| {
        let p = out.join(rel);
        std::fs::write(&p, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms))
            .unwrap();
    };
    let big: Vec<u8> = (0..3u32 << 20).map(|i| (i % 251) as u8).collect();
    image("a.fits", &big, 1_797_515_110_000);
    // A first attempt stopped after 1 MB: the rest is sent, not all of it.
    let staging = repo.join(".staging");
    std::fs::create_dir_all(&staging).unwrap();
    let hash = blake3::hash(&big).to_hex().to_string();
    std::fs::write(staging.join(format!(".{hash}.part")), &big[..1 << 20]).unwrap();
    image("night/b.fits", b"second", 1_797_515_111_000);
    let watch = |device: &str, folder: std::path::PathBuf| Watch {
        device: device.into(),
        name: "camera".into(),
        folder,
        every: Every::Day,
        sent: None,
        gps_clock: true,
        settle_seconds: 0,
    };
    camera
        .config
        .locked()
        .streams
        .watches
        .push(watch(&nid, out.clone()));
    let dir = repo.join(format!(
        "camera@{}",
        remotesync_net::identity::short_id(&cid)
    ));
    let a = dir.join("camera").join("20261217").join("a.fits");
    let b = dir
        .join("camera")
        .join("20261217")
        .join("night")
        .join("b.fits");
    until("both images arrived and left the camera", || {
        a.exists()
            && b.exists()
            && !out.join("a.fits").exists()
            && !out.join("night/b.fits").exists()
    })
    .await;
    assert_eq!(std::fs::read(&a).unwrap(), big);
    let m = std::fs::metadata(&b).unwrap().modified().unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
        1_797_515_111_000
    );

    // Sent again (as after a lost acknowledgement): "have it", stored once.
    image("night/b.fits", b"second", 1_797_515_111_000);
    until("the copy left the camera", || {
        !out.join("night/b.fits").exists()
    })
    .await;
    assert!(!b.with_file_name("b~1.fits").exists());

    // A device without Stream In: refused, its file stays.
    let other_out = dirs[2].path().join("out");
    std::fs::create_dir_all(&other_out).unwrap();
    std::fs::write(other_out.join("x.bin"), b"x").unwrap();
    until("the other box knows the NAS", || {
        other.config.locked().relation(&nid) == Some(Relation::Device)
    })
    .await;
    other
        .config
        .locked()
        .streams
        .watches
        .push(watch(&nid, other_out.clone()));
    until("the other box was refused", || {
        remotesync_core::stream::send::status(&other)
            .iter()
            .any(|s| {
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("Stream In"))
            })
    })
    .await;
    assert!(other_out.join("x.bin").exists());

    // Making room, with a threshold above any free space: the camera's
    // undelivered file (its device unreachable) is deleted and recorded,
    // and the NAS hears of it once the stream reaches it again.
    camera.config.locked().streams.watches[0].device = "nowhere".into();
    until("the camera's stream points nowhere", || {
        remotesync_core::stream::send::status(&camera)
            .iter()
            .any(|s| s.name == "camera" && s.device == "nowhere")
    })
    .await;
    image("lost.fits", b"lost", 1_797_515_112_000);
    camera
        .config
        .locked()
        .streams
        .options
        .entry("camera".into())
        .or_default()
        .keep_free_mib = Some(1 << 40);
    until("the camera made room", || !out.join("lost.fits").exists()).await;
    let lost = |n: &Node| {
        remotesync_core::stream::send::status(n)
            .iter()
            .find(|s| s.name == "camera")
            .map_or(0, |s| s.lost)
    };
    // Counted just after the file is gone.
    until("the deleted file was counted", || lost(&camera) > 0).await;
    assert_eq!(lost(&camera), 1);
    {
        let mut cfg = camera.config.locked();
        cfg.streams.options.clear();
        cfg.streams.watches[0].device = nid.clone();
    }
    let nas_lost = dirs[0]
        .path()
        .join("streams/in")
        .join(&cid)
        .join("camera.lost");
    until("the NAS heard of the deleted file", || {
        std::fs::read_to_string(&nas_lost).is_ok_and(|t| t.contains("lost.fits"))
    })
    .await;
    let incoming = remotesync_core::stream::receive::in_status(&_nas);
    let s = incoming.iter().find(|s| s.name == "camera").unwrap();
    assert_eq!((s.received, s.lost, s.records), (2, 1, false));
}

#[cfg(unix)]
#[test]
fn programs_hand_records_and_files_to_the_daemon() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(programs());
}

#[cfg(unix)]
/// Records and files from a program, through the camera's stream socket.
async fn programs() {
    use remotesync_stream::Stream;
    use remotesync_stream::proto::{Boundary, Every, Format, Memory, Open};
    let lab = lab().await;
    let sock = lab.dirs[1]
        .path()
        .join(remotesync_stream::proto::SOCKET_FILE);
    until("the camera's stream socket", || sock.exists()).await;
    // 2026-12-15 13:00 UTC: periods long over, so files end at once.
    const T0: i64 = 1_797_339_600_000;

    // Records, every 3 s for 2 h 5 min: three hourly files. A small memory
    // budget sends most of them through the disk.
    let mut open = Open::records(&lab.nid, "gps", Format::Jsonl, Boundary::Hour);
    open.gps_clock = true;
    open.memory = Memory {
        items: Some(50),
        bytes: None,
    };
    let sock2 = sock.clone();
    tokio::task::spawn_blocking(move || {
        // A program of another protocol version is refused.
        let mut old = open.clone();
        old.protocol = 0;
        let e = Stream::open_at(&sock2, &old).err().unwrap();
        assert!(e.to_string().contains("version 0"), "{e}");
        let mut gps = Stream::open_at(&sock2, &open).unwrap();
        // The budget asked for, and bytes within the daemon's limit.
        assert_eq!(
            gps.memory(),
            Memory {
                items: Some(50),
                bytes: Some(512 << 20)
            }
        );
        for i in 0..2500i64 {
            gps.record_at(T0 + i * 3000, format!("{{\"i\":{i}}}").as_bytes())
                .unwrap();
        }
        gps.flush().unwrap();
    })
    .await
    .unwrap();
    let dir = lab
        .repo
        .join(format!(
            "camera@{}",
            remotesync_net::identity::short_id(&lab.cid)
        ))
        .join("gps")
        .join("20261215");
    let names = [
        "20261215130000.json",
        "20261215140000.json",
        "20261215150000.json",
    ];
    until("three hourly files of records", || {
        names.iter().all(|n| dir.join(n).exists())
    })
    .await;
    let mut seen = Vec::new();
    for n in names {
        let text = std::fs::read_to_string(dir.join(n)).unwrap();
        let mut lines = text.lines();
        assert!(lines.next().unwrap().starts_with("{\"header\":"));
        for l in lines {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            seen.push(v["i"].as_i64().unwrap());
        }
    }
    assert_eq!(seen, (0..2500).collect::<Vec<_>>());

    // Large records: 3 MiB each, beyond a batch's 1 MiB, each alone in a
    // batch and in its file.
    let open = Open::records(&lab.nid, "frames", Format::Raw, Boundary::Each);
    let sock2 = sock.clone();
    tokio::task::spawn_blocking(move || {
        let mut s = Stream::open_at(&sock2, &open).unwrap();
        for i in 0..4u8 {
            s.record_at(T0 + i as i64 * 1000, &vec![i; 3 << 20])
                .unwrap();
        }
        s.flush().unwrap();
    })
    .await
    .unwrap();
    let frames = dir.parent().unwrap().parent().unwrap().join("frames");
    let files = |d: &std::path::Path| {
        let mut out = Vec::new();
        let mut dirs = vec![d.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.path().is_dir() {
                    dirs.push(e.path());
                } else {
                    out.push(e.path());
                }
            }
        }
        out.sort();
        out
    };
    until("four files of large records", || files(&frames).len() == 4).await;
    for (i, f) in files(&frames).iter().enumerate() {
        assert_eq!(
            std::fs::read(f).unwrap(),
            vec![i as u8; 3 << 20],
            "{}",
            f.display()
        );
    }

    // A file, handed over in memory.
    let mut open = Open::files(&lab.nid, "cam", Every::Day);
    open.gps_clock = true;
    tokio::task::spawn_blocking(move || {
        let mut cam = Stream::open_at(&sock, &open).unwrap();
        cam.file("night/x.fits", Some(T0), b"pixels").unwrap();
        cam.flush().unwrap();
    })
    .await
    .unwrap();
    let x = lab
        .repo
        .join(format!(
            "camera@{}",
            remotesync_net::identity::short_id(&lab.cid)
        ))
        .join("cam/20261215/night/x.fits");
    until("the handed-over file", || x.exists()).await;
    assert_eq!(std::fs::read(&x).unwrap(), b"pixels");
}

#[cfg(unix)]
#[test]
fn streams_are_handed_over_to_a_consumer() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(handover());
}

#[cfg(unix)]
/// What the test's consumer saw.
#[derive(Default)]
struct Seen {
    files: Vec<(String, Vec<u8>)>,
    records: Vec<(u64, i64, Vec<u8>)>,
}

#[cfg(unix)]
/// A consumer as NASd would be: takes every stream, writes each file where
/// it says (under `root`), and confirms records as they come.
fn consume(sock: std::path::PathBuf, root: std::path::PathBuf, seen: Arc<std::sync::Mutex<Seen>>) {
    use remotesync_stream::proto::{Incoming, Taken};
    let mut c = remotesync_stream::Consumer::open_at(&sock).unwrap();
    let answers = c.answers();
    let mut offered: std::collections::HashMap<u64, String> = Default::default();
    while let Ok(Some(d)) = c.receive() {
        match d.msg {
            // As NASd does for a stream that no profile lists.
            Incoming::Opened { sid, name, .. } if name == "unknown" => answers
                .send(&Taken::Refuse {
                    sid,
                    why: "No profile lists it".into(),
                    retry: true,
                })
                .unwrap(),
            Incoming::Opened { sid, .. } => {
                answers.send(&Taken::Accept { sid, last: None }).unwrap()
            }
            // Some files are asked for in memory, where that exists.
            #[cfg(target_os = "linux")]
            Incoming::Offer { sid, rel, .. } if rel.ends_with(".mem") => {
                assert!(c.memory());
                offered.insert(sid, rel);
                answers.send(&Taken::Memory { sid }).unwrap();
            }
            #[cfg(target_os = "linux")]
            Incoming::Memory { sid } => {
                let m = remotesync_stream::shared::Shared::map(&d.file.unwrap());
                let m = m.unwrap().expect("sealed");
                let rel = offered.remove(&sid).unwrap();
                seen.lock().unwrap().files.push((rel, m.to_vec()));
                answers.send(&Taken::Placed { sid }).unwrap();
            }
            Incoming::Offer { sid, rel, .. } => {
                let tmp = root.join(".incoming").join(&rel);
                std::fs::create_dir_all(tmp.parent().unwrap()).unwrap();
                let f = std::fs::File::create(&tmp).unwrap();
                answers.write_to(sid, 0, &f).unwrap();
                offered.insert(sid, rel);
            }
            Incoming::Written { sid } => {
                let rel = offered.remove(&sid).unwrap();
                let data = std::fs::read(root.join(".incoming").join(&rel)).unwrap();
                seen.lock().unwrap().files.push((rel, data));
                answers.send(&Taken::Placed { sid }).unwrap();
            }
            Incoming::Records { sid, first, .. } => {
                let n = d.records.len() as u64;
                let mut s = seen.lock().unwrap();
                for (i, (t, data)) in d.records.into_iter().enumerate() {
                    s.records.push((first + i as u64, t, data));
                }
                answers
                    .send(&Taken::Through {
                        sid,
                        through: first + n - 1,
                    })
                    .unwrap();
            }
            _ => {}
        }
    }
}

#[cfg(unix)]
async fn handover() {
    use remotesync_core::stream::{Every, Watch};
    use remotesync_stream::Stream;
    use remotesync_stream::proto::{Boundary, Format, Open};
    let lab = lab().await;
    let nas_sock = lab.dirs[0]
        .path()
        .join(remotesync_stream::proto::SOCKET_FILE);
    until("the NAS's stream socket", || nas_sock.exists()).await;
    lab.nas.config.locked().streams.handover = true;

    // Without a consumer: refused for now, the file stays on the camera.
    let out = lab.dirs[1].path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("a.fits"), b"pixels").unwrap();
    std::fs::File::options()
        .write(true)
        .open(out.join("a.fits"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(1_797_515_110_000))
        .unwrap();
    lab.camera.config.locked().streams.watches.push(Watch {
        device: lab.nid.clone(),
        name: "camera".into(),
        folder: out.clone(),
        every: Every::Day,
        sent: None,
        gps_clock: true,
        settle_seconds: 0,
    });
    until("refused while no program takes streams", || {
        remotesync_core::stream::send::status(&lab.camera)
            .iter()
            .any(|s| {
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("No program is taking incoming streams"))
            })
    })
    .await;
    assert!(out.join("a.fits").exists());

    // A consumer connects: the file reaches it, then leaves the camera.
    let seen = Arc::new(std::sync::Mutex::new(Seen::default()));
    let root = lab.dirs[0].path().join("consumer");
    {
        let (sock, root, seen) = (nas_sock.clone(), root.clone(), seen.clone());
        std::thread::spawn(move || consume(sock, root, seen));
    }
    let short = remotesync_net::identity::short_id(&lab.cid);
    until("the file was handed over and left the camera", || {
        !out.join("a.fits").exists() && !seen.lock().unwrap().files.is_empty()
    })
    .await;
    assert_eq!(
        seen.lock().unwrap().files,
        [(
            format!("camera@{short}/camera/20261217/a.fits"),
            b"pixels".to_vec()
        )]
    );

    // A folder uploaded once: every file arrives, on disk or in memory,
    // and stays here.
    let dark = lab.dirs[1].path().join("calibration");
    std::fs::create_dir_all(dark.join("20261219-dark")).unwrap();
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i / 7) as u8).collect();
    let names = ["20261219-dark/1.fits", "20261219-dark/2.mem", "empty.mem"];
    for (n, data) in names.iter().zip([&b"one"[..], &big, b""]) {
        std::fs::write(dark.join(n), data).unwrap();
    }
    let upload = |name: &str| Watch {
        device: lab.nid.clone(),
        name: name.into(),
        folder: dark.clone(),
        every: Every::None,
        sent: None,
        gps_clock: false,
        settle_seconds: 0,
    };
    let mut told = (0, 0);
    let w = upload("hms.calibration");
    let up = lab.camera.upload(&w, |u, files, bytes| {
        told = (files, bytes);
        assert!(u.bytes <= bytes);
    });
    let done = tokio::time::timeout(Duration::from_secs(30), up)
        .await
        .expect("the upload ends")
        .unwrap();
    assert_eq!(
        (done.files.len(), done.bytes, told),
        (3, 5_000_003, (3, 5_000_003))
    );
    {
        let mut s = seen.lock().unwrap();
        for (n, data) in names.iter().zip([&b"one"[..], &big, b""]) {
            let rel = format!("camera@{short}/hms.calibration/{n}");
            let at = s.files.iter().position(|(r, _)| *r == rel).expect(n);
            assert!(s.files.remove(at).1 == data, "{n}");
            assert!(dark.join(n).exists());
        }
    }
    // A stream that is not taken ends the upload with the reason, at once.
    let w = upload("unknown");
    let e = tokio::time::timeout(Duration::from_secs(10), lab.camera.upload(&w, |_, _, _| {}))
        .await
        .expect("the refusal ends it")
        .unwrap_err();
    assert_eq!(e.to_string(), "refused: No profile lists it");
    assert!(
        !remotesync_core::stream::send::status(&lab.camera)
            .iter()
            .any(|s| s.name == "unknown" || s.name == "hms.calibration")
    );

    // Records from a program on the camera, confirmed by the consumer.
    let sock = lab.dirs[1]
        .path()
        .join(remotesync_stream::proto::SOCKET_FILE);
    let nid = lab.nid.clone();
    tokio::task::spawn_blocking(move || {
        let mut open = Open::records(&nid, "gps", Format::Jsonl, Boundary::Hour);
        open.gps_clock = true;
        let mut gps = Stream::open_at(&sock, &open).unwrap();
        for i in 0..300i64 {
            gps.record_at(1_797_512_400_000 + i, format!("{{\"i\":{i}}}").as_bytes())
                .unwrap();
        }
        gps.flush().unwrap();
    })
    .await
    .unwrap();
    until("300 records handed over", || {
        seen.lock().unwrap().records.len() >= 300
    })
    .await;
    {
        let s = seen.lock().unwrap();
        assert_eq!(s.records.len(), 300);
        for (i, (n, t, data)) in s.records.iter().enumerate() {
            assert_eq!((*n, *t), (i as u64 + 1, 1_797_512_400_000 + i as i64));
            assert_eq!(data, format!("{{\"i\":{i}}}").as_bytes());
        }
    }
    until("the camera's records were acknowledged", || {
        remotesync_core::stream::send::status(&lab.camera)
            .iter()
            .any(|s| s.name == "gps" && s.delivered >= 300)
    })
    .await;
}

#[cfg(unix)]
#[test]
fn a_device_is_followed_and_commanded_within_its_capabilities() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(bus());
}

#[cfg(unix)]
async fn bus() {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Names, Who};
    use remotesync_coord::proto::Role;
    use remotesync_stream::bus::{Asked, Client, Offer, Provider, Published, Update};
    use serde_json::json;
    use std::sync::mpsc;
    let lab = lab().await;
    let sock = |i: usize| {
        let f = remotesync_stream::proto::SOCKET_FILE;
        lab.dirs[i].path().join(f)
    };
    until("the sockets", || (0..3).all(|i| sock(i).exists())).await;
    // The manager may follow camera/ and temp/, and command the camera only.
    let only = |n: &[&str]| Names::Only(n.iter().map(|s| s.to_string()).collect());
    let gets = Gets {
        topics: only(&["camera/", "temp/"]),
        commands: only(&["camera/"]),
        ..Gets::default()
    };
    let key = lab.camera.account.locked().me.as_ref().unwrap().key.clone();
    let caps = |gets: Gets| Caps {
        topics: Names::Any,
        commands: Names::Any,
        accept: Accept::Selection(vec![Entry::new(Who::Device(lab.nid.clone()), gets)]),
        ..Caps::preset(Role::Sender)
    };
    lab.nas.set_device_caps(&key, caps(gets.clone())).unwrap();
    until("the camera has its capabilities", || {
        let cfg = lab.camera.config.locked();
        cfg.my_caps().is_some_and(|c| c.topics == Names::Any)
    })
    .await;

    // A program on the NAS, before there is one on the camera.
    let (tx, updates) = mpsc::channel();
    let client = {
        let (s, id) = (sock(0), lab.cid.clone());
        tokio::task::spawn_blocking(move || Client::open_at(&s, &id, &[""], 100))
    };
    let mut client = client.await.unwrap().unwrap();
    let caller = client.caller();
    std::thread::spawn(move || {
        while let Ok(Some(u)) = client.receive() {
            if tx.send(u).is_err() {
                return;
            }
        }
    });
    let seen = std::cell::RefCell::new(Vec::<Update>::new());
    // Waits for an update, and keeps the others.
    let next = async |what: &str, f: &dyn Fn(&Update) -> bool| {
        let mut found = None;
        until(what, || {
            seen.borrow_mut().extend(updates.try_iter());
            let mut s = seen.borrow_mut();
            found = s.iter().position(f).map(|at| s.remove(at));
            found.is_some()
        })
        .await;
        found.unwrap()
    };
    let state = |c: bool, p: bool| move |u: &Update| matches!(u, Update::State { connected, provider, .. } if (*connected, *provider) == (c, p));
    next("connected, without a provider", &state(true, false)).await;
    let id = caller.call("camera/start", json!({}), "admin").unwrap();
    let answer = |id: u64| move |u: &Update| matches!(u, Update::Result { id: i, .. } if *i == id);
    let r = next("an answer without a provider", &answer(id)).await;
    assert!(matches!(&r, Update::Result { result: Err(e), .. } if e.contains("No program offers")));

    // The provider: it is told what is wanted, and sends that.
    let (asked, asks) = mpsc::channel();
    let s = sock(1);
    let provider = tokio::task::spawn_blocking(move || Provider::open_at(&s)).await;
    let mut provider = provider.unwrap().unwrap();
    let offer: Offer = provider.offer();
    let o = offer.clone();
    std::thread::spawn(move || {
        while let Ok(Some(a)) = provider.receive() {
            if let Asked::Call {
                id,
                command,
                args,
                by,
                device,
            } = &a
            {
                let r = match command.as_str() {
                    "camera/start" => Ok(json!({ "args": args, "by": by, "device": device })),
                    "camera/slow" => continue,
                    // As a program that exits, with the slow call open.
                    "camera/end" => return,
                    _ => Err("no such command".into()),
                };
                o.answer(*id, r).unwrap();
            }
            let _ = asked.send(a);
        }
    });
    let mut wanted = None;
    until("the topics wanted", || {
        wanted = asks.try_iter().last().or(wanted.take());
        wanted.is_some()
    })
    .await;
    assert_eq!(
        wanted,
        Some(Asked::Wanted(vec!["camera/".into(), "temp/".into()]))
    );
    next("the provider is there", &state(true, true)).await;
    let v = |topic: &str, n: i64, data: usize| Published {
        topic: topic.into(),
        time_ms: n,
        value: n.to_string().into_bytes(),
        data: vec![7; data],
    };
    // Far more than it is to receive: the latest arrives, and few others.
    for n in 1..=2000 {
        offer.value(&v("temp/a", n, 0)).unwrap();
    }
    offer.value(&v("gps/fix", 1, 0)).unwrap();
    offer.value(&v("camera/frame", 1, 2_000_000)).unwrap();
    let is = |p: Published| move |u: &Update| matches!(u, Update::Value(x) if *x == p);
    next("the latest temperature", &is(v("temp/a", 2000, 0))).await;
    next("an image", &is(v("camera/frame", 1, 2_000_000))).await;
    {
        let s = seen.borrow();
        let of = |t: &str| {
            s.iter()
                .filter(|u| matches!(u, Update::Value(v) if v.topic == t))
                .count()
        };
        assert!(of("temp/a") < 100, "{} values", of("temp/a"));
        assert_eq!(of("gps/fix"), 0, "a topic that is not given");
    }

    // Commands: run as the caller, rejected, or not allowed.
    let call = |c: &str| caller.call(c, json!({ "n": 1 }), "admin").unwrap();
    let result = |u: Update| match u {
        Update::Result { result, .. } => result,
        u => panic!("{u:?}"),
    };
    let r = result(next("a result", &answer(call("camera/start"))).await);
    assert_eq!(
        r,
        Ok(json!({ "args": { "n": 1 }, "by": "admin", "device": "lab-nas" }))
    );
    let r = result(next("a rejection", &answer(call("camera/other"))).await);
    assert_eq!(r, Err("no such command".into()));
    let r = result(next("not allowed", &answer(call("temp/set"))).await);
    assert_eq!(r, Err("Not allowed: temp/set".into()));

    // Commands reach the provider in the order they were called.
    asks.try_iter().for_each(drop);
    for n in 0..200 {
        caller.call("camera/other", json!(n), "admin").unwrap();
    }
    let mut order = Vec::new();
    until("200 commands", || {
        order.extend(asks.try_iter().filter_map(|a| match a {
            Asked::Call { args, .. } => args.as_i64(),
            Asked::Wanted(_) => None,
        }));
        order.len() == 200
    })
    .await;
    assert_eq!(order, (0..200).collect::<Vec<_>>());

    // The provider ends: a call in progress is answered, and topics stop.
    let slow = call("camera/slow");
    drop(offer);
    call("camera/end");
    let r = result(next("the interrupted call", &answer(slow)).await);
    assert_eq!(r, Err("The program offering commands disconnected".into()));
    next("no provider", &state(true, false)).await;

    // The capability is withdrawn: what is not given is not sent, and the
    // reason is stated.
    lab.nas
        .set_device_caps(&key, caps(Gets::default()))
        .unwrap();
    let u = next("the capability is gone", &state(false, false)).await;
    drop(u);
    until("the reason is stated", || {
        seen.borrow_mut().extend(updates.try_iter());
        seen.borrow().iter().any(
            |u| matches!(u, Update::State { why: Some(w), .. } if w.contains("Not allowed: Topics")),
        )
    })
    .await;

    // A device whose entry does not name the caller.
    let (s, id) = (sock(0), lab.other.id().to_string());
    let mut c = tokio::task::spawn_blocking(move || Client::open_at(&s, &id, &[""], 100))
        .await
        .unwrap();
    if let Ok(c) = &mut c {
        let u = c.receive().unwrap();
        assert!(
            matches!(
                u,
                Some(Update::State {
                    connected: false,
                    ..
                })
            ),
            "{u:?}"
        );
    }
}
