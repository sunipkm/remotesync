//! Desks: arrangements, one per place the devices are used together (a
//! Mac with the desktop at work, and with the one at home). The desk in use
//! is the one whose devices this computer reaches directly; with none, the
//! one just arranged stays in use for a while, and arranging a device
//! that's in no desk starts a new one.
//!
//! Each desk is shared by its devices: one layout, each device's view of it
//! worked out from where it sits in it (the Mac to the left of this
//! computer here means, on the Mac, this computer to its right at the same
//! height). Each device keeps its own view ([`Desk::screens`], itself at
//! 0, 0) and the desk's version: when it was last changed (Unix
//! milliseconds) and on which device. Devices swap their shared desks over
//! `remotesync.layout/2` when one changes and every minute; the latest
//! change wins, everywhere. A desk goes only to its own devices (and those
//! just taken out of it). Monitors aren't part of the deal: each device's
//! come from that device.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{
    Desk, KeyboardMouse, Kvm, Rect, Screen, default_displays, local_displays, read_frame,
    write_frame,
};
use remotesync_core::Locked;
use remotesync_core::config::Relation;
use remotesync_core::service::{Flow, ServiceConn};

pub const SERVICE: &str = "remotesync.layout/2";
/// How often desks are swapped with their devices, besides on change.
const EVERY: Duration = Duration::from_secs(60);
/// An exchange that takes longer than this is given up.
const TIMEOUT: Duration = Duration::from_secs(15);
/// A desk just arranged stays in use this long with none of its devices
/// reachable yet (their links take a moment).
const GRACE_MS: u64 = 2 * 60 * 1000;

fn now_ms() -> u64 {
    remotesync_core::chat::now_ms().max(0) as u64
}

/// A desk as one device sends it: every device's desktop box, in the
/// sender's frame (its own box at 0, 0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Layout {
    pub desk: String,
    /// When it was last changed (Unix milliseconds; 0: never).
    pub version: u64,
    /// The device it was changed on.
    pub by: String,
    /// The device sending it.
    pub from: String,
    /// Devices taken out of it.
    pub left: Vec<String>,
    pub places: Vec<Place>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Place {
    pub device: String,
    pub x: i32,
    pub y: i32,
    /// Its monitors, as the sender knows them.
    pub displays: Vec<Rect>,
}

/// Changed after (`version`, `by`): later, or as late and on a device that
/// sorts after (the same answer on every device).
pub(crate) fn newer(a: (u64, &str), b: (u64, &str)) -> bool {
    a > b
}

/// `me`'s view of `layout`: the other devices relative to `me`, those that
/// are `own` devices. Monitors: the sender's own from the sender, others'
/// as already `known` here (they come from each device), else as the
/// sender knows them. None if `me` isn't in it.
fn view(
    layout: &Layout,
    me: &str,
    known: &[Screen],
    own: impl Fn(&str) -> bool,
) -> Option<Vec<Screen>> {
    if layout.left.iter().any(|d| d == me) {
        return None;
    }
    let p = layout.places.iter().find(|p| p.device == me)?;
    Some(
        layout
            .places
            .iter()
            .filter(|q| q.device != me && own(&q.device))
            .map(|q| {
                let known = known
                    .iter()
                    .find(|s| s.device == q.device)
                    .map(|s| s.displays.clone());
                let displays = if q.device == layout.from && !q.displays.is_empty() {
                    q.displays.clone()
                } else {
                    known
                        .or_else(|| (!q.displays.is_empty()).then(|| q.displays.clone()))
                        .unwrap_or_else(default_displays)
                };
                Screen {
                    device: q.device.clone(),
                    x: q.x - p.x,
                    y: q.y - p.y,
                    displays,
                }
            })
            .collect(),
    )
}

