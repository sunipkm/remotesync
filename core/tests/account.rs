//! The app engine with an account: real `Node`s against an in-process
//! server and relay. No mDNS and no LAN addresses: everything goes through
//! the account (iroh).

// Test code: unwrap, expect and panic say what failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use remotesync_core::Locked;
use std::sync::Arc;
use std::time::Duration;

use remotesync_core::account::Status;
use remotesync_core::chat;
use remotesync_core::config::Relation;
use remotesync_core::node::{Answer, Node, SyncOpts, Target, TransferState, UiEvent};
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
        // On the API's own listener, as deployed.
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

struct Dev {
    node: Arc<Node>,
    dir: tempfile::TempDir,
}

/// A device; with `accept`, it says yes to every file offer (its user).
fn device(name: &str, accept: bool) -> Dev {
    let dir = tempfile::tempdir().unwrap();
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    if accept {
        let n = Arc::downgrade(&node);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let Some(node) = n.upgrade() else { return };
                let ids: Vec<u64> = node.prompts.locked().iter().map(|p| p.id).collect();
                for id in ids {
                    node.answer(id, Answer::Accept(None));
                }
            }
        });
    }
    Dev { node, dir }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sign_in(d: &Dev, server: &str, who: &str) {
    d.node.sign_in(server).unwrap();
    let mut url = None;
    until("sign-in link", || {
        if let Status::SignIn(u) = &d.node.account.locked().status {
            url = Some(u.clone());
        }
        url.is_some()
    })
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = http.get(url.unwrap()).send().await.unwrap();
    let to = r.headers()["location"].to_str().unwrap().to_string();
    assert!(
        http.get(format!("{to}{who}"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    until("signed in with a remote endpoint", || {
        let st = d.node.account.locked();
        st.status == Status::Online && st.remote().is_some()
    })
    .await;
}

fn key(d: &Dev) -> String {
    d.node
        .identity
        .public_key()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn relation(d: &Dev, id: &str) -> Option<Relation> {
    d.node.config.locked().relation(id)
}

fn account_id(d: &Dev) -> u64 {
    d.node.account.locked().account.as_ref().unwrap().id
}

/// The whole Parsec-style flow, through the account only (iroh): devices
/// join by signing in, collaborators accept each other, a file offered to
/// a person is taken by the first of their devices to accept, chat is
/// copied to the sender's other devices, and a removed device is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_collaborators_offers_chat_copies_and_removal() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;

    // Ann's laptop and desktop; Dan's laptop and phone (Dan answers by
    // hand below).
    let a = device("ann-laptop", true);
    let b = device("ann-desktop", true);
    let d1 = device("dan-laptop", false);
    let d2 = device("dan-phone", false);

    // ── Signing in is enough: A and B are each other's devices ──
    sign_in(&a, &server, "1:ann").await;
    sign_in(&b, &server, "1:ann").await;
    until("A has B as its device", || {
        relation(&a, b.node.id()) == Some(Relation::Device)
    })
    .await;
    until("B has A as its device", || {
        relation(&b, a.node.id()) == Some(Relation::Device)
    })
    .await;
    // A was already signed in, so B joining is announced there.
    until("A told about B", || {
        a.node
            .ui_events
            .locked()
            .iter()
            .any(|e| matches!(e, UiEvent::NewDevice { name, .. } if name == "ann-desktop"))
    })
    .await;

    // ── Collaborators: Ann adds Dan, Dan accepts ──
    sign_in(&d1, &server, "2:dan").await;
    sign_in(&d2, &server, "2:dan").await;
    a.node.invite_contact("dan").unwrap();
    until("Dan sees the request", || {
        !d1.node.account.locked().contacts.invites_in.is_empty()
    })
    .await;
    d1.node.answer_invite(account_id(&a), true).unwrap();
    for (who, dev) in [("A", &d1), ("A", &d2)] {
        until(
            &format!("{who} has {} as a collaborator's device", dev.node.name()),
            || relation(&a, dev.node.id()) == Some(Relation::Contact),
        )
        .await;
    }
    until("B has Dan's devices too", || {
        relation(&b, d1.node.id()) == Some(Relation::Contact)
    })
    .await;
    until("Dan has Ann's devices", || {
        relation(&d1, a.node.id()) == Some(Relation::Contact)
    })
    .await;
    until("Dan's devices online for A", || {
        a.node.online_via_account(d1.node.id()) && a.node.online_via_account(d2.node.id())
    })
    .await;

    // ── A file offered to Dan: both his devices ask, the laptop takes it ──
    let dan = account_id(&d1).to_string();
    let src = a.dir.path().join("plan.txt");
    std::fs::write(&src, b"the plan").unwrap();
    let t = a.node.start_push(
        Target::Person(dan.clone()),
        vec![src],
        None,
        SyncOpts::default(),
    );
    until("both of Dan's devices ask", || {
        !d1.node.prompts.locked().is_empty() && !d2.node.prompts.locked().is_empty()
    })
    .await;
    let on_laptop = d1.node.prompts.locked()[0].id;
    d1.node.answer(on_laptop, Answer::Accept(None));
    until("offer finished", || t.is_finished()).await;
    match t.state() {
        TransferState::Done(_) => {}
        other => panic!("offer failed: {other:?}"),
    }
    assert_eq!(
        std::fs::read(d1.dir.path().join("Downloads/plan.txt")).unwrap(),
        b"the plan"
    );
    until("withdrawn from the phone", || {
        d2.node.prompts.locked().is_empty()
    })
    .await;
    assert!(!d2.dir.path().join("Downloads/plan.txt").exists());

    // ── Chat: Ann writes to Dan from A; B gets a copy ──
    let dan_devices: Vec<String> = vec![d1.node.id().to_string(), d2.node.id().to_string()];
    a.node.chat_send_text(&dan_devices, "see you at 3".into());
    until("Dan's laptop got it", || {
        d1.node
            .chat
            .locked()
            .messages(a.node.id())
            .iter()
            .any(|m| matches!(&m.body, chat::Body::Text(t) if t == "see you at 3"))
    })
    .await;
    until("B has a copy of what A sent", || {
        let mut store = b.node.chat.locked();
        dan_devices.iter().any(|d| {
            store.messages(d).iter().any(|m| {
                m.outgoing
                    && m.status == chat::Status::Delivered
                    && matches!(&m.body, chat::Body::Text(t) if t == "see you at 3")
            })
        })
    })
    .await;

    // ── Dan reads it on his laptop: A sees "read" (a read receipt), and
    //    so does B, through the copy ──
    d1.node.chat_seen(&[a.node.id().to_string()]);
    let read = |n: &Dev| {
        let mut store = n.node.chat.locked();
        dan_devices.iter().any(|d| {
            store.messages(d).iter().any(|m| {
                m.outgoing
                    && m.status == chat::Status::Read
                    && matches!(&m.body, chat::Body::Text(t) if t == "see you at 3")
            })
        })
    };
    until("A sees it read", || read(&a)).await;
    until("B sees it read too", || read(&b)).await;
    // A marks it read before it answers; Dan's laptop counts the receipt as
    // sent once the answer arrives, a moment later.
    until("the receipt was confirmed", || {
        d1.node.chat.locked().receipts_due(a.node.id()).is_empty()
    })
    .await;

    // ── A small attachment travels with the copy ──
    let pic = a.dir.path().join("map.png");
    std::fs::write(&pic, vec![7u8; 300_000]).unwrap();
    a.node.chat_send_files(&dan_devices, vec![pic]);
    until("B has the picture itself", || {
        let mut store = b.node.chat.locked();
        dan_devices.iter().any(|d| {
            store.messages(d).iter().any(|m| {
                matches!(&m.body, chat::Body::File { name, .. } if name == "map.png")
                    && m.path
                        .as_ref()
                        .is_some_and(|p| std::fs::metadata(p).is_ok_and(|md| md.len() == 300_000))
            })
        })
    })
    .await;

    // ── Pasted media is kept with the chat until its message goes ──
    a.node
        .chat_send_pasted(&dan_devices, "image.png", &[9u8; 1000])
        .unwrap();
    let pasted = |node: &Arc<Node>| -> Vec<(String, std::path::PathBuf)> {
        let mut store = node.chat.locked();
        dan_devices
            .iter()
            .filter_map(|d| {
                store
                    .messages(d)
                    .iter()
                    .find(
                        |m| matches!(&m.body, chat::Body::File { name, .. } if name == "image.png"),
                    )
                    .and_then(|m| Some((m.id.clone(), m.path.clone()?)))
            })
            .collect()
    };
    let kept = pasted(&a.node);
    assert_eq!(
        kept.len(),
        dan_devices.len(),
        "one copy for each of Dan's devices"
    );
    for (_, p) in &kept {
        assert_eq!(std::fs::metadata(p).unwrap().len(), 1000);
    }
    until("Dan's laptop has the pasted image", || {
        let mut store = d1.node.chat.locked();
        store.messages(a.node.id()).iter().any(|m| {
            matches!(&m.body, chat::Body::File { name, .. } if name == "image.png")
                && m.path
                    .as_ref()
                    .is_some_and(|p| std::fs::metadata(p).is_ok_and(|md| md.len() == 1000))
        })
    })
    .await;
    a.node
        .chat_delete_message(&dan_devices, &kept[0].0)
        .unwrap();
    for (_, p) in &kept {
        assert!(!p.exists(), "{} deleted with its message", p.display());
    }

    // ── A device signed in later catches up on the history ──
    let e = device("ann-tablet", true);
    sign_in(&e, &server, "1:ann").await;
    until("E knows A", || {
        relation(&e, a.node.id()) == Some(Relation::Device)
    })
    .await;
    until("A online for E", || e.node.online_via_account(a.node.id())).await;
    e.node.sync_with(a.node.id()).await.unwrap();
    {
        let mut store = e.node.chat.locked();
        let texts: Vec<String> = dan_devices
            .iter()
            .flat_map(|d| store.messages(d).clone())
            .filter_map(|m| match m.body {
                chat::Body::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "see you at 3"),
            "caught up: {texts:?}"
        );
    }

    // ── Ann deletes the message on A: B (online) drops it at once, E at
    //    its next catch-up; nothing brings it back ──
    let has = |n: &Dev| {
        let mut store = n.node.chat.locked();
        dan_devices.iter().any(|d| {
            store
                .messages(d)
                .iter()
                .any(|m| matches!(&m.body, chat::Body::Text(t) if t == "see you at 3"))
        })
    };
    let id = {
        let mut store = a.node.chat.locked();
        store
            .messages(&dan_devices[0])
            .iter()
            .find(|m| matches!(&m.body, chat::Body::Text(t) if t == "see you at 3"))
            .map(|m| m.id.clone())
            .unwrap()
    };
    a.node.chat_delete_message(&dan_devices, &id).unwrap();
    assert!(!has(&a));
    until("B dropped it too", || !has(&b)).await;
    e.node.sync_with(a.node.id()).await.unwrap();
    assert!(!has(&e), "E got the deletion with its catch-up");
    // B catches up from scratch from E: the deleted message stays gone.
    b.node.chat.locked().set_caught_up(e.node.id(), 0).unwrap();
    b.node.sync_with(e.node.id()).await.unwrap();
    assert!(!has(&b), "not brought back by a copy");

    // ── A removes B from the account: B is cut off, A drops it ──
    a.node.remove_account_device(&key(&b)).unwrap();
    until("B told it was removed", || {
        matches!(b.node.account.locked().status, Status::Denied(_))
    })
    .await;
    until("A dropped B", || relation(&a, b.node.id()).is_none()).await;
    assert!(b.node.config.locked().peers.is_empty(), "B forgot everyone");
}

/// What nasd needs from the engine it embeds: machines of a service
/// account, enrolled with the administrator's keys, each with a role; a
/// service of the host's own over RemoteSync's connections; and word of
/// every file that arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_account_roles_services_and_transfer_events() {
    use remotesync_coord::proto::Role;
    use remotesync_core::node::{Direction, TransferEnded};
    use remotesync_core::service::{Flow, Who};
    use remotesync_server::admin::Request;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (running, public) = server().await;
    running
        .app
        .admin(Request::CreateService {
            name: "nasd".into(),
        })
        .unwrap();
    let svc = running.app.db.account_by_login("nasd").unwrap().unwrap();
    let key_for = |name: &str, role| {
        let out = running
            .app
            .admin(Request::CreateKey {
                account: svc.id,
                name: name.into(),
                hours: 1,
                role,
                manage: false,
            })
            .unwrap();
        out.split_whitespace().next().unwrap().to_string()
    };

    let inst = device("spectrometer", false);
    let nas = device("lab-nas01", true);
    for (d, k) in [
        (&inst, key_for("spectrometer", Role::Sender)),
        (&nas, key_for("lab-nas01", Role::Receiver)),
    ] {
        // A key enrolls a managed device: a headless one.
        d.node.cli.store(true, std::sync::atomic::Ordering::Relaxed);
        d.node.sign_in_with(&public, Some(k)).unwrap();
        until("signed in with a key", || {
            let st = d.node.account.locked();
            st.status == Status::Online && st.remote().is_some()
        })
        .await;
    }
    let (inst_id, nas_id) = (inst.node.id().to_string(), nas.node.id().to_string());
    until("each lists the other with its role", || {
        nas.node.config.locked().role_of(&inst_id) == Role::Sender
            && inst.node.config.locked().role_of(&nas_id) == Role::Receiver
    })
    .await;
    assert_eq!(nas.node.config.locked().my_role(), Role::Receiver);
    assert_eq!(relation(&nas, &inst_id), Some(Relation::Device));

    // nasd's own protocol: the NAS takes records in.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    nas.node
        .register_service("test.ingest/1", Flow::Receive, Who::Own, move |mut c| {
            let tx = tx.clone();
            async move {
                let mut buf = vec![0u8; 5];
                if c.stream.read_exact(&mut buf).await.is_ok() {
                    let _ = c.stream.write_all(b"ok").await;
                    c.stream.finish().await;
                    let _ = tx.send((c.peer_id, c.role, buf));
                }
            }
        });
    let mut s = inst
        .node
        .open_service(&nas_id, "test.ingest/1", Flow::Send)
        .await
        .unwrap();
    s.write_all(b"t=1.5").await.unwrap();
    let mut ok = [0u8; 2];
    s.read_exact(&mut ok).await.unwrap();
    let (from, role, record) = rx.recv().await.unwrap();
    assert_eq!(
        (from, role, record),
        (inst_id.clone(), Role::Sender, b"t=1.5".to_vec())
    );
    // Unknown services and the wrong direction are refused.
    let e = inst
        .node
        .open_service(&nas_id, "nope/1", Flow::Send)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("No service"), "{e:#}");
    let e = nas
        .node
        .open_service(&inst_id, "test.ingest/1", Flow::Send)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("does not send"), "{e:#}");
    let e = inst
        .node
        .open_service(&nas_id, "test.ingest/1", Flow::Receive)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("does not receive files"), "{e:#}");

    // Files: the instrument pushes, the NAS hears what arrived.
    let ended: Arc<std::sync::Mutex<Vec<TransferEnded>>> = Default::default();
    let sink = ended.clone();
    nas.node.set_transfer_hook(move |e| sink.locked().push(e));
    let run = inst.dir.path().join("run-0001");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("spectrum.csv"), b"1,2,3\n").unwrap();
    std::fs::write(run.join("meta.json"), b"{}").unwrap();
    let t = inst.node.start_push(
        Target::Device(nas_id.clone()),
        vec![run],
        None,
        SyncOpts::default(),
    );
    until("pushed to the NAS", || {
        matches!(t.state(), TransferState::Done(_) | TransferState::Failed(_))
    })
    .await;
    assert!(
        matches!(t.state(), TransferState::Done(_)),
        "{:?}",
        t.state()
    );
    until("the NAS heard of it", || !ended.locked().is_empty()).await;
    let e = ended.locked()[0].clone();
    assert_eq!(e.direction, Direction::Incoming);
    assert_eq!(e.peer_id.as_deref(), Some(inst_id.as_str()));
    assert!(e.outcome.is_ok() && e.ended_ms >= e.started_ms);
    let mut names: Vec<String> = e
        .received
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["meta.json", "spectrum.csv"]);
    assert!(e.received.iter().all(|p| p.exists()));

    // Nothing goes the other way: the NAS can't push to the instrument.
    let back = nas.dir.path().join("back.txt");
    std::fs::write(&back, b"x").unwrap();
    let t = nas.node.start_push(
        Target::Device(inst_id.clone()),
        vec![back],
        None,
        SyncOpts::default(),
    );
    until("refused", || matches!(t.state(), TransferState::Failed(_))).await;

    // "Test": it works within the cap, the ways tried in order and none
    // after the first that works (on one computer, the local path from the
    // device's listed addresses, or a punched path); again at once is
    // refused.
    let started = std::time::Instant::now();
    let r = inst.node.test_connection(&nas_id).await.unwrap();
    assert!(started.elapsed() < remotesync_core::conntest::TEST_CAP + Duration::from_secs(1));
    use remotesync_core::conntest::{Outcome, Way};
    let ways: Vec<(Way, Outcome)> = r.steps.iter().map(|s| (s.way, s.outcome)).collect();
    let best = ways.iter().position(|(_, o)| *o == Outcome::Works);
    let Some(best) = best else {
        panic!("no way works: {r:?}");
    };
    assert_eq!(r.best, ways.get(best).map(|(w, _)| *w), "{r:?}");
    assert!(
        ways.iter()
            .skip(best + 1)
            .all(|(_, o)| *o == Outcome::NotNeeded),
        "{r:?}"
    );
    assert!(matches!(r.best, Some(Way::LanUdp | Way::Punched)), "{r:?}");
    let e = inst
        .node
        .test_connection(&nas_id)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("try again in"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn signs_in_with_a_code_or_a_github_token() {
    use remotesync_core::account::SignInHow;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let login = |d: &Dev| {
        d.node
            .account
            .locked()
            .account
            .as_ref()
            .map(|a| a.login.clone())
    };

    use remotesync_coord::proto::DeviceStatus;
    let status = |d: &Dev| d.node.account.locked().me.as_ref().map(|m| m.status);

    // The account's first device, through the browser: approved at once.
    let first = device("first-box", false);
    sign_in(&first, &url, "4242:coder").await;
    assert_eq!(status(&first), Some(DeviceStatus::Approved));

    // A code to enter on GitHub: shown, then signed in, waiting for approval.
    let a = device("code-box", false);
    a.node.sign_in_how(&url, SignInHow::Code).unwrap();
    until("the code", || {
        a.node.account.locked().code.as_deref() == Some("FAKE-CODE")
    })
    .await;
    until("signed in by code", || {
        a.node.account.locked().status == Status::Online
    })
    .await;
    assert_eq!(login(&a).as_deref(), Some("coder"));
    until("waiting for approval", || {
        status(&a) == Some(DeviceStatus::Pending)
    })
    .await;
    // Not one of the account's devices yet: not to the first device, and
    // the waiting one is shown only itself.
    let a_id = a.node.id().to_string();
    until("the first device sees it waiting", || {
        first
            .node
            .account
            .locked()
            .devices
            .iter()
            .any(|d| d.key == key(&a) && d.status == DeviceStatus::Pending)
    })
    .await;
    assert_eq!(relation(&first, &a_id), None);
    until("the waiting device is shown itself", || {
        let st = a.node.account.locked();
        st.devices.len() == 1 && st.devices[0].key == key(&a)
    })
    .await;
    assert!(a.node.config.locked().peers.is_empty());
    // A device limited to sending (signed in with a key) can't let it in.
    first
        .node
        .create_enroll_key("sender-box", 1, remotesync_coord::proto::Role::Sender, None)
        .unwrap();
    let mut secret = None;
    until("the key", || {
        secret = first
            .node
            .account
            .locked()
            .shown_key()
            .map(|k| k.key.clone());
        secret.is_some()
    })
    .await;
    let s = device("sender-box", false);
    // A key enrolls a managed device: a headless one.
    s.node.cli.store(true, std::sync::atomic::Ordering::Relaxed);
    s.node
        .sign_in_how(&url, SignInHow::Key(secret.unwrap()))
        .unwrap();
    until("signed in with the key", || {
        status(&s) == Some(DeviceStatus::Approved)
    })
    .await;
    s.node.approve_account_device(&key(&a)).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(status(&a), Some(DeviceStatus::Pending));
    // Approved there: one of the account's devices, both ways.
    first.node.approve_account_device(&key(&a)).unwrap();
    until("approved", || status(&a) == Some(DeviceStatus::Approved)).await;
    until("trusted by the first device", || {
        relation(&first, &a_id) == Some(Relation::Device)
    })
    .await;
    until("and trusting it", || {
        relation(&a, first.node.id()) == Some(Relation::Device)
    })
    .await;

    // A GitHub token.
    let b = device("token-box", false);
    b.node
        .sign_in_how(&url, SignInHow::Token("77:tokuser".into()))
        .unwrap();
    until("signed in by token", || {
        b.node.account.locked().status == Status::Online
    })
    .await;
    assert_eq!(login(&b).as_deref(), Some("tokuser"));
    // That account's first device: approved at once.
    until("approved at once", || {
        status(&b) == Some(DeviceStatus::Approved)
    })
    .await;

    // A bad one is refused.
    let c = device("bad-token", false);
    c.node
        .sign_in_how(&url, SignInHow::Token("nonsense".into()))
        .unwrap();
    until("refused", || {
        matches!(c.node.account.locked().status, Status::Denied(_))
    })
    .await;
}

/// A direct path of our own (see `punched.rs`), punched with the server's
/// address responder and offers (on one host, both "routers" keep their
/// ports), carries operations both ways and is kept for the next ones: as
/// a path of the iroh connection, since both devices carry them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_punch_a_path_of_their_own() {
    let _ = env_logger::builder().is_test(true).try_init();
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;
    let a = device("punch-a", false);
    let b = device("punch-b", false);
    // On one computer a local path would always work, and no punch be needed.
    a.node.without_local_path();
    b.node.without_local_path();
    sign_in(&a, &server, "5:eve").await;
    sign_in(&b, &server, "5:eve").await;
    let (a_id, b_id) = (a.node.id().to_string(), b.node.id().to_string());
    until("B online for A", || a.node.online_via_account(&b_id)).await;
    until("A known to B", || {
        relation(&b, &a_id) == Some(Relation::Device)
    })
    .await;

    let s = a
        .node
        .connect(&remotesync_core::node::Target::Device(b_id.clone()))
        .await
        .unwrap();
    // Punched, and the connection may run on it or on iroh's own direct
    // path, as good on one computer (whichever is faster).
    use remotesync_net::transport::Kind;
    assert!(
        matches!(s.kind(), Kind::Punched | Kind::Direct),
        "{:?}",
        s.kind()
    );
    s.finish().await;
    // (It counts once its first packet has come.)
    until("a punched path formed", || a.node.has_punched(&b_id)).await;
    // Operations on the kept connection, from either side.
    a.node.list(&b_id, "").await.unwrap();
    until("B keeps it too", || b.node.has_punched(&a_id)).await;
    b.node.list(&a_id, "").await.unwrap();

    // A speed test over it: both ways, with latency idle and under load.
    let t = a.node.speed_test(&b_id, 2 << 20).await.unwrap();
    // Punched, between two addresses on this computer: local.
    assert_eq!(t.path, "local");
    assert!(t.up_mbps > 0.0 && t.down_mbps > 0.0, "{t:?}");
    assert_eq!(t.idle.samples, 10);
    assert!(t.idle.median_ms > 0.0);
}

