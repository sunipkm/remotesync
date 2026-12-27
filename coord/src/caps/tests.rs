//! Tests of capabilities.

use super::*;

fn key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
}

#[test]
fn signed_capabilities_check_and_refuse_edits() {
    use ed25519_dalek::Signer;
    let k = key();
    let body = Body {
        device: "ab".into(),
        account: 1,
        caps: Caps {
            receive: true,
            tunnel: vec![(8080, 8080)],
            ssh_in: vec![9],
            ..Caps::default()
        },
        issued_ms: 1,
    };
    let s = Signed::new(&body, |m| k.sign(m).to_bytes());
    let public = k.verifying_key().to_bytes();
    assert_eq!(s.open(&public).unwrap(), body);
    // Edited: refused.
    let mut edited = s.clone();
    edited.body = edited.body.replace("8080", "22");
    assert!(edited.open(&public).is_err());
    // Another server's key: refused.
    assert!(s.open(&[9; 32]).is_err());
}

#[test]
fn a_new_key_is_followed_only_with_the_old_ones_word() {
    use ed25519_dalek::Signer;
    let old = key();
    let new = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
    let (o, n) = (
        old.verifying_key().to_bytes(),
        new.verifying_key().to_bytes(),
    );
    let h = Handover::new(o, &n, |m| old.sign(m).to_bytes());
    assert!(h.vouches(&o, &n));
    // Not for another key, nor from a device that kept another.
    assert!(!h.vouches(&o, &[3; 32]));
    assert!(!h.vouches(&n, &n));
    // Signed by the new key itself: no.
    let forged = Handover::new(o, &n, |m| new.sign(m).to_bytes());
    assert!(!forged.vouches(&o, &n));
}

#[test]
fn a_chain_of_new_keys_is_followed_from_any_kept_key() {
    use ed25519_dalek::Signer;
    let k: Vec<_> = (1..=3u8)
        .map(|i| ed25519_dalek::SigningKey::from_bytes(&[i; 32]))
        .collect();
    let p: Vec<[u8; 32]> = k.iter().map(|k| k.verifying_key().to_bytes()).collect();
    let chain = vec![
        Handover::new(p[0], &p[1], |m| k[0].sign(m).to_bytes()),
        Handover::new(p[1], &p[2], |m| k[1].sign(m).to_bytes()),
    ];
    // Kept the current key, or an older one: followed to the current.
    assert_eq!(follow(&p[2], &p[2], &chain), Some(p[2]));
    assert_eq!(follow(&p[1], &p[2], &chain), Some(p[2]));
    assert_eq!(follow(&p[0], &p[2], &chain), Some(p[2]));
    // A key the chain doesn't start from, or a current key it doesn't
    // reach: nothing vouches.
    assert_eq!(follow(&[9; 32], &p[2], &chain), None);
    assert_eq!(follow(&p[0], &[9; 32], &chain), None);
    // A broken link: refused.
    let mut broken = chain.clone();
    broken[1] = Handover::new(p[1], &p[2], |m| k[2].sign(m).to_bytes());
    assert_eq!(follow(&p[0], &p[2], &broken), None);
    assert_eq!(follow(&p[0], &p[2], &[]), None);
}

#[test]
fn roles_and_presets() {
    for r in [Role::Both, Role::Sender, Role::Receiver] {
        assert_eq!(Caps::preset(r).role(), r);
    }
    assert!(Caps::preset(Role::Both).browse);
    assert!(!Caps::preset(Role::Receiver).browse);
    assert!(covers(&[(22, 22), (8000, 8100)], 8050));
    assert!(!covers(&[(22, 22), (8000, 8100)], 8101));
    assert!(Caps::default().is_empty());
    assert_eq!(serde_json::to_string(&Caps::default()).unwrap(), "{}");
}

const SPONSOR: u64 = 1;
const ALICE: u64 = 2;

fn app(account: u64) -> Caller<'static> {
    Caller {
        id: "app",
        account,
        user: true,
    }
}

fn cli<'a>(id: &'a str, account: u64) -> Caller<'a> {
    Caller {
        id,
        account,
        user: false,
    }
}