/// Moves an arrangement from before desks into a desk; true if it did.
pub(crate) fn migrate(km: &mut KeyboardMouse, me: &str) -> bool {
    if km.screens.is_empty() {
        return false;
    }
    km.desks.push(Desk {
        id: new_desk_id(me),
        version: km.layout_version,
        by: std::mem::take(&mut km.layout_by),
        left: Vec::new(),
        used: now_ms(),
        screens: std::mem::take(&mut km.screens),
    });
    km.layout_version = 0;
    true
}

fn new_desk_id(me: &str) -> String {
    format!("{}-{}", remotesync_core::identity::short_id(me), now_ms())
}

/// The desk to change for placing (or taking out) `device`: the one in
/// use; else the one it was last used in; else, placing, a new one.
pub(crate) fn desk_for(
    km: &mut KeyboardMouse,
    active: Option<&str>,
    device: &str,
    placing: bool,
    me: &str,
) -> Option<String> {
    if let Some(a) = active.filter(|a| km.desks.iter().any(|d| d.id == *a)) {
        return Some(a.to_string());
    }
    if let Some(d) = km
        .desks
        .iter()
        .filter(|d| d.screens.iter().any(|s| s.device == device))
        .max_by_key(|d| d.used)
    {
        return Some(d.id.clone());
    }
    if !placing {
        return None;
    }
    let id = new_desk_id(me);
    km.desks.push(Desk {
        id: id.clone(),
        version: 0,
        by: String::new(),
        left: Vec::new(),
        used: now_ms(),
        screens: Vec::new(),
    });
    Some(id)
}

/// The desk to use: the one with the most devices `reachable` directly
/// (then the one used last); with none reachable, `current` while it was
/// used in the last [`GRACE_MS`], else none.
fn pick_desk(
    desks: &[Desk],
    reachable: impl Fn(&str) -> bool,
    current: Option<&str>,
    now: u64,
) -> Option<String> {
    let best = desks
        .iter()
        .map(|d| {
            let n = d.screens.iter().filter(|s| reachable(&s.device)).count();
            (n, d.used, d)
        })
        .filter(|(n, _, _)| *n > 0)
        .max_by_key(|(n, used, _)| (*n, *used));
    if let Some((_, _, d)) = best {
        return Some(d.id.clone());
    }
    current
        .and_then(|c| desks.iter().find(|d| d.id == c))
        .filter(|d| now.saturating_sub(d.used) < GRACE_MS)
        .map(|d| d.id.clone())
}

/// Desks of the same devices are one desk (each device made its own, say,
/// before they first swapped): the latest changed stays (then the larger
/// ID), the same one on every device. True if any went.
fn merge_duplicates(desks: &mut Vec<Desk>, me: &str) -> bool {
    fn members<'a>(d: &'a Desk, me: &'a str) -> Vec<&'a str> {
        let mut m: Vec<&str> = d.screens.iter().map(|s| s.device.as_str()).collect();
        m.push(me);
        m.sort();
        m
    }
    let mut drop = Vec::new();
    for (i, a) in desks.iter().enumerate() {
        if a.screens.is_empty() {
            continue;
        }
        let beaten = desks.iter().enumerate().any(|(j, b)| {
            j != i
                && members(a, me) == members(b, me)
                && (b.version, b.by.as_str(), b.id.as_str())
                    > (a.version, a.by.as_str(), a.id.as_str())
        });
        if beaten {
            drop.push(a.id.clone());
        }
    }
    desks.retain(|d| !drop.contains(&d.id));
    !drop.is_empty()
}

impl Kvm {
    /// The arrangement in use: the desk in use's devices (none without one).
    pub fn arranged_screens(&self) -> Vec<Screen> {
        let active = self.kvm.active.locked().clone();
        let Some(active) = active else {
            return Vec::new();
        };
        self.node
            .config
            .locked()
            .keyboard_mouse
            .desks
            .iter()
            .find(|d| d.id == active)
            .map(|d| d.screens.clone())
            .unwrap_or_default()
    }

