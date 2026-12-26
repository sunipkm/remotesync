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
//! `remotesync.layout/3` when one changes and every minute; the latest
//! change wins, everywhere. A desk goes only to its own devices (and those
//! just taken out of it). Monitors aren't part of the deal: each device's
//! come from that device.
//!
//! A desk may have a name: named desks are profiles, several of which may
//! hold the same devices (the laptop left of the desktop, or right of it).
//! Choosing one is a change of the desk like any other, so it reaches all
//! its devices; the desk chosen last is used wherever its devices are
//! reachable.
//!
//! A computer can disconnect from all desks: none is in use here, whatever
//! is reachable, until a device other than those it left connects (it was
//! moved to another desk), it's moved to another network (`network.rs`) or
//! a desk is chosen. The links stay, as they tell
//! when that happens; input from the devices it left goes back to them.
//!
//! Devices with `remotesync.layout/2` (before names) still swap
//! arrangements; what they send leaves names and choices as they are.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::{Desk, KeyboardMouse, Kvm, Rect, Screen, default_displays, read_frame, write_frame};
use remotesync_core::Locked;
use remotesync_core::config::Relation;
use remotesync_core::kvm::Disconnected;
use remotesync_core::service::{Flow, ServiceConn};

pub const SERVICE: &str = "remotesync.layout/3";
/// The service of devices from before names (see the module).
pub const SERVICE_V2: &str = "remotesync.layout/2";
/// A desk's device disconnected from all desks: the devices it tells
/// disconnect as well ([`Kvm::disconnect_desks`]). A device without it
/// declines, and stays connected.
pub const DISCONNECT_SERVICE: &str = "remotesync.desk-disconnect/1";
/// The longest name of a desk, in characters.
const NAME_MAX: usize = 40;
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
    /// Its name ([`Desk::name`]) and when it was last chosen
    /// ([`Desk::chosen`]).
    pub name: String,
    pub chosen: u64,
}

/// [`Layout`] as `remotesync.layout/2` carries it, before names (its
/// fields and their order are fixed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Layout2 {
    pub desk: String,
    pub version: u64,
    pub by: String,
    pub from: String,
    pub left: Vec<String>,
    pub places: Vec<Place>,
}

impl From<Layout> for Layout2 {
    fn from(l: Layout) -> Layout2 {
        Layout2 {
            desk: l.desk,
            version: l.version,
            by: l.by,
            from: l.from,
            left: l.left,
            places: l.places,
        }
    }
}

impl From<Layout2> for Layout {
    fn from(l: Layout2) -> Layout {
        Layout {
            desk: l.desk,
            version: l.version,
            by: l.by,
            from: l.from,
            left: l.left,
            places: l.places,
            name: String::new(),
            chosen: 0,
        }
    }
}

/// `name`, trimmed, if it may name a desk of `desks` (other than
/// `except`): not empty, at most [`NAME_MAX`] characters, and not another
/// desk's name (in any case).
fn desk_name(desks: &[Desk], name: &str, except: Option<&str>) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("A name is required");
    }
    if name.chars().count() > NAME_MAX {
        bail!("A name has at most {NAME_MAX} characters");
    }
    let taken = desks.iter().any(|d| {
        d.is_listed()
            && Some(d.id.as_str()) != except
            && d.name.to_lowercase() == name.to_lowercase()
    });
    if taken {
        bail!("A desk named {name} exists");
    }
    Ok(name.to_string())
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
        name: String::new(),
        chosen: 0,
        deleted: false,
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
        name: String::new(),
        chosen: 0,
        deleted: false,
    });
    Some(id)
}