#[test]
fn accept_any_is_the_sponsors_app_devices() {
    let caps = Caps {
        receive: true,
        tunnel: vec![(8080, 8080)],
        ..Caps::default()
    };
    let g = caps.granted(SPONSOR, app(SPONSOR)).unwrap();
    // Everything the device has, no more.
    assert!(g.receive && !g.send && !g.browse);
    assert_eq!(g.tunnel, vec![(8080, 8080)]);
    // Not collaborators, nor managed devices (the sponsor's too).
    assert!(caps.granted(SPONSOR, app(ALICE)).is_none());
    assert!(caps.granted(SPONSOR, cli("box", SPONSOR)).is_none());
}

#[test]
fn fields_of_a_later_version_are_kept() {
    let text = r#"{"receive":true,"radio":{"band":"L1"},"accept":{"selection":[{"who":{"person":2},"gets":{"receive":true,"radio":true},"note":"x"}]}}"#;
    let caps: Caps = serde_json::from_str(text).unwrap();
    assert_eq!(
        caps.unknown(),
        ["radio", "accept[0].note", "accept[0].gets.radio"]
    );
    // Saved again, as by an app that doesn't know them: all kept.
    let again: serde_json::Value = serde_json::to_value(&caps).unwrap();
    assert_eq!(
        again,
        serde_json::from_str::<serde_json::Value>(text).unwrap()
    );
    // Not something a caller is given.
    let caller = Caller {
        id: "x",
        account: 2,
        user: true,
    };
    assert!(caps.granted(1, caller).unwrap().extra.is_empty());
    assert!(
        !Caps {
            extra: caps.extra.clone(),
            ..Caps::default()
        }
        .is_empty()
    );
}

#[test]
fn a_selection_gives_each_entry_its_part() {
    let entry = Entry::new;
    let mut caps = Caps {
        receive: true,
        send: true,
        browse: true,
        tunnel: vec![(8000, 8100)],
        ssh_out: Devices::Any,
        accept: Accept::Selection(vec![
            entry(
                Who::Person(ALICE),
                Gets {
                    browse: true,
                    tunnel: vec![(8090, 9000)],
                    ..Gets::default()
                },
            ),
            entry(
                Who::Device("inst".into()),
                Gets {
                    receive: true,
                    tunnel: vec![(8050, 9000)],
                    ..Gets::default()
                },
            ),
        ]),
        ..Caps::default()
    };
    // Alice: her part. The sponsor isn't listed: nothing.
    let g = caps.granted(SPONSOR, app(ALICE)).unwrap();
    assert!(g.browse && !g.receive);
    assert!(caps.granted(SPONSOR, app(SPONSOR)).is_none());
    // The sponsor's managed device: its part, within the device's.
    let g = caps.granted(SPONSOR, cli("inst", SPONSOR)).unwrap();
    assert!(g.receive && !g.send);
    assert_eq!(g.tunnel, vec![(8050, 8100)]);
    // The same ID on another account's managed device: no.
    assert!(caps.granted(SPONSOR, cli("inst", ALICE)).is_none());
    // Alice is sent only her part: her entry, the device cut to it, and
    // SSH Out to her devices only.
    assert!(caps.mentions(ALICE) && !caps.mentions(3));
    let hers = caps.for_person(ALICE, &["hers".into()]);
    assert!(hers.browse && !hers.receive && !hers.send);
    assert_eq!(hers.tunnel, vec![(8090, 8100)]);
    assert_eq!(hers.ssh_out, Devices::Only(vec!["hers".into()]));
    assert!(matches!(&hers.accept, Accept::Selection(es) if es.len() == 1));
    // An entry that gives a collaborator nothing: not even a hello,
    // nor shown the device. The sponsor's own: a hello.
    caps.accept = Accept::Selection(vec![
        entry(Who::Person(ALICE), Gets::default()),
        entry(Who::Person(SPONSOR), Gets::default()),
    ]);
    assert!(caps.granted(SPONSOR, app(ALICE)).is_none());
    assert!(!caps.mentions(ALICE));
    assert_eq!(caps.granted(SPONSOR, app(SPONSOR)), Some(Gets::default()));
}

#[test]
fn names_match_and_intersect() {
    let only = |ns: &[&str]| Names::Only(ns.iter().map(|n| n.to_string()).collect());
    assert!(only(&["gps/"]).covers("gps/fix") && !only(&["gps/"]).includes("gps/fix"));
    assert!(!Names::None.covers("x") && Names::Any.covers("x"));
    // By prefix: the narrower of each pair.
    assert_eq!(
        only(&["gps/"]).intersect(&only(&["gps/fix", "temp/"]), true),
        only(&["gps/fix"])
    );
    assert_eq!(
        only(&["gps/fix"]).intersect(&only(&["gps/"]), true),
        only(&["gps/fix"])
    );
    assert_eq!(Names::Any.intersect(&only(&["a"]), true), only(&["a"]));
    assert_eq!(only(&["a"]).intersect(&only(&["b"]), false), Names::None);
    // Whole names: no prefixes.
    assert_eq!(
        only(&["nasd"]).intersect(&only(&["nasd-link"]), false),
        Names::None
    );
    assert!(only(&[""]).check().is_err() && only(&["a b"]).check().is_err());
}

