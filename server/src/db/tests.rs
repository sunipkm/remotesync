//! Tests of the state on disk.

use super::*;
use remotesync_coord::proto::{Account, DeviceStatus, SERVICE_BASE};

use super::backup::utc_stamp;

fn dev<'a>(key: &'a str, name: &'a str) -> NewDevice<'a> {
    NewDevice {
        key,
        cert: "c",
        name,
        platform: "",
    }
}

fn acct(id: u64, login: &str) -> Account {
    Account {
        id,
        login: login.into(),
        ..Default::default()
    }
}

/// A display name set is shown instead of the GitHub name, and stays
/// when the person signs in again; cleared, the GitHub name returns.
#[test]
fn a_display_name_outlasts_sign_in() {
    let db = Db::memory().unwrap();
    let gh = Account {
        name: Some("Ann Lee".into()),
        ..acct(1, "ann")
    };
    db.upsert_account(&gh, None).unwrap();
    assert_eq!(
        db.account(1).unwrap().unwrap().name.as_deref(),
        Some("Ann Lee")
    );
    db.set_display_name(1, Some("Ann".into())).unwrap();
    db.upsert_account(&gh, None).unwrap();
    assert_eq!(db.account(1).unwrap().unwrap().name.as_deref(), Some("Ann"));
    assert_eq!(
        db.names(1).unwrap(),
        (Some("Ann".into()), Some("Ann Lee".into()))
    );
    db.set_display_name(1, None).unwrap();
    assert_eq!(
        db.account(1).unwrap().unwrap().name.as_deref(),
        Some("Ann Lee")
    );
}

#[test]
fn devices_join_on_sign_in_and_keys_bound_to_one_account() {
    let db = Db::memory().unwrap();
    db.upsert_account(&acct(1, "ann"), None).unwrap();
    db.upsert_account(&acct(2, "bob"), None).unwrap();
    let Registered::Ok(d) = db
        .register_device(1, &dev("k1", "a"), 4, None, false)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(d.status, DeviceStatus::Approved);
    let Registered::Ok(d) = db
        .register_device(1, &dev("k2", "b"), 4, None, false)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(d.status, DeviceStatus::Approved);
    assert!(matches!(
        db.register_device(2, &dev("k1", "x"), 4, None, false)
            .unwrap(),
        Registered::OtherAccount
    ));
    assert!(matches!(
        db.register_device(1, &dev("k3", "x"), 2, None, false)
            .unwrap(),
        Registered::TooManyDevices
    ));
    db.create_session("tok", "k2", 1).unwrap();
    assert!(db.relay_allowed("k2", "tok").unwrap());
    assert!(!db.relay_allowed("k1", "tok").unwrap());
    assert!(!db.relay_allowed("k2", "other").unwrap());
    db.remove_device("k2").unwrap();
    assert!(db.session("tok").unwrap().is_none());
}

/// A device registered before how it signed in was recorded is assumed
/// a user device (an early key gave the same role and no capabilities); the
/// administrator can record it as managed, which takes the account's
/// authority away from it.
#[test]
fn a_device_of_unrecorded_kind_can_be_recorded_as_managed() {
    let db = Db::memory().unwrap();
    db.upsert_account(&acct(1, "ann"), None).unwrap();
    db.register_device(1, &dev("k1", "probe"), 4, None, false)
        .unwrap();
    assert_eq!(db.device_kind("k1").unwrap(), "user");
    // As a record written before `user` existed.
    db.write(|w| {
        let mut t = w.open_table(DEVICES)?;
        let mut d = get::<DeviceRec>(&t, "k1")?.unwrap();
        d.user = None;
        put(&mut t, "k1", &d)
    })
    .unwrap();
    assert_eq!(db.device_kind("k1").unwrap(), "user (assumed)");
    assert!(db.device("k1").unwrap().unwrap().1.user);

    assert_eq!(
        db.set_device_user("k1", false).unwrap(),
        (1, "probe".to_string())
    );
    assert_eq!(db.device_kind("k1").unwrap(), "managed");
    assert!(!db.device("k1").unwrap().unwrap().1.user);
    assert!(db.set_device_user("nope", false).is_err());
}

