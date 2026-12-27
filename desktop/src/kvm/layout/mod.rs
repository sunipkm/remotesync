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

mod choice;
mod edit;
mod swap;
#[cfg(test)]
mod tests;

use anyhow::Result;
use remotesync_core::Locked;
use remotesync_core::kvm::Disconnected;
use remotesync_core::service::Flow;

use super::{Desk, KeyboardMouse, Kvm, LinkStatus, Rect, Screen, default_displays};
use choice::{desks_elsewhere, pick_desk};

pub(crate) use edit::{desk_for, migrate};

pub const SERVICE: &str = "remotesync.layout/3";
/// The service of devices from before names (see the module).
pub const SERVICE_V2: &str = "remotesync.layout/2";
/// A desk's device disconnected from all desks: the devices it tells
/// disconnect as well ([`Kvm::disconnect_desks`]). A device without it
/// declines, and stays connected.
pub const DISCONNECT_SERVICE: &str = "remotesync.desk-disconnect/1";

fn now_ms() -> u64 {
    remotesync_core::chat::now_ms().max(0) as u64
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
                    Some(LinkStatus::Connected { .. } | LinkStatus::Refused { .. })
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

    /// The desk in use.
    pub fn active_desk(&self) -> Option<String> {
        self.kvm.active.locked().clone()
    }
}
