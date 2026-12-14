//! The arrangement, shared by the account's devices: one layout, each
//! device's view of it worked out from where it sits in it. Placing the Mac
//! to the left of this computer here means, on the Mac, this computer is to
//! its right at the same height.
//!
//! Each device keeps its own view ([`KeyboardMouse::screens`], with itself
//! at 0, 0) and the version of the layout it came from: when it was last
//! changed (Unix milliseconds) and on which device. Devices swap layouts
//! over `remotesync.layout/1` when one changes and every minute; the most
//! recent change wins, everywhere. Monitors aren't part of the deal: each
//! device's come from that device.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{Rect, Screen, default_displays, local_displays, read_frame, write_frame};
use crate::Locked;
use crate::config::Relation;
use crate::node::Node;
use crate::service::{Flow, ServiceConn};

pub const SERVICE: &str = "remotesync.layout/1";
/// How often layouts are swapped with every own device, besides on change.
const EVERY: Duration = Duration::from_secs(60);
/// An exchange that takes longer than this is given up.
const TIMEOUT: Duration = Duration::from_secs(15);

/// A layout as one device sends it: every device's desktop box, in the
/// sender's frame (its own box at 0, 0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Layout {
    /// When it was last changed (Unix milliseconds; 0: never).
    pub version: u64,
    /// The device it was changed on.
    pub by: String,
    /// The device sending it.
    pub from: String,
    pub places: Vec<Place>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Place {
    pub device: String,
    pub x: i32,
    pub y: i32,
    /// Its monitors, as the sender knows them.
    pub displays: Vec<Rect>,
}

impl Layout {
    /// Changed after (`version`, `by`): later, or as late and by a device
    /// that sorts after (the same answer on every device).
    pub fn newer_than(&self, version: u64, by: &str) -> bool {
        (self.version, self.by.as_str()) > (version, by)
    }
}

/// `me`'s view of `layout`: the other devices relative to `me`, those that
/// are `own` devices. Monitors: the sender's own from the sender, others'
/// as already `known` here (they come from each device), else as the
/// sender knows them. Nothing if `me` isn't in it.
pub(super) fn view(
    layout: &Layout,
    me: &str,
    known: &[Screen],
    own: impl Fn(&str) -> bool,
) -> Vec<Screen> {
    let Some(p) = layout.places.iter().find(|p| p.device == me) else {
        return Vec::new();
    };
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
        .collect()
}

impl Node {
    /// This device's layout, to send: itself at 0, 0 and its view.
    fn my_layout(&self) -> Layout {
        let mine = self
            .kvm
            .desktop()
            .ok()
            .and_then(|d| local_displays(d.as_ref()))
            .map(|l| l.1)
            .unwrap_or_default();
        let cfg = self.config.locked();
        let km = &cfg.keyboard_mouse;
        let mut places = vec![Place {
            device: self.id().to_string(),
            x: 0,
            y: 0,
            displays: mine,
        }];
        places.extend(km.screens.iter().map(|s| Place {
            device: s.device.clone(),
            x: s.x,
            y: s.y,
            displays: s.displays.clone(),
        }));
        Layout {
            version: km.layout_version,
            by: km.layout_by.clone(),
            from: self.id().to_string(),
            places,
        }
    }

    /// The arrangement was changed here: a new version, sent to the other
    /// devices. With the config locked.
    pub(super) fn layout_edited(&self, km: &mut super::KeyboardMouse) {
        let now = crate::chat::now_ms().max(0) as u64;
        km.layout_version = now.max(km.layout_version + 1);
        km.layout_by = self.id().to_string();
        self.kvm.layout_changed.notify_one();
    }

    /// Takes `theirs` if it's newer than this device's.
    fn adopt_layout(&self, theirs: Layout) {
        let removed: Vec<String> = {
            let mut cfg = self.config.locked();
            let km = &cfg.keyboard_mouse;
            if !theirs.newer_than(km.layout_version, &km.layout_by) {
                return;
            }
            let screens = view(&theirs, self.id(), &km.screens, |d| {
                cfg.relation(d) == Some(Relation::Device)
            });
            let removed = km
                .screens
                .iter()
                .filter(|s| !screens.iter().any(|n| n.device == s.device))
                .map(|s| s.device.clone())
                .collect();
            let km = &mut cfg.keyboard_mouse;
            km.screens = screens;
            km.layout_version = theirs.version;
            km.layout_by = theirs.by.clone();
            removed
        };
        log::info!(
            "keyboard and mouse: arrangement from {} (changed on {})",
            crate::identity::short_id(&theirs.from),
            crate::identity::short_id(&theirs.by)
        );
        if let Err(e) = self.save_config() {
            log::warn!("keyboard and mouse: saving the arrangement: {e:#}");
        }
        for d in removed {
            self.kvm.links.locked().remove(&d);
            self.kvm.status.locked().links.remove(&d);
        }
        self.notify();
    }

    /// Swaps layouts with every own device: now, every [`EVERY`], and
    /// whenever the arrangement changes here.
    pub(super) async fn keep_layout(self: Arc<Self>) {
        loop {
            let devices: Vec<String> = {
                let cfg = self.config.locked();
                cfg.peers
                    .iter()
                    .filter(|p| cfg.relation(&p.id) == Some(Relation::Device))
                    .map(|p| p.id.clone())
                    .collect()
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
        let mut s = self.open_service(device, SERVICE, Flow::Both).await?;
        write_frame(&mut s, &self.my_layout()).await?;
        let theirs: Layout = read_frame(&mut s).await?;
        s.finish().await;
        if theirs.from != device {
            bail!("a layout from {} on {device}'s link", theirs.from);
        }
        self.adopt_layout(theirs);
        Ok(())
    }

    /// One exchange, asked: theirs, then ours.
    pub(super) async fn answer_layout(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let mut s = conn.stream;
        let theirs: Layout = read_frame(&mut s).await?;
        write_frame(&mut s, &self.my_layout()).await?;
        s.finish().await;
        if theirs.from != device {
            bail!("a layout from {} on {device}'s link", theirs.from);
        }
        self.adopt_layout(theirs);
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

    #[test]
    fn each_device_sees_the_others_around_it() {
        // Sent by linux: the mac to its left, lower down; a third device
        // above it.
        let layout = Layout {
            version: 5,
            by: "linux".into(),
            from: "linux".into(),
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
        let v = view(&layout, "mac", &known, |_| true);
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
        assert_eq!(view(&layout, "mac", &[], |d| d != "pi").len(), 1);
        // Not in it: nothing arranged.
        assert!(view(&layout, "elsewhere", &[], |_| true).is_empty());
    }

    #[test]
    fn the_latest_change_wins_everywhere() {
        let l = |version, by: &str| Layout {
            version,
            by: by.into(),
            from: "x".into(),
            places: vec![],
        };
        assert!(l(2, "a").newer_than(1, "z"));
        assert!(!l(1, "z").newer_than(2, "a"));
        // The same moment: the device that sorts later, on both sides.
        assert!(l(2, "b").newer_than(2, "a"));
        assert!(!l(2, "a").newer_than(2, "b"));
        assert!(!l(2, "a").newer_than(2, "a"));
        // Never changed loses to anything.
        assert!(l(1, "a").newer_than(0, ""));
    }
}
