use serde::Serialize;

use super::choice::*;
use super::edit::*;
use super::swap::*;
use super::*;

fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn place(device: &str, x: i32, y: i32, displays: Vec<Rect>) -> Place {
    Place {
        device: device.into(),
        x,
        y,
        displays,
    }
}

fn screen(device: &str) -> Screen {
    Screen {
        device: device.into(),
        x: 0,
        y: 0,
        displays: default_displays(),
    }
}

fn desk(id: &str, used: u64, devices: &[&str]) -> Desk {
    Desk {
        id: id.into(),
        version: 1,
        by: "x".into(),
        left: vec![],
        used,
        screens: devices.iter().map(|d| screen(d)).collect(),
        name: String::new(),
        chosen: 0,
        deleted: false,
    }
}

#[test]
fn each_device_sees_the_others_around_it() {
    // Sent by linux: the mac to its left, lower down; a third device
    // above it.
    let layout = Layout {
        desk: "home".into(),
        version: 5,
        by: "linux".into(),
        from: "linux".into(),
        left: vec![],
        places: vec![
            place("linux", 0, 0, vec![r(0, 0, 3440, 1440)]),
            place("mac", -1800, 271, vec![r(0, 0, 1800, 1169)]),
            place("pi", 0, -1080, vec![]),
        ],
        name: String::new(),
        chosen: 0,
    };
    let known = [Screen {
        device: "pi".into(),
        x: 7,
        y: 7,
        displays: vec![r(0, 0, 1920, 1080)],
    }];
    let v = view(&layout, "mac", &known, |_| true).unwrap();
    assert_eq!(v.len(), 2);
    // Linux to the mac's right, 271 higher; its monitors from itself.
    assert_eq!(
        (v[0].device.as_str(), v[0].x, v[0].y),
        ("linux", 1800, -271)
    );
    assert_eq!(v[0].displays, vec![r(0, 0, 3440, 1440)]);
    // The third as known here (its own word), placed by the layout.
    assert_eq!((v[1].device.as_str(), v[1].x, v[1].y), ("pi", 1800, -1351));
    assert_eq!(v[1].displays, vec![r(0, 0, 1920, 1080)]);
    // Not an own device here: left out.
    assert_eq!(view(&layout, "mac", &[], |d| d != "pi").unwrap().len(), 1);
    // Not in it, or taken out of it: not this device's desk.
    assert!(view(&layout, "elsewhere", &[], |_| true).is_none());
    let mut out = layout.clone();
    out.left.push("mac".into());
    assert!(view(&out, "mac", &[], |_| true).is_none());
}

#[test]
fn the_latest_change_wins_everywhere() {
    assert!(newer((2, "a"), (1, "z")));
    assert!(!newer((1, "z"), (2, "a")));
    // The same moment: the device that sorts later, on both sides.
    assert!(newer((2, "b"), (2, "a")));
    assert!(!newer((2, "a"), (2, "b")));
    assert!(!newer((2, "a"), (2, "a")));
    // Never changed loses to anything.
    assert!(newer((1, "a"), (0, "")));
}

#[test]
fn the_desk_in_reach_is_used() {
    let desks = [
        desk("home", 10, &["home-pc"]),
        desk("work", 5, &["work-pc", "work-laptop"]),
    ];
    let now = 1_000_000_000;
    // At work.
    let at_work = |d: &str| d.starts_with("work");
    assert_eq!(
        pick_desk(&desks, at_work, Some("home"), now).as_deref(),
        Some("work")
    );
    // At home.
    let at_home = |d: &str| d == "home-pc";
    assert_eq!(
        pick_desk(&desks, at_home, None, now).as_deref(),
        Some("home")
    );
    // Both in reach (a VPN): the one with more devices there.
    assert_eq!(
        pick_desk(&desks, |_| true, None, now).as_deref(),
        Some("work")
    );
    // Nowhere: nothing, unless just arranged.
    assert_eq!(pick_desk(&desks, |_| false, Some("home"), now), None);
    assert_eq!(
        pick_desk(&desks, |_| false, Some("home"), 10 + 1000).as_deref(),
        Some("home")
    );
}