/// A device going to sleep says so (see `sleep/`): the others show it
/// asleep, not online, and a connection to it fails at once; awake again,
/// it's reached as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sleeping_devices_say_so() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;
    let a = device("sleepy", false);
    let b = device("awake", false);
    sign_in(&a, &server, "6:sam").await;
    sign_in(&b, &server, "6:sam").await;
    let a_id = a.node.id().to_string();
    until("A online for B", || b.node.online_via_account(&a_id)).await;

    a.node.set_asleep(true);
    until("B sees A asleep", || b.node.device_asleep(&a_id)).await;
    assert!(!b.node.online_via_account(&a_id));
    let started = std::time::Instant::now();
    let e = b.node.list(&a_id, "").await.unwrap_err();
    assert!(e.to_string().contains("asleep"), "{e:#}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "at once, not after a timeout"
    );

    a.node.set_asleep(false);
    until("B sees A awake", || {
        !b.node.device_asleep(&a_id) && b.node.online_via_account(&a_id)
    })
    .await;
    b.node.list(&a_id, "").await.unwrap();
}

/// Away (see `away.rs`): the account's other devices see it, and the away
/// time set on one device reaches the others through the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn away_and_its_time_are_shared() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;
    let a = device("idle", false);
    let b = device("busy", false);
    sign_in(&a, &server, "6:sam").await;
    sign_in(&b, &server, "6:sam").await;
    let a_id = a.node.id().to_string();
    until("A online for B", || b.node.online_via_account(&a_id)).await;
    until("the default away time", || b.node.away_minutes() == 5).await;
    assert!(!b.node.device_away(&a_id));

    a.node.set_away(true);
    until("B sees A away", || b.node.device_away(&a_id)).await;
    assert!(b.node.online_via_account(&a_id), "away is still online");
    a.node.set_away(false);
    until("B sees A back", || !b.node.device_away(&a_id)).await;

    a.node.set_away_minutes(15).unwrap();
    until("B hears the new away time", || b.node.away_minutes() == 15).await;
    assert!(a.node.set_away_minutes(0).is_err());
}

