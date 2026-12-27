//! Organizations: who may sign in, for how long, and the directory.

use std::time::Duration;

use remotesync_coord::proto::{ClientMsg, ServerMsg};
use remotesync_server::config;
use remotesync_server::db::Db;

use super::{server, server_with, sign_in, start_device};

/// A renewed GitHub token is stored and keeps access. One GitHub rejects
/// (and can't be renewed) ends access with "sign in again", and is
/// dropped; signing in again restores access. Leaving ends it too.
#[tokio::test(flavor = "multi_thread")]
async fn renewed_tokens_keep_access_and_rejected_ones_end_it() {
    use remotesync_server::auth::GhToken;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    let mut d = start_device(&public, "ann-laptop");
    let session = sign_in(&mut d, "6:ann").await;
    let ann = app.db.account(6).unwrap().unwrap();
    let now = remotesync_server::db::now_ms();
    let day = 24 * 3600 * 1000;

    // Renewable: the renewed token is stored, membership confirmed.
    app.db
        .upsert_account(&ann, Some(&GhToken::lasting("renewable")))
        .unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    let due = app.db.accounts_to_check(i64::MAX, i64::MAX).unwrap();
    assert_eq!(due[0].token, GhToken::lasting("renewed"));
    assert!(due[0].checked_ms >= now);
    assert!(app.db.session(&session).unwrap().is_some());

    // Rejected, not renewable: access ends, told to sign in again, and the
    // dead token is dropped (no more checks with it).
    app.db
        .set_gh_token(6, &GhToken::lasting("expired"))
        .unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
    let reason = d
        .wait(|m| match m {
            ServerMsg::Denied { reason } | ServerMsg::Error { message: reason } => {
                Some(reason.clone())
            }
            _ => None,
        })
        .await;
    assert!(reason.contains("Sign in again"), "{reason}");
    assert!(
        app.db
            .accounts_to_check(i64::MAX, i64::MAX)
            .unwrap()
            .is_empty()
    );

    // Signing in again restores access; actually leaving ends it at once.
    let mut again = start_device(&public, "ann-laptop-2");
    let session = sign_in(&mut again, "6:ann").await;
    app.db.set_gh_token(6, &GhToken::lasting("gone")).unwrap();
    app.db.set_checked_ms(6, now - day).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
}

/// Several organizations: an account signs in as a member of any of them,
/// and keeps access while it is a member of one; leaving all of them, or
/// the removal of its last one, ends it.
#[tokio::test(flavor = "multi_thread")]
async fn several_organizations() {
    use remotesync_server::admin::Request;
    use remotesync_server::auth::GhToken;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    let added = app
        .admin_request(Request::AddOrg {
            login: "lab".into(),
        })
        .await
        .unwrap();
    assert!(added.contains("Added lab"), "{added}");
    app.admin_request(Request::AddOrg {
        login: "other".into(),
    })
    .await
    .unwrap();
    assert!(
        app.admin_request(Request::AddOrg {
            login: "lab".into()
        })
        .await
        .is_err(),
        "already there"
    );
    let ids: Vec<u64> = app.db.orgs().unwrap().iter().map(|o| o.id).collect();
    let (lab, other) = (ids[0], ids[1]);
    let orgs = remotesync_server::auth::org_names(&app.provider.orgs()).unwrap();
    assert!(orgs.contains("lab") && orgs.contains("other"), "{orgs}");

    // Signed in as a member of both: both recorded.
    let mut d = start_device(&public, "ann-laptop");
    let session = sign_in(&mut d, "6:ann").await;
    let mut m: Vec<u64> = app.db.memberships(6).unwrap().iter().map(|m| m.0).collect();
    m.sort();
    let mut both = vec![lab, other];
    both.sort();
    assert_eq!(m, both);

    // Leaving one: access stays, the record follows.
    let ann = app.db.account(6).unwrap().unwrap();
    let token = |t: String| GhToken::lasting(&t);
    app.db
        .upsert_account(&ann, Some(&token(format!("member-of:{lab}"))))
        .unwrap();
    app.db.set_checked_ms(6, 0).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_some());
    let m: Vec<u64> = app.db.memberships(6).unwrap().iter().map(|m| m.0).collect();
    assert_eq!(m, [lab]);

    // Removing an organization that isn't its last one changes nothing.
    let removed = app
        .admin_request(Request::RemoveOrg {
            login: "Other".into(),
        })
        .await
        .unwrap();
    assert!(removed.contains("signed out 0"), "{removed}");
    assert!(app.db.session(&session).unwrap().is_some());

    // Its last one removed: signed out.
    app.admin_request(Request::AddOrg {
        login: "other".into(),
    })
    .await
    .unwrap();
    let removed = app
        .admin_request(Request::RemoveOrg {
            login: "lab".into(),
        })
        .await
        .unwrap();
    assert!(removed.contains("signed out 1"), "{removed}");
    assert!(app.db.session(&session).unwrap().is_none());

    // Leaving every one: signed out at the next check.
    let mut again = start_device(&public, "ann-laptop-2");
    let session = sign_in(&mut again, "6:ann").await;
    app.db.set_gh_token(6, &GhToken::lasting("gone")).unwrap();
    app.db.set_checked_ms(6, 0).unwrap();
    app.recheck_members(Duration::ZERO).await;
    assert!(app.db.session(&session).unwrap().is_none());
}