#[test]
fn new_capabilities_are_granted_within_the_devices() {
    let caps = Caps {
        stream_in: true,
        topics: Names::Only(vec!["gps/".into()]),
        manage: true,
        accept: Accept::Selection(vec![Entry {
            who: Who::Device("inst".into()),
            gets: Gets {
                stream_in: true,
                services: Names::Any,
                topics: Names::Any,
                commands: Names::Any,
                ..Gets::default()
            },
            extra: Extra::new(),
        }]),
        ..Caps::default()
    };
    let g = caps.granted(SPONSOR, cli("inst", SPONSOR)).unwrap();
    assert!(g.stream_in);
    assert_eq!(g.topics, Names::Only(vec!["gps/".into()]));
    // The device has no services or commands: none given.
    assert_eq!(g.services, Names::None);
    assert_eq!(g.commands, Names::None);
    // Accept Any: the sponsor's user devices get all the device has.
    let any = Caps {
        accept: Accept::Any,
        ..caps.clone()
    };
    let g = any.granted(SPONSOR, app(SPONSOR)).unwrap();
    assert!(g.stream_in && g.topics == Names::Only(vec!["gps/".into()]));
    // Manage is never shown to a collaborator.
    assert!(!caps.for_person(ALICE, &[]).manage);
    // Older devices: the new fields are left out when unset.
    assert_eq!(serde_json::to_string(&Gets::default()).unwrap(), "{}");
}

#[test]
fn ssh_is_the_sponsor_and_picked_collaborators_whatever_accept_says() {
    let caps = Caps {
        accept: Accept::Selection(vec![]),
        ssh_in: vec![ALICE],
        ..Caps::default()
    };
    assert!(caps.ssh_allowed(SPONSOR, app(SPONSOR)));
    assert!(caps.ssh_allowed(SPONSOR, cli("box", SPONSOR)));
    assert!(caps.ssh_allowed(SPONSOR, app(ALICE)));
    // Their user devices only.
    assert!(!caps.ssh_allowed(SPONSOR, cli("hers", ALICE)));
    assert!(!caps.ssh_allowed(SPONSOR, app(3)));
    // A device that can't tell its sponsor: no one.
    assert!(!caps.ssh_allowed(0, app(0)));
}

#[test]
fn the_sponsor_controls_the_screen_and_others_get_what_accept_gives() {
    let sponsor = Caller {
        id: "s",
        account: 1,
        user: true,
    };
    let friend = Caller {
        id: "f",
        account: 2,
        user: true,
    };
    let managed = Caller {
        id: "m",
        account: 1,
        user: false,
    };
    // No capability at all: the sponsor's user devices still control.
    let none = Caps::default();
    assert_eq!(none.desktop_for(1, sponsor), Desktop::Control);
    assert_eq!(none.desktop_for(1, friend), Desktop::None);
    assert_eq!(none.desktop_for(1, managed), Desktop::None);
    // A device that doesn't know its sponsor: no one.
    assert_eq!(none.desktop_for(0, sponsor), Desktop::None);
    // A collaborator given Control, on a device that allows View only.
    let view = Caps {
        desktop: Desktop::View,
        accept: Accept::Selection(vec![Entry::new(
            Who::Person(2),
            Gets {
                desktop: Desktop::Control,
                ..Gets::default()
            },
        )]),
        ..Caps::default()
    };
    assert_eq!(view.desktop_for(1, friend), Desktop::View);
    assert_eq!(view.desktop_for(1, sponsor), Desktop::Control);
    // What the collaborator may know of it.
    assert_eq!(view.for_person(2, &[]).desktop, Desktop::View);
    // Written only when set, and read back.
    let json = serde_json::to_string(&view).unwrap();
    assert!(json.contains("\"desktop\":\"view\""));
    assert_eq!(serde_json::from_str::<Caps>(&json).unwrap(), view);
    assert!(!serde_json::to_string(&none).unwrap().contains("desktop"));
}
