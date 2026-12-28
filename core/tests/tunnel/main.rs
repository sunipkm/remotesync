//! Tunnels end to end: two devices of one account, a local account server
//! (and relay), real TCP and UDP services on localhost.
//!
//! `cargo test -p remotesync-core --test tunnel`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

mod support;

#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::busy::Busy;
use remotesync_core::config::Relation;
use remotesync_core::tunnel::parse_rules;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use support::*;

#[test]
fn tunnels_and_forwards_both_ways() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop = device("laptop", &da);
    let box_ = device("box", &db);
    sign_in(&laptop, &url, "1:ann").await;
    sign_in(&box_, &url, "1:ann").await;
    let lid = laptop.id().to_string();
    let bid = box_.id().to_string();
    until("the two know each other", || {
        laptop.config.locked().relation(&bid) == Some(Relation::Device)
            && box_.config.locked().relation(&lid) == Some(Relation::Device)
    })
    .await;
    laptop.start_tunnels();
    box_.start_tunnels();

    // A service on the box.
    let echo = tcp_echo("box:").await;

    // Off until turned on there.
    let e = laptop
        .tunnel_to(&bid, echo)
        .await
        .map(|_| ())
        .expect_err("refused");
    assert!(e.to_string().contains("does not permit tunnels"), "{e:#}");

    // On, but only 22 by default.
    box_.tunnel_settings(&["on".into()], true).unwrap();
    let e = laptop
        .tunnel_to(&bid, echo)
        .await
        .map(|_| ())
        .expect_err("refused");
    assert!(e.to_string().contains("is not permitted"), "{e:#}");

    // Allowed: a tunnel to it carries bytes both ways (what ssh's
    // ProxyCommand gets).
    box_.tunnel_settings(&[echo.to_string()], true).unwrap();
    let mut t = laptop.tunnel_to(&bid, echo).await.unwrap();
    t.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 64];
    let n = t.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"box:hello");
    assert_eq!(box_.busy(), None);
    // An SSH connection, where this computer has a server.
    if let Ok(ssh) = laptop.tunnel_to(&bid, 22).await {
        until("the connection counts", || box_.busy() == Some(Busy::Ssh)).await;
        drop(ssh);
        until("the connection ended", || box_.busy().is_none()).await;
    }

    // A service learns who is behind a connection; one from a program here
    // is told apart.
    #[cfg(unix)]
    {
        box_.start_streams();
        let whois = tcp_whois(box_.home.clone()).await;
        box_.tunnel_settings(&[whois.to_string()], true).unwrap();
        let t = laptop.tunnel_to(&bid, whois).await.unwrap();
        assert_eq!(all(t).await, "ann on laptop");
        let t = TcpStream::connect(("127.0.0.1", whois)).await.unwrap();
        assert_eq!(all(t).await, "here");
    }

    // The same through the running app's control socket (what
    // `remotesync tunnel` uses when the app or daemon is running): the
    // device by name, an answer line, then length-prefixed chunks.
    #[cfg(unix)]
    {
        use remotesync_core::tunnel::relay::{read_chunk, write_chunk};
        use std::io::BufRead;
        let (mine, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let node = laptop.clone();
        std::thread::spawn(move || {
            remotesync_core::tunnel::relay::serve_tunnel(node, Arc::new(theirs), "box".into(), echo)
        });
        let reply = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            std::io::BufReader::new(&mine).read_line(&mut line).unwrap();
            assert!(line.contains("\"ok\":true"), "{line}");
            let mut c = &mine;
            write_chunk(&mut c, b"via the app").unwrap();
            let reply = read_chunk(&mut c).unwrap();
            write_chunk(&mut c, &[]).unwrap();
            // The end comes back as an empty chunk.
            while !read_chunk(&mut c).unwrap().is_empty() {}
            reply
        })
        .await
        .unwrap();
        assert_eq!(reply, b"box:via the app");
    }

    // Nothing listening there: said so.
    let dead = free_port();
    box_.tunnel_settings(&[dead.to_string()], true).unwrap();
    let e = laptop
        .tunnel_to(&bid, dead)
        .await
        .map(|_| ())
        .expect_err("refused");
    assert!(e.to_string().contains("Nothing is listening"), "{e:#}");

    let resolve = |d: &str| {
        Ok(if d == "box" {
            bid.clone()
        } else {
            d.to_string()
        })
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // box:<echo> to here:<p>: the box's service, here.
    let here = free_port();
    let rule = parse_rules(
        &[format!("box:{echo}"), "to".into(), format!("here:{here}")],
        false,
        resolve,
    )
    .unwrap()
    .remove(0);
    let f1 = tokio::spawn(laptop.clone().run_forward(rule, tx.clone()));
    assert!(rx.recv().await.unwrap().ends_with("ready"));
    assert_eq!(ask_tcp(here, "one").await, "box:one");

    // here:<laptop echo> to box:<q>: the laptop's service, on the box.
    let mine = tcp_echo("laptop:").await;
    let there = free_port();
    let rule = parse_rules(
        &[format!("here:{mine}"), "to".into(), format!("box:{there}")],
        false,
        resolve,
    )
    .unwrap()
    .remove(0);
    // Listening there needs its own permission.
    let refused = laptop.clone().run_forward(rule.clone(), tx.clone()).await;
    assert!(
        refused
            .err()
            .is_some_and(|e| e.to_string().contains("Listening on port")),
        "listening refused unless allowed"
    );
    box_.tunnel_settings(&["listen".into(), there.to_string()], true)
        .unwrap();
    let f2 = tokio::spawn(laptop.clone().run_forward(rule, tx.clone()));
    assert!(rx.recv().await.unwrap().ends_with("ready"));
    assert_eq!(ask_tcp(there, "two").await, "laptop:two");

    // UDP, the box's service here.
    let uecho = udp_echo("box-udp:").await;
    box_.tunnel_settings(&[format!("udp/{uecho}")], true)
        .unwrap();
    let uhere = free_udp_port();
    let rule = parse_rules(
        &[
            format!("box:udp/{uecho}"),
            "to".into(),
            format!("here:{uhere}"),
        ],
        false,
        resolve,
    )
    .unwrap()
    .remove(0);
    let f3 = tokio::spawn(laptop.clone().run_forward(rule, tx.clone()));
    assert!(rx.recv().await.unwrap().ends_with("ready"));
    assert_eq!(ask_udp(uhere, "three").await, "box-udp:three");

    // UDP the other way: the laptop's service, on the box.
    let umine = udp_echo("laptop-udp:").await;
    let uthere = free_udp_port();
    box_.tunnel_settings(&["listen".into(), format!("udp/{uthere}")], true)
        .unwrap();
    let rule = parse_rules(
        &[
            format!("here:udp/{umine}"),
            "to".into(),
            format!("box:{uthere}"),
        ],
        false,
        resolve,
    )
    .unwrap()
    .remove(0);
    let f4 = tokio::spawn(laptop.clone().run_forward(rule, tx.clone()));
    assert!(rx.recv().await.unwrap().ends_with("ready"));
    assert_eq!(ask_udp(uthere, "four").await, "laptop-udp:four");

    // Stopping a forward to the box stops its listener there.
    f2.abort();
    let mut closed = false;
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", there)).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(closed, "the box stopped listening once the forward ended");
    for f in [f1, f3, f4] {
        f.abort();
    }
}