#[test]
fn service_accounts_and_roles() {
    let db = Db::memory().unwrap();
    db.upsert_account(&acct(7, "lab"), None).unwrap();
    let s = db.create_service_account("nasd").unwrap();
    assert!(Account::is_service(s.id) && s.id == SERVICE_BASE);
    assert!(db.create_service_account("x").is_err(), "too short");
    assert!(db.create_service_account("NASD").is_err(), "name taken");
    assert!(db.create_service_account("bad name").is_err());
    let t = db.create_service_account("inst").unwrap();
    assert_eq!(t.id, SERVICE_BASE + 1);
    assert_eq!(db.account_by_login("nasd").unwrap().unwrap().id, s.id);
    assert_eq!(
        db.account_by_login(&s.id.to_string())
            .unwrap()
            .unwrap()
            .login,
        "nasd"
    );
    // No GitHub token: never re-checked against the organisation.
    assert!(db.accounts_to_check(i64::MAX, i64::MAX).unwrap().is_empty());
    // A GitHub user can share the name; then only the ID finds either.
    db.upsert_account(&acct(9, "inst"), None).unwrap();
    assert!(db.account_by_login("inst").is_err());
    assert_eq!(db.account_by_login("9").unwrap().unwrap().id, 9);

    // The key's role goes to the device, also when it signs in again.
    let r = |key: &str, role| match db
        .register_device(s.id, &dev(key, key), 10, role, false)
        .unwrap()
    {
        Registered::Ok(d) => d.role,
        _ => panic!("not registered"),
    };
    assert_eq!(r("i1", Some(KeyGives::role(Role::Sender))), Role::Sender);
    assert_eq!(r("i1", None), Role::Sender, "a browser sign-in keeps it");
    assert_eq!(r("i1", Some(KeyGives::role(Role::Both))), Role::Both);
    assert_eq!(r("i2", None), Role::Both);
}

#[test]
fn capabilities_are_signed_and_set() {
    let db = Db::memory().unwrap();
    let caps = Caps {
        receive: true,
        ssh_in: vec![9],
        tunnel: vec![(8080, 8080)],
        ..Caps::default()
    };
    db.register_device(
        1,
        &dev("c1", "sink"),
        4,
        Some(KeyGives::caps(caps.clone())),
        false,
    )
    .unwrap();
    db.register_device(1, &dev("a1", "laptop"), 4, None, false)
        .unwrap();
    let listed = |key: &str| db.device(key).unwrap().unwrap().1;
    // The key's capabilities, signed: they check against the server's
    // key, and the role follows them.
    let d = listed("c1");
    assert_eq!(d.role, Role::Receiver);
    let body = d.caps.unwrap().open(&db.caps_key()).unwrap();
    assert_eq!((body.device.as_str(), &body.caps), ("c1", &caps));
    // The app's device has none, and none can be set.
    assert!(listed("a1").caps.is_none());
    assert_eq!(db.set_caps("a1", caps.clone()).unwrap(), None);
    // Set: signed again, newer.
    let more = Caps { send: true, ..caps };
    assert_eq!(db.set_caps("c1", more.clone()).unwrap(), Some(1));
    let d = listed("c1");
    assert_eq!(d.role, Role::Both);
    let again = d.caps.unwrap().open(&db.caps_key()).unwrap();
    assert_eq!(again.caps, more);
    assert!(again.issued_ms >= body.issued_ms);
}

#[test]
fn a_new_capabilities_key_is_vouched_for_by_the_old() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.db");
    let old = {
        let db = Db::open(&path).unwrap();
        assert!(db.caps_handover().is_none());
        let old = db.caps_key();
        db.rotate_caps_key().unwrap();
        // Signs with the old one until restarted.
        assert_eq!(db.caps_key(), old);
        old
    };
    let db = Db::open(&path).unwrap();
    let new = db.caps_key();
    assert_ne!(new, old);
    assert!(db.caps_handover().unwrap().vouches(&old, &new));
}