/// The directory lists an organization's members who signed in, to its
/// members, searched page by page; an owner's settings reach the members'
/// devices and are enforced (here: the directory for owners only).
#[tokio::test(flavor = "multi_thread")]
async fn the_directory_and_an_owners_settings() {
    use remotesync_coord::proto::OrgSettings;
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;

    // "ann" is an owner (see `server`), "bob" a member.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let orgs = |owner: bool| {
        move |m: &ServerMsg| match m {
            ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.id == lab && o.admin == owner) => {
                Some(orgs.clone())
            }
            _ => None,
        }
    };
    ann.wait(orgs(true)).await;
    bob.wait(orgs(false)).await;

    let search = |id: u64, query: &str| ClientMsg::Directory {
        id,
        org: lab,
        query: query.into(),
        page: 0,
    };
    let reply = |want: u64| {
        move |m: &ServerMsg| match m {
            ServerMsg::Directory {
                id,
                members,
                more,
                error,
            } if *id == want => Some((members.clone(), *more, error.clone())),
            _ => None,
        }
    };
    bob.client.send(search(1, ""));
    let (members, more, error) = bob.wait(reply(1)).await;
    assert_eq!(error, None);
    assert!(!more);
    let listed: Vec<(&str, bool)> = members
        .iter()
        .map(|m| (m.account.login.as_str(), m.admin))
        .collect();
    assert_eq!(listed, [("ann", true), ("bob", false)]);
    bob.client.send(search(2, "AN"));
    let (members, _, _) = bob.wait(reply(2)).await;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].account.login, "ann");

    // A member doesn't change the settings.
    let owners_only = OrgSettings {
        directory_for_admins: true,
        ..OrgSettings::default()
    };
    bob.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: owners_only.clone(),
    });
    let refused = bob
        .wait(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(refused.contains("requires the Admin role"), "{refused}");

    // An owner does: the members' devices hear, and the rule holds.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: owners_only,
    });
    bob.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.settings.directory_for_admins) => {
            Some(())
        }
        _ => None,
    })
    .await;
    bob.client.send(search(3, ""));
    let (members, _, error) = bob.wait(reply(3)).await;
    assert!(members.is_empty());
    assert!(
        error
            .unwrap_or_default()
            .contains("requires the Admin role")
    );
    ann.client.send(search(4, ""));
    let (members, _, error) = ann.wait(reply(4)).await;
    assert_eq!((members.len(), error), (2, None));
}

/// The organization in `[github] org` becomes a record when the server
/// starts (looked up on GitHub), so an existing server keeps limiting
/// sign-in to its members.
#[tokio::test(flavor = "multi_thread")]
async fn the_configured_organization_is_recorded() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let github = config::GitHub {
        client_id: "id".into(),
        client_secret_file: "unused".into(),
        org: Some("lab".into()),
    };
    let (running, _) = server_with(Db::memory().unwrap(), None, Some(github)).await;
    let app = &running.app;
    for _ in 0..50 {
        if !app.db.orgs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let orgs = app.db.orgs().unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].login, "lab");
    assert_ne!(orgs[0].id, 0, "looked up");
    assert_eq!(app.provider.orgs(), orgs, "and checked by its ID");
}