/// A headless device lets the account's authorized devices in by default
/// (so `rss box` works from a laptop): user devices, headless or not, and
/// not managed devices; once `allow` is set there, that's what counts.
#[test]
fn headless_devices_let_authorized_devices_in() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let (_server, url) = server().await;
            let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
            let laptop = device("laptop", &dirs[0]);
            let nas = device("nas", &dirs[1]);
            let pi = device("pi", &dirs[2]);
            for n in [&nas, &pi] {
                n.cli.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            for n in [&laptop, &nas, &pi] {
                sign_in(n, &url, "1:ann").await;
            }
            let nid = nas.id().to_string();
            until("they know each other, and which are headless", || {
                let st = nas.account.locked();
                st.devices.len() == 3 && st.devices.iter().filter(|d| d.cli).count() == 2
            })
            .await;
            for n in [&laptop, &nas, &pi] {
                n.start_tunnels();
            }
            // Any port of the nas, by default (no `tunnel allow PORT`).
            let echo = tcp_echo("nas:").await;
            assert!(nas.tunnel_status().contains("from your authorized devices"));

            let mut t = laptop.tunnel_to(&nid, echo).await.unwrap();
            t.write_all(b"hi").await.unwrap();
            let mut buf = [0u8; 16];
            let n = t.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"nas:hi");

            // A headless user device too.
            let mut t = pi.tunnel_to(&nid, echo).await.unwrap();
            t.write_all(b"pi").await.unwrap();
            let n = t.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"nas:pi");

            // Not a managed device: one that no Accept entry names is
            // turned away before the default applies.
            let pi_key = laptop
                .account
                .locked()
                .devices
                .iter()
                .find(|d| d.name == "pi")
                .unwrap()
                .key
                .clone();
            laptop
                .set_device_caps(&pi_key, remotesync_coord::caps::Caps::default())
                .unwrap();
            until("the nas knows pi is managed", || {
                nas.account
                    .locked()
                    .devices
                    .iter()
                    .any(|d| d.name == "pi" && d.caps.is_some())
            })
            .await;
            let e = pi
                .tunnel_to(&nid, echo)
                .await
                .map(|_| ())
                .expect_err("refused");
            assert!(e.to_string().contains("Not allowed"), "{e:#}");

            // Listening there stays as allowed (none by default).
            let there = free_port();
            let rule = parse_rules(
                &["here:4000".into(), "to".into(), format!("nas:{there}")],
                false,
                |d: &str| {
                    Ok(if d == "nas" {
                        nid.clone()
                    } else {
                        d.to_string()
                    })
                },
            )
            .unwrap()
            .remove(0);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let refused = laptop.clone().run_forward(rule, tx).await;
            assert!(
                refused
                    .err()
                    .is_some_and(|e| e.to_string().contains("Listening on port")),
                "listening refused unless allowed"
            );

            nas.tunnel_settings(&["off".into()], true).unwrap();
            let e = laptop
                .tunnel_to(&nid, echo)
                .await
                .map(|_| ())
                .expect_err("refused");
            assert!(e.to_string().contains("does not permit tunnels"), "{e:#}");
        });
}