#[test]
fn managed_device_names_are_unique_on_their_account() {
    let db = Db::memory().unwrap();
    let key = || Some(KeyGives::caps(Caps::preset(Role::Receiver)));
    let ok = |r: Registered| matches!(r, Registered::Ok(_));
    assert!(ok(db
        .register_device(1, &dev("m1", "lab-nas"), 10, key(), false)
        .unwrap()));
    // Another managed device, or one of the person's own: not that
    // name (compared as host labels).
    assert!(matches!(
        db.register_device(1, &dev("m2", "Lab NAS"), 10, key(), false)
            .unwrap(),
        Registered::NameTaken
    ));
    assert!(matches!(
        db.register_device(1, &dev("u1", "lab-nas"), 10, None, false)
            .unwrap(),
        Registered::NameTaken
    ));
    // The person's own devices may share one; another account may too.
    assert!(ok(db
        .register_device(1, &dev("u2", "laptop"), 10, None, false)
        .unwrap()));
    assert!(ok(db
        .register_device(1, &dev("u3", "laptop"), 10, None, false)
        .unwrap()));
    assert!(ok(db
        .register_device(2, &dev("o1", "lab-nas"), 10, key(), false)
        .unwrap()));
    // Renaming onto it: refused; elsewhere: fine.
    assert!(db.rename("u2", "LAB-nas").is_err());
    assert!(db.rename("u2", "desk").is_ok());
    assert!(db.rename("m1", "lab-nas").is_ok(), "its own name");
}

#[test]
fn collaborators_see_only_what_is_theirs() {
    use remotesync_coord::caps::{Accept, Entry, Gets, Who};
    let db = Db::memory().unwrap();
    let entry = |who| {
        Entry::new(
            who,
            Gets {
                receive: true,
                ..Gets::default()
            },
        )
    };
    let caps = Caps {
        receive: true,
        accept: Accept::Selection(vec![entry(Who::Person(2)), entry(Who::Person(3))]),
        ssh_in: vec![4],
        ..Caps::default()
    };
    db.register_device(1, &dev("c1", "sink"), 4, Some(KeyGives::caps(caps)), false)
        .unwrap();
    let d = db.device("c1").unwrap().unwrap().1;
    // Person 2: shown, with their entry only, signed for them.
    let theirs = db.for_person(d.clone(), 2).unwrap();
    let body = theirs.caps.unwrap().open(&db.caps_key()).unwrap();
    assert_eq!(body.account, 1);
    assert_eq!(
        body.caps.accept,
        Accept::Selection(vec![entry(Who::Person(2))])
    );
    assert!(body.caps.ssh_in.is_empty());
    // Person 4 (SSH only): shown. Person 5: not at all.
    assert!(db.for_person(d.clone(), 4).is_some());
    assert!(db.for_person(d, 5).is_none());
}

#[test]
fn blocks_drop_requests_and_bans_hold_by_id() {
    let db = Db::memory().unwrap();
    for (i, l) in [(1, "ann"), (2, "bob")] {
        db.upsert_account(&acct(i, l), None).unwrap();
    }
    db.invite(1, 2).unwrap();
    db.answer(2, 1, true).unwrap();
    // Blocking ends the collaboration; their requests go nowhere.
    db.block(2, 1).unwrap();
    assert!(!db.are_contacts(1, 2).unwrap());
    assert_eq!(db.blocked(2).unwrap()[0].login, "ann");
    db.invite(1, 2).unwrap();
    assert!(db.contacts(2).unwrap().1.is_empty(), "no request shows up");
    // Asking someone you blocked unblocks them.
    db.invite(2, 1).unwrap();
    assert!(db.blocked(2).unwrap().is_empty());
    assert_eq!(db.contacts(1).unwrap().1.len(), 1);
    db.block(2, 1).unwrap();
    db.unblock(2, 1).unwrap();
    assert!(db.blocked(2).unwrap().is_empty());
    // Deleting an account takes its blocks along.
    db.block(2, 1).unwrap();
    db.delete_account(2).unwrap();
    assert!(db.blocked(2).unwrap().is_empty());

    db.ban(1, "ann").unwrap();
    assert!(db.is_banned(1).unwrap() && !db.is_banned(2).unwrap());
    assert_eq!(db.bans().unwrap()[0].id, 1);
    assert!(db.unban(1).unwrap());
    assert!(!db.unban(1).unwrap(), "already lifted");
}