/// The desk to use. First of the complete desks, whose devices are all
/// `reachable` directly (with one missing, the others may not touch: the
/// middle one of three, say); then of those with any device reachable.
/// Of either: the one chosen last, then the one with the most devices
/// reachable, then the one used last. With none reachable, `current` while
/// it was used in the last [`GRACE_MS`], else none.
fn pick_desk(
    desks: &[Desk],
    reachable: impl Fn(&str) -> bool,
    current: Option<&str>,
    now: u64,
) -> Option<String> {
    let counted: Vec<(usize, bool, &Desk)> = desks
        .iter()
        .map(|d| {
            let n = d.screens.iter().filter(|s| reachable(&s.device)).count();
            (n, n > 0 && n == d.screens.len(), d)
        })
        .filter(|(n, _, _)| *n > 0)
        .collect();
    let best = |complete_only: bool| {
        counted
            .iter()
            .filter(|(_, complete, _)| *complete || !complete_only)
            .max_by_key(|(n, _, d)| (d.chosen, *n, d.used))
            .map(|(_, _, d)| d.id.clone())
    };
    if let Some(id) = best(true).or_else(|| best(false)) {
        return Some(id);
    }
    current
        .and_then(|c| desks.iter().find(|d| d.id == c))
        .filter(|d| now.saturating_sub(d.used) < GRACE_MS)
        .map(|d| d.id.clone())
}

/// The desks that may be used after disconnecting from all of them: those
/// with a device `reachable` that isn't one of the devices `left` then, and
/// `current`, in use since.
fn desks_elsewhere(
    desks: &[Desk],
    left: &[String],
    reachable: impl Fn(&str) -> bool,
    current: Option<&str>,
) -> Vec<Desk> {
    desks
        .iter()
        .filter(|d| {
            Some(d.id.as_str()) == current
                || d.screens
                    .iter()
                    .any(|s| !left.contains(&s.device) && reachable(&s.device))
        })
        .cloned()
        .collect()
}

