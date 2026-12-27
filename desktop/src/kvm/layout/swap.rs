//! Desks swapped with their devices: what one device sends of a desk, and
//! what the others make of it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_core::Locked;
use remotesync_core::config::Relation;
use remotesync_core::service::{Flow, ServiceConn};
use serde::{Deserialize, Serialize};

use super::{Desk, Kvm, Rect, SERVICE, SERVICE_V2, Screen, default_displays};
use crate::kvm::{read_frame, write_frame};

/// How often desks are swapped with their devices, besides on change.
const EVERY: Duration = Duration::from_secs(60);
/// An exchange that takes longer than this is given up.
const TIMEOUT: Duration = Duration::from_secs(15);

/// A desk as one device sends it: every device's desktop box, in the
/// sender's frame (its own box at 0, 0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Layout {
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
pub(super) struct Layout2 {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Place {
    pub device: String,
    pub x: i32,
    pub y: i32,
    /// Its monitors, as the sender knows them.
    pub displays: Vec<Rect>,
}

/// Changed after (`version`, `by`): later, or as late and on a device that
/// sorts after (the same answer on every device).
pub(super) fn newer(a: (u64, &str), b: (u64, &str)) -> bool {
    a > b
}

/// `me`'s view of `layout`: the other devices relative to `me`, those that
/// are `own` devices. Monitors: the sender's own from the sender, others'
/// as already `known` here (they come from each device), else as the
/// sender knows them. None if `me` isn't in it.
pub(super) fn view(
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

/// Unnamed desks of the same devices are one desk (each device made its
/// own, say, before they first swapped): the latest changed stays (then
/// the larger ID), the same one on every device. Named desks stay: they
/// are profiles of the same devices. True if any went.
pub(super) fn merge_duplicates(desks: &mut Vec<Desk>, me: &str) -> bool {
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
                if let Some(d) = at.and_then(|i| km.desks.get(i))
                    && !newer((l.version, &l.by), (d.version, &d.by))
                {
                    continue;
                }
                match (at, screens) {
                    (Some(i), None) => {
                        km.desks.remove(i);
                    }
                    (None, None) => continue,
                    (Some(i), Some(screens)) => {
                        let Some(d) = km.desks.get_mut(i) else {
                            continue;
                        };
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
}
