//! The administrator's actions on the running server.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_coord::client::Event;
use remotesync_coord::proto::ServerMsg;
use remotesync_net::remote::PeerAddr;
use remotesync_net::transport::Kind;
use remotesync_server::db::Db;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{browser_sign_in, remote_with, server, server_full, sign_in, start_device};

/// `remotesync-server revoke` goes through the running server's admin
/// socket: the account's devices are cut off the API and the relay at once.
#[tokio::test(flavor = "multi_thread")]
async fn admin_revoke_cuts_off_at_once() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("admin.sock");
    let (running, public) = server_full(
        Db::open(&dir.path().join("server.db")).unwrap(),
        Some(sock.clone()),
    )
    .await;
    let relay_url = running.app.info.relay_url.clone().unwrap();

    // X (account ann) and D (account dan), reachable only through the relay.
    let mut x = start_device(&public, "x-ray");
    let x_tok = sign_in(&mut x, "1:ann").await;
    let mut d = start_device(&public, "delta");
    let d_tok = sign_in(&mut d, "2:dan").await;
    let x_allow = Arc::new(Mutex::new(HashSet::from([d.id.public_key()])));
    let d_allow = Arc::new(Mutex::new(HashSet::from([x.id.public_key()])));
    let rx = remote_with(&x, &relay_url, &x_tok, x_allow, true).await;
    let rd = remote_with(&d, &relay_url, &d_tok, d_allow, true).await;
    assert!(rx.online(Duration::from_secs(10)).await);
    assert!(rd.online(Duration::from_secs(10)).await);
    tokio::spawn({
        let rx = rx.clone();
        async move {
            while let Some(r) = rx.accept().await {
                let Ok(mut s) = r else { continue };
                tokio::spawn(async move {
                    let mut b = [0u8; 1];
                    if s.read_exact(&mut b).await.is_ok() {
                        let _ = s.write_all(&b).await;
                        s.finish().await;
                    }
                });
            }
        }
    });
    let x_addr = PeerAddr {
        direct: vec![],
        ..rx.addr()
    };
    rd.add_peer(&x_addr).unwrap();
    let mut s = rd.connect(&x.id.public_key()).await.unwrap();
    assert_eq!(s.kind(), Kind::Relay);
    s.write_all(b"1").await.unwrap();
    let mut b = [0u8; 1];
    s.read_exact(&mut b).await.unwrap();
    s.finish().await;

    // The admin command (`remotesync-server revoke ann`), through the socket.
    let t = std::time::Instant::now();
    let ann = running.app.db.account_by_login("ann").unwrap().unwrap();
    let revoke = remotesync_server::admin::Request::RevokeAccount { account: ann.id };
    #[cfg(unix)]
    let said = remotesync_server::admin::ask(&sock, Some(revoke))
        .await
        .unwrap()
        .expect("the server answers on its admin socket")
        .1
        .unwrap();
    // No admin socket off Unix: the same action, straight to the server.
    #[cfg(not(unix))]
    let said = running.app.admin(revoke).unwrap();
    assert!(said.contains("@ann"), "{said}");

    let reason = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Server(ServerMsg::Denied { reason }) = x.events.recv().await.unwrap() {
                return reason;
            }
        }
    })
    .await
    .expect("X wasn't cut off");
    assert!(reason.contains("administrator"), "{reason}");
    eprintln!("cut off after {:?}", t.elapsed());

    // The relay dropped X and won't take it back: D can't reach it.
    let again = tokio::time::timeout(Duration::from_secs(10), async {
        let mut s = rd.connect(&x.id.public_key()).await?;
        s.write_all(b"2").await?;
        let mut b = [0u8; 1];
        s.read_exact(&mut b).await?;
        anyhow::Ok(())
    })
    .await;
    assert!(
        !matches!(again, Ok(Ok(()))),
        "X still reachable through the relay"
    );

    // D, of another account, is untouched.
    assert!(running.app.db.session(&d_tok).unwrap().is_some());
    rx.close().await;
    rd.close().await;
    drop(running);
}

/// The admin screen's socket: a live view, and actions that act at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn admin_socket_shows_and_acts() {
    use remotesync_server::admin::{Request, Response, Snapshot, encode};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncBufReadExt;

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run/admin.sock");
    let (_running, public) = server_full(Db::memory().unwrap(), Some(sock.clone())).await;
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "socket is owner-only");

    let mut x = start_device(&public, "x-ray");
    sign_in(&mut x, "1:ann").await;

    let s = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let mut lines = tokio::io::BufReader::new(r).lines();
    let mut next = async || -> Response {
        let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&l).unwrap()
    };
    w.write_all(&encode(&Request::Subscribe).unwrap())
        .await
        .unwrap();
    let snap: Snapshot = loop {
        if let Response::Snapshot(s) = next().await
            && !s.connections.is_empty()
        {
            break s;
        }
    };
    let ann = &snap.accounts[0];
    assert_eq!(ann.login, "ann");
    // Statistics: totals since start (no names), and the machine.
    let st = &snap.stats.since_start;
    assert!(st.connections >= 1 && st.sign_ins >= 1, "{st:?}");
    assert_eq!(snap.stats.devices_now, 1);
    assert!(snap.stats.system.cpus >= 1);
    assert_eq!(ann.devices[0].connections, 1);
    assert_eq!(snap.connections[0].ip, "127.0.0.1");

    // An unknown device: refused, and said so.
    w.write_all(&encode(&Request::RemoveDevice { key: "00".into() }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Done { ok, .. } = next().await {
            assert!(!ok);
            break;
        }
    }

    // Revoke: the device is told at once and its connection is gone.
    w.write_all(&encode(&Request::RevokeAccount { account: ann.id }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Done { ok, message } = next().await {
            assert!(ok, "{message}");
            break;
        }
    }
    x.wait(|m| matches!(m, ServerMsg::Denied { .. }).then_some(()))
        .await;
    loop {
        if let Response::Snapshot(s) = next().await {
            assert!(s.connections.is_empty());
            break;
        }
    }

    // Delete: the account is gone from the view.
    w.write_all(&encode(&Request::DeleteAccount { account: ann.id }).unwrap())
        .await
        .unwrap();
    loop {
        if let Response::Snapshot(s) = next().await
            && s.accounts.is_empty()
        {
            break;
        }
    }
}

/// A ban removes the account and its devices at once, and keeps it out:
/// signing in again through GitHub is refused, until the ban is lifted.
#[tokio::test(flavor = "multi_thread")]
async fn banned_accounts_are_cut_off_and_stay_out() {
    use remotesync_server::admin::Request;
    let (running, public) = server().await;
    let mut d = start_device(&public, "eve-laptop");
    sign_in(&mut d, "5:eve").await;
    running.app.admin(Request::Ban { account: 5 }).unwrap();
    let reason = d
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("banned"), "{reason}");
    assert!(running.app.db.account(5).unwrap().is_none());
    assert_eq!(running.app.db.bans().unwrap()[0].login, "eve");

    // Back through the browser, even under another name: refused.
    let mut again = start_device(&public, "eve-desktop");
    let url = again
        .wait(|m| match m {
            ServerMsg::LoginRequired { url } => Some(url.clone()),
            _ => None,
        })
        .await;
    assert!(!browser_sign_in(&url, "5:eve-renamed").await.is_success());
    let reason = again
        .wait(|m| match m {
            ServerMsg::Denied { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("banned"), "{reason}");

    running.app.admin(Request::Unban { account: 5 }).unwrap();
    let mut back = start_device(&public, "eve-laptop");
    sign_in(&mut back, "5:eve").await;
}