/// Unnamed desks of the same devices are one desk (each device made its
/// own, say, before they first swapped): the latest changed stays (then
/// the larger ID), the same one on every device. Named desks stay: they
/// are profiles of the same devices. True if any went.
fn merge_duplicates(desks: &mut Vec<Desk>, me: &str) -> bool {
    fn members<'a>(d: &'a Desk, me: &'a str) -> Vec<&'a str> {
        let mut m: Vec<&str> = d.screens.iter().map(|s| s.device.as_str()).collect();
        m.push(me);
        m.sort();
        m
    }
    let mut drop = Vec::new();
    for (i, a) in desks.iter().enumerate() {
        if a.screens.is_empty() || !a.name.is_empty() {
            continue;
        }
        let beaten = desks.iter().enumerate().any(|(j, b)| {
            j != i
                && b.name.is_empty()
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

    /// The desks' devices that are here: answered over a direct path,
    /// taking input or not.
    pub(crate) fn devices_here(&self) -> Vec<String> {
        let members = self.desk_members();
        let st = self.kvm.status.locked();
        members
            .into_iter()
            .filter(|d| {
                matches!(
                    st.links.get(d),
                    Some(super::LinkStatus::Connected { .. } | super::LinkStatus::Refused { .. })
                )
            })
            .collect()
    }

    /// Picks the desk to use from what's reachable now; on a change, says
    /// so (the UI and the barriers follow).
    pub(crate) fn choose_desk(&self) {
        let here = self.devices_here();
        let reachable = |d: &str| here.iter().any(|r| r == d);
        let now = now_ms();
        {
            // Picked and put in use under one lock: disconnecting in between
            // would be undone.
            let mut cfg = self.node.config.locked();
            let mut active = self.kvm.active.locked();
            let km = &mut cfg.keyboard_mouse;
            let picked = match &km.disconnected {
                None => pick_desk(&km.desks, reachable, active.as_deref(), now),
                Some(left) => {
                    let current = active.as_deref();
                    let desks = desks_elsewhere(&km.desks, &left.devices, reachable, current);
                    pick_desk(&desks, reachable, current, now)
                }
            };
            // At another desk: a device left behind that's out of reach
            // brings its desk back when it returns.
            let mut changed = false;
            if picked.is_some()
                && let Some(left) = &mut km.disconnected
            {
                let before = left.devices.len();
                left.devices.retain(|d| reachable(d));
                changed = left.devices.len() != before;
                if left.devices.is_empty() {
                    km.disconnected = None;
                    changed = true;
                }
            }
            if picked == *active && !changed {
                return;
            }
            if picked != *active {
                match &picked {
                    Some(id) => log::info!("keyboard and mouse: using desk {id}"),
                    None => log::info!("keyboard and mouse: no desk in use"),
                }
                if let Some(d) = km.desks.iter_mut().find(|d| Some(&d.id) == picked.as_ref()) {
                    d.used = now;
                }
                *active = picked;
            }
        }
        let _ = self.node.save_config();
        self.node.notify();
    }

    /// Disconnects this computer from all desks, and the devices of the
    /// desk in use (and every desk device reachable) from theirs: none is
    /// in use on them until a device of another desk connects, or a desk is
    /// chosen.
    pub fn disconnect_desks(&self) -> Result<()> {
        let devices = self.disconnect_here()?;
        let me = self.node.id().to_string();
        for device in devices.into_iter().filter(|d| *d != me) {
            let node = self.node.clone();
            self.node.rt.spawn(async move {
                match node
                    .open_service(&device, DISCONNECT_SERVICE, Flow::Any)
                    .await
                {
                    Ok(s) => s.finish().await,
                    Err(e) => log::debug!("keyboard and mouse: disconnecting {device}: {e:#}"),
                }
            });
        }
        Ok(())
    }

    /// `peer`, a device of a desk here, disconnected from all desks: so
    /// does this computer (without telling the others: `peer` told them).
    pub(crate) fn disconnected_by(&self, peer: &str) {
        if !self.desk_members().iter().any(|d| d == peer) || self.disconnected_from(peer) {
            return;
        }
        let name = self
            .node
            .device_name(peer)
            .unwrap_or_else(|| peer.to_string());
        match self.disconnect_here() {
            Ok(_) => log::info!("keyboard and mouse: {name} disconnected the desk"),
            Err(e) => log::warn!("keyboard and mouse: {name} disconnected the desk: {e:#}"),
        }
    }

    /// Disconnects this computer from all desks; the devices it lists as
    /// disconnected (those of the desk in use, and every desk device
    /// reachable). A screen held on for the desk follows its own timer
    /// again at once.
    fn disconnect_here(&self) -> Result<Vec<String>> {
        let mut devices = self.devices_here();
        {
            let mut cfg = self.node.config.locked();
            let mut active = self.kvm.active.locked();
            let km = &mut cfg.keyboard_mouse;
            if let Some(d) = km.desks.iter().find(|d| Some(&d.id) == active.as_ref()) {
                devices.extend(d.screens.iter().map(|s| s.device.clone()));
            }
            devices.sort();
            devices.dedup();
            km.disconnected = Some(Disconnected {
                at: now_ms(),
                devices: devices.clone(),
                network: None, // noted within seconds (`watch_network`)
            });
            *active = None;
        }
        self.release_desk_awake();
        log::info!("keyboard and mouse: disconnected from all desks");
        self.node.save_config()?;
        self.node.notify();
        Ok(devices)
    }

    /// Whether `device` is one this computer disconnected from, and not at
    /// the desk in use since: its input isn't taken here.
    pub(crate) fn disconnected_from(&self, device: &str) -> bool {
        let left = self
            .node
            .config
            .locked()
            .keyboard_mouse
            .disconnected
            .as_ref()
            .is_some_and(|l| l.devices.iter().any(|d| d == device));
        left && !self.arranged_screens().iter().any(|s| s.device == device)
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
        let mine = self.my_rects();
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
                    name: d.name.clone(),
                    chosen: d.chosen,
                }
            })
            .collect()
    }

    /// Takes each of `theirs` that's newer than this device's copy (or new
    /// here); drops desks this device was taken out of. `named`: they came
    /// with their names and choices (`remotesync.layout/3`); otherwise
    /// those stay as they are here.
    fn adopt_layouts(&self, theirs: Vec<Layout>, named: bool) {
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
                        if named {
                            d.name = l.name.clone();
                            d.chosen = l.chosen;
                        }
                    }
                    (None, Some(screens)) => km.desks.push(Desk {
                        id: l.desk.clone(),
                        version: l.version,
                        by: l.by.clone(),
                        left: l.left.clone(),
                        used: 0,
                        screens,
                        name: if named { l.name.clone() } else { String::new() },
                        chosen: if named { l.chosen } else { 0 },
                        deleted: false,
                    }),
                }
                // Chosen on another of its devices since this computer
                // disconnected: used here again, as anywhere.
                if named
                    && km.disconnected.as_ref().is_some_and(|d| l.chosen > d.at)
                    && km.desks.iter().any(|d| d.id == l.desk)
                {
                    km.disconnected = None;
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

    /// One exchange, asking: ours, then theirs; over
    /// `remotesync.layout/2` with a device from before names.
    async fn exchange_layout(self: &Arc<Self>, device: &str) -> Result<()> {
        let (theirs, named) = match self.node.open_service(device, SERVICE, Flow::Both).await {
            Ok(mut s) => {
                write_frame(&mut s, &self.layouts_for(device)).await?;
                let theirs: Vec<Layout> = read_frame(&mut s).await?;
                s.finish().await;
                (theirs, true)
            }
            Err(e)
                if e.downcast_ref::<remotesync_core::service::Rejected>()
                    .is_some_and(remotesync_core::service::Rejected::no_service) =>
            {
                let mut s = self
                    .node
                    .open_service(device, SERVICE_V2, Flow::Both)
                    .await?;
                let ours: Vec<Layout2> = self
                    .layouts_for(device)
                    .into_iter()
                    .map(Layout2::from)
                    .collect();
                write_frame(&mut s, &ours).await?;
                let theirs: Vec<Layout2> = read_frame(&mut s).await?;
                s.finish().await;
                (theirs.into_iter().map(Layout::from).collect(), false)
            }
            Err(e) => return Err(e),
        };
        if theirs.iter().any(|l| l.from != device) {
            bail!("a desk from another device on {device}'s link");
        }
        self.adopt_layouts(theirs, named);
        Ok(())
    }

    /// One exchange, asked: theirs, then ours; `named`: over
    /// `remotesync.layout/3`, else `remotesync.layout/2`.
    pub(crate) async fn answer_layout(
        self: Arc<Self>,
        conn: ServiceConn,
        named: bool,
    ) -> Result<()> {
        let device = conn.peer_id.clone();
        let mut s = conn.stream;
        let theirs: Vec<Layout> = if named {
            let theirs: Vec<Layout> = read_frame(&mut s).await?;
            write_frame(&mut s, &self.layouts_for(&device)).await?;
            theirs
        } else {
            let theirs: Vec<Layout2> = read_frame(&mut s).await?;
            let ours: Vec<Layout2> = self
                .layouts_for(&device)
                .into_iter()
                .map(Layout2::from)
                .collect();
            write_frame(&mut s, &ours).await?;
            theirs.into_iter().map(Layout::from).collect()
        };
        s.finish().await;
        if theirs.iter().any(|l| l.from != device) {
            bail!("a desk from another device on {device}'s link");
        }
        self.adopt_layouts(theirs, named);
        Ok(())
    }

    /// The desk in use.
    pub fn active_desk(&self) -> Option<String> {
        self.kvm.active.locked().clone()
    }

    /// Saves the desk in use as a new desk named `name`, which becomes the
    /// one in use (chosen): its ID.
    pub fn save_desk_as(&self, name: &str) -> Result<String> {
        let id = {
            let mut cfg = self.node.config.locked();
            let active = self.kvm.active.locked().clone();
            let km = &mut cfg.keyboard_mouse;
            let name = desk_name(&km.desks, name, None)?;
            let from = active
                .and_then(|a| {
                    km.desks
                        .iter()
                        .find(|d| d.id == a && d.is_listed() && !d.screens.is_empty())
                })
                .map(|d| d.screens.clone())
                .ok_or_else(|| anyhow!("No desk is in use"))?;
            let now = now_ms();
            let mut desk = Desk {
                id: new_desk_id(self.node.id()),
                version: 0,
                by: String::new(),
                left: Vec::new(),
                used: now,
                screens: from,
                name,
                chosen: now,
                deleted: false,
            };
            self.layout_edited(&mut desk);
            let id = desk.id.clone();
            km.desks.push(desk);
            *self.kvm.active.locked() = Some(id.clone());
            id
        };
        self.node.save_config()?;
        self.node.notify();
        Ok(id)
    }

    /// Creates an empty desk named `name`, not in use: its ID. Its devices
    /// are placed in it afterwards, and it reaches them as they are.
    pub fn new_desk(&self, name: &str) -> Result<String> {
        let id = {
            let mut cfg = self.node.config.locked();
            let km = &mut cfg.keyboard_mouse;
            let name = desk_name(&km.desks, name, None)?;
            let mut desk = Desk {
                id: new_desk_id(self.node.id()),
                version: 0,
                by: String::new(),
                left: Vec::new(),
                used: 0,
                screens: Vec::new(),
                name,
                chosen: 0,
                deleted: false,
            };
            self.layout_edited(&mut desk);
            // Created, not used.
            desk.used = 0;
            let id = desk.id.clone();
            km.desks.push(desk);
            id
        };
        self.node.save_config()?;
        self.node.notify();
        Ok(id)
    }

    /// Runs `f` on the desk `id` (not deleted), then sends the change.
    fn edit_desk(&self, id: &str, f: impl FnOnce(&mut Desk, &[Desk]) -> Result<()>) -> Result<()> {
        {
            let mut cfg = self.node.config.locked();
            let desks = cfg.keyboard_mouse.desks.clone();
            let desk = cfg
                .keyboard_mouse
                .desks
                .iter_mut()
                .find(|d| d.id == id && d.is_listed())
                .ok_or_else(|| anyhow!("No such desk"))?;
            f(desk, &desks)?;
            self.layout_edited(desk);
        }
        self.node.save_config()?;
        self.node.notify();
        Ok(())
    }

    pub fn rename_desk(&self, id: &str, name: &str) -> Result<()> {
        self.edit_desk(id, |desk, desks| {
            desk.name = desk_name(desks, name, Some(id))?;
            Ok(())
        })
    }

    /// Chooses the desk `id`: in use here now, and, as the latest choice,
    /// on its other devices once they have it.
    pub fn use_desk(&self, id: &str) -> Result<()> {
        self.edit_desk(id, |desk, _| {
            desk.chosen = now_ms();
            Ok(())
        })?;
        {
            let mut cfg = self.node.config.locked();
            cfg.keyboard_mouse.disconnected = None;
            *self.kvm.active.locked() = Some(id.to_string());
        }
        self.node.save_config()?;
        self.node.notify();
        Ok(())
    }

    /// Deletes the desk `id`: its devices are taken out of it (so the
    /// deletion reaches them), and another desk is chosen for use.
    pub fn delete_desk(&self, id: &str) -> Result<()> {
        self.edit_desk(id, |desk, _| {
            desk.deleted = true;
            for s in std::mem::take(&mut desk.screens) {
                if !desk.left.contains(&s.device) {
                    desk.left.push(s.device);
                }
            }
            Ok(())
        })?;
        {
            let mut active = self.kvm.active.locked();
            if active.as_deref() == Some(id) {
                *active = None;
            }
        }
        self.forget_unarranged();
        self.choose_desk();
        self.node.notify();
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
}