#[test]
fn admin_tags_show_and_cant_be_blocked() {
    let db = Db::memory().unwrap();
    for (i, l) in [(1, "ann"), (2, "bob")] {
        db.upsert_account(&acct(i, l), None).unwrap();
    }
    db.block(2, 1).unwrap();
    // Tagging lifts blocks against the admin, and refuses new ones.
    assert!(db.set_owner(1, true).unwrap().owner);
    assert!(db.blocked(2).unwrap().is_empty());
    let e = db.block(2, 1).unwrap_err().to_string();
    assert!(e.contains("cannot be blocked"), "{e}");
    assert_eq!(db.owners().unwrap()[0].login, "ann");
    assert!(db.account(1).unwrap().unwrap().owner);
    // Signing in again keeps the tag.
    db.upsert_account(&acct(1, "ann"), None).unwrap();
    assert!(db.account(1).unwrap().unwrap().owner);
    db.set_owner(1, false).unwrap();
    assert!(db.owners().unwrap().is_empty());
    db.block(2, 1).unwrap();
    assert!(db.set_owner(9, true).is_err(), "no such account");
    let svc = db.create_service_account("nasd").unwrap();
    let e = db.set_owner(svc.id, true).unwrap_err().to_string();
    assert!(e.contains("service account"), "{e}");
    assert!(db.set_owner(svc.id, false).is_ok(), "untagging is harmless");
}

#[test]
fn conversations_through_an_organization_last_while_it_is_shared() {
    use crate::auth::{Membership, OrgCheck};
    let db = Db::memory().unwrap();
    for (i, l) in [(1, "ann"), (2, "bob"), (3, "cy"), (4, "dee")] {
        db.upsert_account(&acct(i, l), None).unwrap();
    }
    let member = |org| OrgCheck {
        org,
        membership: Membership::Member,
        owner: false,
    };
    let gone = |org| OrgCheck {
        org,
        membership: Membership::NotMember("left".into()),
        owner: false,
    };
    for a in 1..=4 {
        db.set_memberships(a, &[member(10), member(20)]).unwrap();
    }
    assert!(db.converse(1, 2, 10).unwrap());
    assert!(db.converse(1, 3, 10).unwrap());
    assert!(db.are_contacts(1, 2).unwrap() && db.are_contacts(1, 3).unwrap());
    // Dee blocked Ann: nothing happens.
    db.block(4, 1).unwrap();
    assert!(!db.converse(1, 4, 10).unwrap());
    assert!(!db.are_contacts(1, 4).unwrap());
    // Cy invites Ann too: the collaboration outlasts the organization.
    db.invite(3, 1).unwrap();
    // Ann leaves 10: still sharing 20 with both.
    db.set_memberships(1, &[gone(10), member(20)]).unwrap();
    assert!(db.prune_org_contacts(1).unwrap().is_empty());
    assert!(db.are_contacts(1, 2).unwrap());
    // And 20: Bob's conversation ends, Cy's stays.
    db.set_memberships(1, &[gone(10), gone(20)]).unwrap();
    assert_eq!(db.prune_org_contacts(1).unwrap(), [2]);
    assert!(!db.are_contacts(1, 2).unwrap());
    assert!(db.are_contacts(1, 3).unwrap());
}