#[test]
fn after_disconnecting_only_another_desk_is_used() {
    // The laptop, disconnected at home with the PC asleep; the tablet
    // goes everywhere with it.
    let desks = [
        desk("home", 10, &["home-pc", "tablet"]),
        desk("home-2", 20, &["home-pc"]),
        desk("work", 5, &["work-pc", "tablet"]),
    ];
    let left = ["home-pc".to_string(), "tablet".to_string()];
    let ids = |here: &[&str], current: Option<&str>| -> Vec<String> {
        desks_elsewhere(&desks, &left, |d| here.contains(&d), current)
            .into_iter()
            .map(|d| d.id)
            .collect()
    };
    // Still at home, or the PC woke up: no desk.
    assert!(ids(&["tablet"], None).is_empty());
    assert!(ids(&["home-pc", "tablet"], None).is_empty());
    // At work: that desk, and not home, which the tablet is in too.
    assert_eq!(ids(&["work-pc", "tablet"], None), ["work"]);
    // In use there, it stays while its PC is out of reach.
    assert_eq!(ids(&["tablet"], Some("work")), ["work"]);
}

#[test]
fn placing_starts_a_desk_only_where_there_is_none() {
    let mut km = KeyboardMouse {
        desks: vec![desk("home", 10, &["home-pc"])],
        ..Default::default()
    };
    // In use: that one.
    assert_eq!(
        desk_for(&mut km, Some("home"), "work-pc", true, "mac").as_deref(),
        Some("home")
    );
    // None in use: the device's own desk.
    assert_eq!(
        desk_for(&mut km, None, "home-pc", true, "mac").as_deref(),
        Some("home")
    );
    // None in use, a device in no desk: a new desk.
    let new = desk_for(&mut km, None, "work-pc", true, "mac").unwrap();
    assert_ne!(new, "home");
    assert_eq!(km.desks.len(), 2);
    // Taking out what's in no desk: nothing to change.
    let mut km = KeyboardMouse::default();
    assert_eq!(desk_for(&mut km, None, "x", false, "mac"), None);
    assert!(km.desks.is_empty());
}

#[test]
fn the_same_devices_make_one_desk() {
    // Each device turned its old arrangement into a desk of its own.
    let mut a = desk("linux-1", 50, &["mac"]);
    a.version = 3;
    let mut b = desk("mac-1", 60, &["mac"]);
    b.version = 0;
    let other = desk("work", 1, &["work-pc"]);
    let mut desks = vec![a.clone(), b.clone(), other.clone()];
    assert!(merge_duplicates(&mut desks, "linux"));
    let ids: Vec<&str> = desks.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(
        ids,
        ["linux-1", "work"],
        "the newer stays, others untouched"
    );
    // The same choice from the other order.
    let mut desks = vec![b, a];
    merge_duplicates(&mut desks, "linux");
    assert_eq!(desks.len(), 1);
    assert_eq!(desks[0].id, "linux-1");
    assert!(!merge_duplicates(&mut vec![other], "linux"));
}

#[test]
fn the_desk_chosen_last_is_used_where_its_devices_are() {
    // Two profiles of the same devices at home, and one at work.
    let mut left = desk("left", 10, &["laptop", "mac"]);
    left.name = "Laptop Left".into();
    left.chosen = 100;
    let mut right = desk("right", 20, &["laptop", "mac"]);
    right.name = "Laptop Right".into();
    right.chosen = 200;
    let mut work = desk("work", 30, &["work-pc"]);
    work.chosen = 300;
    let desks = [left.clone(), right.clone(), work.clone()];
    let now = 1_000_000_000;
    let at_home = |d: &str| d == "laptop" || d == "mac";
    // At home, the one chosen last (not the work desk, chosen later
    // but out of reach).
    assert_eq!(
        pick_desk(&desks, at_home, None, now).as_deref(),
        Some("right")
    );
    // Chosen again: the other.
    left.chosen = 400;
    let desks = [left, right, work];
    assert_eq!(
        pick_desk(&desks, at_home, None, now).as_deref(),
        Some("left")
    );
    // A choice wins over a desk with more devices in reach.
    let mut small = desk("small", 1, &["mac"]);
    small.chosen = 5;
    let big = desk("big", 50, &["mac", "laptop"]);
    assert_eq!(
        pick_desk(&[small, big], at_home, None, now).as_deref(),
        Some("small")
    );
}