/// The app's snapshot with a transfer that has no connection yet (just
/// started, or its device unreachable) comes back: it once locked the
/// transfer's path twice and hung, and with it every send after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_with_a_transfer_not_connected_yet() {
    let a = device("sender", false);
    let file = a.dir.path().join("note.txt");
    std::fs::write(&file, b"hi").unwrap();
    let t = a.node.start_push(
        Target::Device("ab".repeat(32)),
        vec![file],
        None,
        SyncOpts::default(),
    );
    assert!(t.path.locked().is_none(), "not connected");
    let node = a.node.clone();
    let snap = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || remotesync_core::api::dto::snapshot(&node)),
    )
    .await
    .expect("the snapshot came back")
    .unwrap();
    assert_eq!(snap.transfers.len(), 1);
}

/// Do not disturb (others see the account busy) set on one device
/// reaches the account's others through the server, and ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn do_not_disturb_is_shared() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, server) = server().await;
    let a = device("quiet", false);
    let b = device("other", false);
    sign_in(&a, &server, "6:sam").await;
    sign_in(&b, &server, "6:sam").await;
    until("A knows the server keeps it", || {
        a.node.account.locked().busy_kept
    })
    .await;
    a.node
        .set_busy(Some(30), Some("  In a meeting ".into()))
        .unwrap();
    until("B sees Do not disturb", || {
        b.node
            .account
            .locked()
            .busy
            .as_ref()
            .is_some_and(|(t, r)| *t > chat::now_ms() && r.as_deref() == Some("In a meeting"))
    })
    .await;
    assert!(
        a.node.set_busy(Some(25 * 60), None).is_err(),
        "at most 24 h"
    );
    a.node.set_busy(None, None).unwrap();
    until("B sees it end", || b.node.account.locked().busy.is_none()).await;
}