#[test]
fn contacts_need_both_sides() {
    let db = Db::memory().unwrap();
    for (i, l) in [(1, "ann"), (2, "bob"), (3, "cy")] {
        db.upsert_account(&acct(i, l), None).unwrap();
    }
    db.invite(1, 2).unwrap();
    assert!(!db.are_contacts(1, 2).unwrap());
    // Only the invitee can accept.
    assert!(!db.answer(1, 2, true).unwrap());
    assert!(db.answer(2, 1, true).unwrap());
    assert!(db.are_contacts(2, 1).unwrap());
    // Crossing invitations accept each other.
    db.invite(1, 3).unwrap();
    db.invite(3, 1).unwrap();
    assert!(db.are_contacts(1, 3).unwrap());
    let (acc, inc, out) = db.contacts(1).unwrap();
    assert_eq!(acc.len(), 2);
    assert!(inc.is_empty() && out.is_empty());
    db.remove_contact(3, 1).unwrap();
    assert!(!db.are_contacts(1, 3).unwrap());
}

#[test]
fn accounts_keys_and_deleting_cascades() {
    let db = Db::memory().unwrap();
    use crate::auth::GhToken;
    let expiring = GhToken {
        access: "gho_1".into(),
        refresh: Some("ghr_1".into()),
        expires_ms: Some(123),
    };
    db.upsert_account(&acct(1, "Ann"), Some(&expiring)).unwrap();
    db.upsert_account(&acct(2, "bob"), None).unwrap();
    // Logins match regardless of case; a token isn't lost on update.
    assert_eq!(db.account_by_login("ann").unwrap().unwrap().id, 1);
    db.upsert_account(&acct(1, "Ann"), None).unwrap();
    let due = |db: &Db| {
        db.accounts_to_check(i64::MAX, i64::MAX)
            .unwrap()
            .into_iter()
            .map(|d| (d.id, d.token))
            .collect::<Vec<_>>()
    };
    assert_eq!(due(&db), [(1, expiring.clone())]);
    // A renewal replaces all of it; a lasting token has no refresh.
    db.set_gh_token(1, &GhToken::lasting("gho_2")).unwrap();
    assert_eq!(due(&db), [(1, GhToken::lasting("gho_2"))]);
    // Tried just now: not due again until the retry time.
    db.mark_tried(1).unwrap();
    assert!(
        db.accounts_to_check(i64::MAX, now_ms() - 1000)
            .unwrap()
            .is_empty()
    );
    assert_eq!(due(&db).len(), 1);
    db.register_device(1, &dev("k1", "a"), 4, None, false)
        .unwrap();
    db.create_session("tok", "k1", 1).unwrap();
    let h = remotesync_coord::keys::hash;
    db.create_key(
        "1d1d1d1d",
        1,
        "lab-nas01",
        &h("sec"),
        now_ms() + 60_000,
        KeyGives::role(Role::Sender),
    )
    .unwrap();
    assert_eq!(db.use_key("rsk_1d1d1d1d_wrong").unwrap(), None);
    assert_eq!(
        db.use_key("rsk_1d1d1d1d_sec").unwrap(),
        Some((1, KeyGives::role(Role::Sender)))
    );
    // One device: the key is spent.
    assert_eq!(db.use_key("rsk_1d1d1d1d_sec").unwrap(), None, "single use");
    assert!(db.keys(1).unwrap().is_empty());
    // Names are unique per account, ignoring case; IDs are unique.
    db.create_key(
        "2d2d2d2d",
        1,
        "Lab-Box",
        &h("s2"),
        0,
        KeyGives::role(Role::Both),
    )
    .unwrap();
    assert!(
        db.create_key(
            "3d3d3d3d",
            1,
            "lab-box",
            &h("s3"),
            0,
            KeyGives::role(Role::Both)
        )
        .is_err()
    );
    assert!(
        db.create_key(
            "2d2d2d2d",
            1,
            "other-box",
            &h("s3"),
            0,
            KeyGives::role(Role::Both)
        )
        .is_err()
    );
    db.create_key(
        "4d4d4d4d",
        2,
        "lab-box",
        &h("s4"),
        0,
        KeyGives::role(Role::Both),
    )
    .expect("another account may use the name");
    // No expiry (0): listed, good once.
    assert!(
        db.keys(1)
            .unwrap()
            .iter()
            .any(|k| k.id == "2d2d2d2d" && k.expires_ms == 0)
    );
    assert_eq!(
        db.use_key("rsk_2d2d2d2d_s2").unwrap(),
        Some((1, KeyGives::role(Role::Both)))
    );
    // An expired key is refused and dropped; its name is free again.
    db.create_key(
        "5d5d5d5d",
        1,
        "old-box",
        &h("s5"),
        now_ms() - 1,
        KeyGives::role(Role::Both),
    )
    .unwrap();
    assert_eq!(db.use_key("rsk_5d5d5d5d_s5").unwrap(), None);
    assert!(!db.keys(1).unwrap().iter().any(|k| k.id == "5d5d5d5d"));
    db.create_key(
        "6d6d6d6d",
        1,
        "old-box",
        &h("s6"),
        0,
        KeyGives::role(Role::Both),
    )
    .unwrap();
    db.invite(1, 2).unwrap();
    assert_eq!(db.accounts().unwrap()[0].1, 1, "Ann has one device");
    db.delete_account(1).unwrap();
    assert!(db.account(1).unwrap().is_none());
    assert!(db.device("k1").unwrap().is_none());
    assert!(db.session("tok").unwrap().is_none());
    assert!(db.contacts(2).unwrap().1.is_empty());
}