#[test]
fn a_complete_desk_wins_over_one_with_a_device_missing() {
    // Left, middle and right; the middle one away. A profile of left
    // and right, side by side, takes over, even chosen earlier.
    let mut three = desk("three", 10, &["middle", "right"]);
    three.chosen = 200;
    let mut two = desk("two", 5, &["right"]);
    two.chosen = 100;
    let now = 1_000_000_000;
    let no_middle = |d: &str| d == "right";
    let desks = [three.clone(), two.clone()];
    assert_eq!(
        pick_desk(&desks, no_middle, None, now).as_deref(),
        Some("two")
    );
    // All here: both complete, the one chosen last.
    assert_eq!(
        pick_desk(&desks, |_| true, None, now).as_deref(),
        Some("three")
    );
    // No complete desk: the incomplete one still serves (the right one
    // away, left and middle still touch).
    let no_right = |d: &str| d == "middle";
    assert_eq!(
        pick_desk(&[three], no_right, None, now).as_deref(),
        Some("three")
    );
}

#[test]
fn named_desks_of_the_same_devices_stay_apart() {
    let mut a = desk("a", 1, &["mac"]);
    a.name = "Left".into();
    let mut b = desk("b", 2, &["mac"]);
    b.name = "Right".into();
    b.version = 9;
    let c = desk("c", 3, &["mac"]);
    let mut desks = vec![a, b, c];
    assert!(
        !merge_duplicates(&mut desks, "linux"),
        "an unnamed one and named ones: kept"
    );
    assert_eq!(desks.len(), 3);
}

#[test]
fn desk_names() {
    let mut home = desk("home", 1, &["mac"]);
    home.name = "Home".into();
    let mut gone = desk("gone", 1, &[]);
    gone.name = "Old".into();
    gone.deleted = true;
    let mut empty = desk("new", 1, &[]);
    empty.name = "Fresh".into();
    let desks = [home, gone, empty];
    assert_eq!(desk_name(&desks, "  Office  ", None).unwrap(), "Office");
    assert!(desk_name(&desks, "   ", None).is_err());
    assert!(desk_name(&desks, &"x".repeat(41), None).is_err());
    assert!(
        desk_name(&desks, "home", None).is_err(),
        "taken, in any case"
    );
    assert!(
        desk_name(&desks, "HOME", Some("home")).is_ok(),
        "its own name"
    );
    assert!(
        desk_name(&desks, "Old", None).is_ok(),
        "a deleted desk's name is free"
    );
    assert!(
        desk_name(&desks, "fresh", None).is_err(),
        "a new, empty desk's name is taken"
    );
}

#[test]
fn devices_from_before_names_read_and_send_the_old_layout() {
    let l = Layout {
        desk: "d".into(),
        version: 7,
        by: "mac".into(),
        from: "mac".into(),
        left: vec!["pi".into()],
        places: vec![place("mac", 0, 0, vec![r(0, 0, 1800, 1169)])],
        name: "Home".into(),
        chosen: 42,
    };
    // What a device from before names sends: the same fields, in the
    // same order, without names.
    #[derive(Serialize)]
    struct Old<'a> {
        desk: &'a str,
        version: u64,
        by: &'a str,
        from: &'a str,
        left: Vec<&'a str>,
        places: Vec<Place>,
    }
    let old = postcard::to_stdvec(&vec![Old {
        desk: "d",
        version: 7,
        by: "mac",
        from: "mac",
        left: vec!["pi"],
        places: l.places.clone(),
    }])
    .unwrap();
    let v2: Vec<Layout2> = postcard::from_bytes(&old).unwrap();
    assert_eq!(v2, vec![Layout2::from(l.clone())]);
    assert_eq!(
        postcard::to_stdvec(&v2).unwrap(),
        old,
        "sent as it reads them"
    );
    let back = Layout::from(v2[0].clone());
    assert_eq!((back.name.as_str(), back.chosen), ("", 0));
    // Names and choices go over the new service.
    let v3: Vec<Layout> =
        postcard::from_bytes(&postcard::to_stdvec(&vec![l.clone()]).unwrap()).unwrap();
    assert_eq!(v3, vec![l]);
}

#[test]
fn an_arrangement_from_before_desks_becomes_one() {
    let mut km: KeyboardMouse = toml::from_str(
        "layout_version = 7\nlayout_by = \"linux\"\n[[screens]]\ndevice = \"mac\"\nx = -1800\ny = 271\n",
    )
    .unwrap();
    assert!(migrate(&mut km, "linux"));
    assert_eq!(km.desks.len(), 1);
    assert_eq!(km.desks[0].version, 7);
    assert_eq!(km.desks[0].screens[0].x, -1800);
    assert!(km.screens.is_empty());
    assert!(!migrate(&mut km, "linux"));
    // What's written back has no trace of the old fields.
    let text = toml::to_string(&km).unwrap();
    assert!(!text.contains("layout_version"), "{text}");
    assert!(text.contains("[[desks]]"), "{text}");
}