/// A managed device's capabilities (docs/CAPABILITIES.md), set by its
/// sponsor: Accept decides who reaches it and with what; SSH is apart.
#[test]
fn capabilities_decide_what_reaches_a_command_line_device() {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Who};
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let (_server, url) = server().await;
            let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
            let laptop = device("laptop", &dirs[0]);
            let nas = device("nas", &dirs[1]);
            let bob = device("bob-laptop", &dirs[2]);
            nas.cli.store(true, std::sync::atomic::Ordering::Relaxed);
            for n in [&laptop, &nas] {
                sign_in(n, &url, "1:ann").await;
            }
            sign_in(&bob, &url, "2:bob").await;
            let nid = nas.id().to_string();
            until("they know each other", || {
                laptop.account.locked().devices.len() == 2
                    && nas.config.locked().relation(laptop.id()) == Some(Relation::Device)
            })
            .await;
            // Bob is a collaborator.
            laptop.invite_contact("bob").unwrap();
            until("Bob is asked", || {
                !bob.account.locked().contacts.invites_in.is_empty()
            })
            .await;
            bob.answer_invite(1, true).unwrap();
            until("collaborators", || {
                laptop.config.locked().relation(bob.id()) == Some(Relation::Contact)
            })
            .await;
            for n in [&laptop, &nas, &bob] {
                n.start_tunnels();
            }
            let echo = tcp_echo("nas:").await;
            let other = tcp_echo("other:").await;
            let nas_key = laptop
                .account
                .locked()
                .devices
                .iter()
                .find(|d| d.name == "nas")
                .unwrap()
                .key
                .clone();
            let set = |caps: Caps| {
                laptop.set_device_caps(&nas_key, caps.clone()).unwrap();
                caps
            };
            let has = |caps: &Caps| nas.config.locked().my_caps().as_ref() == Some(caps);
            let refused = |r: anyhow::Result<()>| r.expect_err("refused").to_string();

            // Accept Any: the sponsor's user devices, within one port.
            let caps = set(Caps {
                tunnel: vec![(echo, echo)],
                ..Caps::default()
            });
            until("the nas has them, checked", || has(&caps)).await;
            let mut t = laptop.tunnel_to(&nid, echo).await.unwrap();
            t.write_all(b"hi").await.unwrap();
            let mut buf = [0u8; 16];
            let n = t.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"nas:hi");
            let e = refused(laptop.tunnel_to(&nid, other).await.map(|_| ()));
            assert!(e.contains("is not permitted"), "{e}");
            let e = format!(
                "{:#}",
                laptop.list(&nid, "").await.expect_err("no browsing")
            );
            assert!(e.contains("browsing"), "{e}");
            // Bob isn't accepted: he isn't even shown the nas.
            assert!(bob.config.locked().peer(&nid).is_none());
            // So the nas, which knows Bob's device, leaves it out of its
            // regular syncs.
            until("the nas knows Bob's device", || {
                nas.config.locked().peer(bob.id()).is_some()
            })
            .await;
            assert!(!nas.config.locked().is_shown_to(bob.id()));
            assert!(nas.config.locked().is_shown_to(laptop.id()));
            assert_eq!(nas.sync_all().await.1, 1, "the laptop only");
            // The nas (a managed device) can't browse the laptop.
            let e = format!(
                "{:#}",
                nas.list(laptop.id(), "")
                    .await
                    .expect_err("not its to browse")
            );
            assert!(e.contains("Not allowed"), "{e}");

            // A Selection: Bob gets the port and SSH; Ann's devices aren't
            // listed, so nothing but SSH (the sponsor always may).
            let caps = set(Caps {
                tunnel: vec![(echo, echo)],
                accept: Accept::Selection(vec![Entry {
                    who: Who::Person(2),
                    gets: Gets {
                        tunnel: vec![(echo, echo)],
                        ..Gets::default()
                    },
                    extra: Default::default(),
                }]),
                ssh_in: vec![2],
                ..Caps::default()
            });
            until("the nas has them", || has(&caps)).await;
            until("Bob is shown the nas", || {
                bob.config.locked().peer(&nid).is_some()
            })
            .await;
            assert!(nas.config.locked().is_shown_to(bob.id()));
            let mut t = bob.tunnel_to(&nid, echo).await.unwrap();
            t.write_all(b"yo").await.unwrap();
            let n = t.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"nas:yo");
            let e = refused(laptop.tunnel_to(&nid, echo).await.map(|_| ()));
            assert!(e.contains("Not allowed"), "{e}");
            // SSH: not refused by capabilities (whether an ssh server
            // answers here is another matter).
            for n in [&laptop, &bob] {
                if let Err(e) = n.tunnel_to(&nid, 22).await {
                    let e = e.to_string();
                    assert!(!e.contains("allowed") && !e.contains("permitted"), "{e}");
                }
            }
            // An open tunnel closes once its entry is gone.
            let mut open = bob.tunnel_to(&nid, echo).await.unwrap();
            let caps = set(Caps {
                accept: Accept::Selection(vec![]),
                ..caps
            });
            until("the nas has them", || has(&caps)).await;
            let closed = tokio::time::timeout(Duration::from_secs(10), async {
                let mut b = [0u8; 8];
                loop {
                    match open.read(&mut b).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
            .await;
            assert!(closed.is_ok(), "the tunnel stayed open");
            // ...but for a collaborator not named in SSH In (still shown the
            // nas: a port).
            let caps = set(Caps {
                ssh_in: vec![],
                accept: Accept::Selection(vec![Entry {
                    who: Who::Person(2),
                    gets: Gets {
                        tunnel: vec![(echo, echo)],
                        ..Gets::default()
                    },
                    extra: Default::default(),
                }]),
                ..caps
            });
            until("the nas has them", || has(&caps)).await;
            let e = refused(bob.tunnel_to(&nid, 22).await.map(|_| ()));
            assert!(e.contains("SSH into"), "{e}");

            // The collaboration ends: Bob leaves its SSH In.
            let caps = set(Caps {
                ssh_in: vec![2],
                ..caps
            });
            until("the nas has them", || has(&caps)).await;
            laptop.remove_contact_account(2).unwrap();
            until("Bob is out of it", || {
                nas.config
                    .locked()
                    .my_caps()
                    .is_some_and(|c| c.ssh_in.is_empty())
            })
            .await;
            let caps = set(Caps {
                accept: Accept::Selection(vec![Entry {
                    who: Who::Person(1),
                    gets: Gets::default(),
                    extra: Default::default(),
                }]),
                ssh_in: vec![],
                ..caps
            });
            until("the nas has them", || has(&caps)).await;

            // Not confirmed by the server for over a week: no one gets in.
            let confirmed = nas
                .config
                .locked()
                .account
                .as_ref()
                .unwrap()
                .caps_confirmed_ms;
            assert!(confirmed > 0);
            nas.config
                .locked()
                .account
                .as_mut()
                .unwrap()
                .caps_confirmed_ms = confirmed - remotesync_coord::caps::HOLD_MS - 1;
            assert_eq!(
                nas.config.locked().grant(laptop.id()),
                remotesync_core::config::Grant::Refused
            );
            nas.config
                .locked()
                .account
                .as_mut()
                .unwrap()
                .caps_confirmed_ms = confirmed;

            // Its own record, edited, isn't believed: no one gets anything.
            assert!(matches!(
                nas.config.locked().grant(laptop.id()),
                remotesync_core::config::Grant::Gets(_)
            ));
            {
                let mut cfg = nas.config.locked();
                let a = cfg.account.as_mut().unwrap();
                let s = a.caps.as_mut().unwrap();
                assert!(s.body.contains("selection"));
                s.body = s.body.replace("selection", "any");
            }
            assert_eq!(
                nas.config.locked().grant(laptop.id()),
                remotesync_core::config::Grant::Refused
            );
        });
}