#[test]
fn one_process_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.db");
    let db = Db::open(&path).unwrap();
    db.upsert_account(&acct(1, "ann"), None).unwrap();
    let err = Db::open(&path).err().expect("second open refused");
    assert!(format!("{err:#}").contains("in use"), "{err:#}");
    drop(db);
    assert!(
        Db::open(&path).unwrap().account(1).unwrap().is_some(),
        "kept"
    );
}

#[test]
fn dropped_stats_hours_add_up_into_earlier() {
    use crate::stats::Hour;
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("server.db")).unwrap();
    for (hour, n) in [(10, 1), (11, 2), (12, 4)] {
        let h = Hour {
            hour,
            connections: n,
            peak_devices: n as u32,
            ..Default::default()
        };
        db.put_stats_hour(&h).unwrap();
    }
    db.drop_stats_before(12).unwrap();
    db.drop_stats_before(12).unwrap();
    let kept = db.stats_hours().unwrap();
    assert_eq!(kept.iter().map(|h| h.hour).collect::<Vec<_>>(), [12]);
    let e = db.stats_earlier().unwrap();
    assert_eq!((e.connections, e.peak_devices), (3, 2));
}

#[test]
fn backup_is_a_consistent_openable_copy_and_prunes() {
    assert_eq!(utc_stamp(0), "19700101-000000");
    assert_eq!(utc_stamp(1_797_098_400_000), "20261212-180000");
    assert_eq!(utc_stamp(951_782_400_000), "20000229-000000");

    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("server.db")).unwrap();
    let a = Account {
        id: 7,
        login: "ann".into(),
        ..Default::default()
    };
    db.upsert_account(&a, Some(&crate::auth::GhToken::lasting("ghtoken")))
        .unwrap();
    let backups = backups_dir(&dir.path().join("server.db"));
    let b = db.backup_into(&backups, Some(2)).unwrap();
    // The account, and the key capabilities are signed with.
    assert_eq!(b.records, 2);
    assert!(b.path.starts_with(&backups));
    // A later change isn't in the backup; the backup opens as a database.
    db.delete_account(7).unwrap();
    let copy = Db::open(&b.path).unwrap();
    assert_eq!(copy.account(7).unwrap().unwrap().login, "ann");
    drop(copy);
    // Older backups beyond `keep` go; stray files stay.
    for n in [
        "server-20000101-000000.redb",
        "server-20010101-000000.redb",
        "notes.txt",
    ] {
        std::fs::write(backups.join(n), b"x").unwrap();
    }
    let b2 = Db::open(&dir.path().join("other.db"))
        .unwrap()
        .backup_into(&backups, Some(2))
        .unwrap();
    assert_eq!(b2.pruned, 2);
    let mut left: Vec<_> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left.len(), 3, "{left:?}");
    assert_eq!(left[0], "notes.txt");
}