    /// Every device in any desk.
    pub(crate) fn desk_members(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .node
            .config
            .locked()
            .keyboard_mouse
            .desks
            .iter()
            .flat_map(|d| d.screens.iter().map(|s| s.device.clone()))
            .collect();
        all.sort();
        all.dedup();
        all
    }

    /// Drops links to devices no longer in any desk.
    pub(crate) fn forget_unarranged(&self) {
        let members = self.desk_members();
        self.kvm.links.locked().retain(|d, _| members.contains(d));
        self.kvm
            .status
            .locked()
            .links
            .retain(|d, _| members.contains(d));
    }

    /// Picks the desk to use from what's reachable now; on a change, says
    /// so (the UI and the barriers follow).
    pub(crate) fn choose_desk(&self) {
        // Here: answered over a direct path, taking input or not.
        let reachable: Vec<String> = {
            let st = self.kvm.status.locked();
            self.desk_members()
                .into_iter()
                .filter(|d| {
                    matches!(
                        st.links.get(d),
                        Some(
                            super::LinkStatus::Connected { .. } | super::LinkStatus::Refused { .. }
                        )
                    )
                })
                .collect()
        };
        let current = self.kvm.active.locked().clone();
        let now = now_ms();
        let picked = {
            let mut cfg = self.node.config.locked();
            let picked = pick_desk(
                &cfg.keyboard_mouse.desks,
                |d| reachable.iter().any(|r| r == d),
                current.as_deref(),
                now,
            );
            if picked != current
                && let Some(d) = cfg
                    .keyboard_mouse
                    .desks
                    .iter_mut()
                    .find(|d| Some(&d.id) == picked.as_ref())
            {
                d.used = now;
            }
            picked
        };
        if picked == current {
            return;
        }
        match &picked {
            Some(id) => log::info!("keyboard and mouse: using desk {id}"),
            None => log::info!("keyboard and mouse: no desk in use"),
        }
        *self.kvm.active.locked() = picked;
        let _ = self.node.save_config();
        self.node.notify();
    }

    /// `desk` was changed here: a new version, sent to its devices.
    pub(crate) fn layout_edited(&self, desk: &mut Desk) {
        let now = now_ms();
        desk.version = now.max(desk.version + 1);
        desk.by = self.node.id().to_string();
        desk.used = now;
        self.kvm.layout_changed.notify_one();
    }

    /// The desks to send `peer`: those it's in, or was just taken out of.
    fn layouts_for(&self, peer: &str) -> Vec<Layout> {
        let mine = self
            .kvm
            .desktop()
            .ok()
            .and_then(|d| local_displays(d.as_ref()))
            .map(|l| l.1)
            .unwrap_or_default();
        let me = self.node.id().to_string();
        self.node
            .config
            .locked()
            .keyboard_mouse
            .desks
            .iter()
            .filter(|d| {
                d.screens.iter().any(|s| s.device == peer) || d.left.iter().any(|l| l == peer)
            })
            .map(|d| {
                let mut places = vec![Place {
                    device: me.clone(),
                    x: 0,
                    y: 0,
                    displays: mine.clone(),
                }];
                places.extend(d.screens.iter().map(|s| Place {
                    device: s.device.clone(),
                    x: s.x,
                    y: s.y,
                    displays: s.displays.clone(),
                }));
                Layout {
                    desk: d.id.clone(),
                    version: d.version,
                    by: d.by.clone(),
                    from: me.clone(),
                    left: d.left.clone(),
                    places,
                }
            })
            .collect()
    }