/// A user device lets a collaborator in, set from another of the account's
/// user devices (`guests.rs`).
#[test]
fn a_collaborator_is_let_in_to_a_user_device() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let (_server, url) = server().await;
            let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
            let laptop = device("laptop", &dirs[0]);
            let studio = device("studio", &dirs[1]);
            let bob = device("bob-laptop", &dirs[2]);
            for n in [&laptop, &studio] {
                sign_in(n, &url, "1:ann").await;
            }
            sign_in(&bob, &url, "2:bob").await;
            let sid = studio.id().to_string();
            until("Ann's devices know each other", || {
                laptop.config.locked().relation(&sid) == Some(Relation::Device)
                    && studio.config.locked().relation(laptop.id()) == Some(Relation::Device)
                    && studio.account.locked().devices.len() == 2
            })
            .await;
            for n in [&laptop, &studio, &bob] {
                n.start_tunnels();
            }
            let why = |e: anyhow::Error| format!("{e:#}");

            // An older RemoteSync there (no such service yet): said so.
            let e = why(laptop.device_guests(&sid).await.expect_err("no service"));
            assert!(e.contains("requires an update"), "{e}");
            for n in [&laptop, &studio, &bob] {
                n.start_guests();
            }
            assert!(laptop.device_guests(&sid).await.unwrap().is_empty());
            // Not a collaborator yet.
            let e = why(laptop
                .give_access(&sid, 2, true, "")
                .await
                .expect_err("a stranger"));
            assert!(e.contains("Only a collaborator"), "{e}");

            let befriend = || async {
                laptop.invite_contact("bob").unwrap();
                until("Bob is asked", || {
                    !bob.account.locked().contacts.invites_in.is_empty()
                })
                .await;
                bob.answer_invite(1, true).unwrap();
                until("collaborators", || {
                    studio.config.locked().relation(bob.id()) == Some(Relation::Contact)
                        && bob.config.locked().relation(&sid) == Some(Relation::Contact)
                })
                .await;
            };
            befriend().await;
            let echo = tcp_echo("studio:").await;
            let other = tcp_echo("other:").await;
            let refused = |r: anyhow::Result<()>| r.expect_err("refused").to_string();

            // Ann's own switch, on for any port, is for her devices only.
            studio
                .tunnel_settings(&["on".into(), "any".into()], true)
                .unwrap();
            let e = refused(bob.tunnel_to(&sid, echo).await.map(|_| ()));
            assert!(e.contains("Only the owner's devices"), "{e}");
            studio.tunnel_settings(&["off".into()], true).unwrap();

            // SSH alone, from the laptop: the studio's list has it.
            let list = laptop.give_access(&sid, 2, true, "").await.unwrap();
            assert_eq!(remotesync_core::guests::guests_text(&list), "@bob: SSH");
            assert_eq!(studio.config.locked().tunnel.guests, list);
            if let Err(e) = bob.tunnel_to(&sid, 22).await {
                let e = e.to_string();
                assert!(!e.contains("allowed") && !e.contains("permitted"), "{e}");
            }
            let e = refused(bob.tunnel_to(&sid, echo).await.map(|_| ()));
            assert!(e.contains("is not permitted"), "{e}");

            // The person is named, and not only the device.
            #[cfg(unix)]
            {
                studio.start_streams();
                let whois = tcp_whois(studio.home.clone()).await;
                laptop
                    .give_access(&sid, 2, false, &whois.to_string())
                    .await
                    .unwrap();
                let t = bob.tunnel_to(&sid, whois).await.unwrap();
                // His laptop lets Ann in nowhere: the server leaves it
                // unnamed to her, so it is told by its ID.
                let short = remotesync_core::identity::short_id(bob.id());
                assert_eq!(all(t).await, format!("bob on {short}"));
            }

            // A port, without SSH; the studio's own tunnels stay off.
            laptop
                .give_access(&sid, 2, false, &echo.to_string())
                .await
                .unwrap();
            let mut open = bob.tunnel_to(&sid, echo).await.unwrap();
            open.write_all(b"hi").await.unwrap();
            let mut buf = [0u8; 16];
            let n = open.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"studio:hi");
            let e = refused(bob.tunnel_to(&sid, 22).await.map(|_| ()));
            assert!(e.contains("SSH into"), "{e}");
            let e = refused(bob.tunnel_to(&sid, other).await.map(|_| ()));
            assert!(e.contains("is not permitted"), "{e}");
            let e = refused(laptop.tunnel_to(&sid, echo).await.map(|_| ()));
            assert!(e.contains("does not permit tunnels"), "{e}");
            // Bob can't open a port there, nor see or change who's let in.
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let rule = parse_rules(
                &[format!("here:{other}"), "to".into(), "studio:9".into()],
                false,
                |_| Ok(sid.clone()),
            )
            .unwrap()
            .remove(0);
            let e = refused(bob.clone().run_forward(rule, tx).await);
            assert!(e.contains("Listening on ports"), "{e}");
            assert!(bob.device_guests(&sid).await.is_err());
            assert!(bob.give_access(&sid, 2, true, "").await.is_err());
            assert!(
                laptop.give_access(&sid, 2, true, "any").await.is_err(),
                "each port is named"
            );

            let closes = |mut t: remotesync_core::transport::Stream| async move {
                let closed = tokio::time::timeout(Duration::from_secs(10), async {
                    let mut b = [0u8; 8];
                    while matches!(t.read(&mut b).await, Ok(n) if n > 0) {}
                })
                .await;
                assert!(closed.is_ok(), "the tunnel stayed open");
            };
            // Taken away: the open tunnel closes.
            assert!(laptop.remove_access(&sid, 2).await.unwrap().is_empty());
            closes(open).await;

            // The collaboration ends: the access goes, and stays gone when
            // it begins again.
            studio
                .give_access(&sid, 2, false, &echo.to_string())
                .await
                .unwrap();
            let open = bob.tunnel_to(&sid, echo).await.unwrap();
            laptop.remove_contact_account(2).unwrap();
            closes(open).await;
            until("no one is let in", || {
                studio.config.locked().tunnel.guests.is_empty()
                    && bob.config.locked().relation(&sid).is_none()
            })
            .await;
            befriend().await;
            let e = refused(bob.tunnel_to(&sid, echo).await.map(|_| ()));
            assert!(e.contains("Only the owner's devices"), "{e}");
        });
}
