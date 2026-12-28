//! Desks made, named, chosen and deleted by the user.

use anyhow::{Result, anyhow, bail};
use remotesync_core::Locked;

use super::{Desk, KeyboardMouse, Kvm, now_ms};

/// The longest name of a desk, in characters.
const NAME_MAX: usize = 40;

/// `name`, trimmed, if it may name a desk of `desks` (other than
/// `except`): not empty, at most [`NAME_MAX`] characters, and not another
/// desk's name (in any case).
pub(super) fn desk_name(desks: &[Desk], name: &str, except: Option<&str>) -> Result<String> {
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

impl Kvm {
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
        let session = {
            let cfg = self.node.config.locked();
            cfg.keyboard_mouse
                .desks
                .iter()
                .filter(|d| d.id == id)
                .flat_map(|d| &d.screens)
                .find(|s| self.node.has_desktop_session(&s.device))
                .map(|s| s.device.clone())
        };
        if let Some(device) = session {
            let name = self.node.device_name(&device).unwrap_or(device);
            bail!("Not available while a remote desktop session with {name} is open");
        }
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