    /// Takes each of `theirs` that's newer than this device's copy (or new
    /// here); drops desks this device was taken out of.
    fn adopt_layouts(&self, theirs: Vec<Layout>) {
        let mut changed = Vec::new();
        {
            let mut cfg = self.node.config.locked();
            let known: Vec<Screen> = cfg
                .keyboard_mouse
                .desks
                .iter()
                .flat_map(|d| d.screens.iter().cloned())
                .collect();
            for l in theirs {
                let own = |d: &str| cfg.relation(d) == Some(Relation::Device);
                let screens = view(&l, self.node.id(), &known, own);
                let km = &mut cfg.keyboard_mouse;
                let at = km.desks.iter().position(|d| d.id == l.desk);
                if let Some(i) = at
                    && !newer((l.version, &l.by), (km.desks[i].version, &km.desks[i].by))
                {
                    continue;
                }
                match (at, screens) {
                    (Some(i), None) => {
                        km.desks.remove(i);
                    }
                    (None, None) => continue,
                    (Some(i), Some(screens)) => {
                        let d = &mut km.desks[i];
                        d.screens = screens;
                        d.version = l.version;
                        d.by = l.by.clone();
                        d.left = l.left.clone();
                    }
                    (None, Some(screens)) => km.desks.push(Desk {
                        id: l.desk.clone(),
                        version: l.version,
                        by: l.by.clone(),
                        left: l.left.clone(),
                        used: 0,
                        screens,
                    }),
                }
                changed.push((l.desk, l.from, l.by));
            }
            if !changed.is_empty() {
                merge_duplicates(&mut cfg.keyboard_mouse.desks, self.node.id());
            }
        }
        if changed.is_empty() {
            return;
        }
        for (desk, from, by) in &changed {
            log::info!(
                "keyboard and mouse: desk {desk} from {} (changed on {})",
                remotesync_core::identity::short_id(from),
                remotesync_core::identity::short_id(by)
            );
        }
        if let Err(e) = self.node.save_config() {
            log::warn!("keyboard and mouse: saving the arrangement: {e:#}");
        }
        self.forget_unarranged();
        self.choose_desk();
        self.node.notify();
    }

    /// Swaps desks with their devices: now, every [`EVERY`], and whenever
    /// one changes here.
    pub(crate) async fn keep_layout(self: Arc<Self>) {
        loop {
            let devices: Vec<String> = {
                let cfg = self.node.config.locked();
                let mut all: Vec<String> = cfg
                    .keyboard_mouse
                    .desks
                    .iter()
                    .flat_map(|d| {
                        d.screens
                            .iter()
                            .map(|s| s.device.clone())
                            .chain(d.left.iter().cloned())
                    })
                    .filter(|d| cfg.relation(d) == Some(Relation::Device))
                    .collect();
                all.sort();
                all.dedup();
                all
            };
            for device in devices {
                let node = self.clone();
                tokio::spawn(async move {
                    let r = tokio::time::timeout(TIMEOUT, node.exchange_layout(&device)).await;
                    match r {
                        Ok(Err(e)) => log::debug!("arrangement with {device}: {e:#}"),
                        Err(_) => log::debug!("arrangement with {device}: timed out"),
                        Ok(Ok(())) => {}
                    }
                });
            }
            tokio::select! {
                _ = tokio::time::sleep(EVERY) => {}
                _ = self.kvm.layout_changed.notified() => {}
            }
        }
    }

    /// One exchange, asking: ours, then theirs.
    async fn exchange_layout(self: &Arc<Self>, device: &str) -> Result<()> {
        let mut s = self.node.open_service(device, SERVICE, Flow::Both).await?;
        write_frame(&mut s, &self.layouts_for(device)).await?;
        let theirs: Vec<Layout> = read_frame(&mut s).await?;
        s.finish().await;
        if theirs.iter().any(|l| l.from != device) {
            bail!("a desk from another device on {device}'s link");
        }
        self.adopt_layouts(theirs);
        Ok(())
    }

    /// One exchange, asked: theirs, then ours.
    pub(crate) async fn answer_layout(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let mut s = conn.stream;
        let theirs: Vec<Layout> = read_frame(&mut s).await?;
        write_frame(&mut s, &self.layouts_for(&device)).await?;
        s.finish().await;
        if theirs.iter().any(|l| l.from != device) {
            bail!("a desk from another device on {device}'s link");
        }
        self.adopt_layouts(theirs);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
}
