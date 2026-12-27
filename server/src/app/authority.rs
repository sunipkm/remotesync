//! What a device may do on its account, and the capabilities it may give
//! to others.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{DeviceInfo, DeviceStatus};

use super::App;

impl App {
    /// Device `key` is one of the person's own (signed in through GitHub,
    /// no capabilities, approved): only such a device manages the account
    /// (devices, keys, capabilities, collaborators).
    pub(super) fn sponsor_device(&self, account: u64, key: &str) -> Result<()> {
        let d = self.own_device(account, key)?;
        if !(d.user && d.caps.is_none() && d.status == DeviceStatus::Approved) {
            bail!("This action requires a user device");
        }
        Ok(())
    }

    /// Device `key` is a manager of `account`: a managed device,
    /// approved, whose capabilities include Manage.
    pub(super) fn managing_device(&self, account: u64, key: &str) -> Result<DeviceInfo> {
        let d = self.own_device(account, key)?;
        let manage = d
            .caps
            .as_ref()
            .and_then(|c| c.peek())
            .is_some_and(|b| b.caps.manage);
        if d.user || !manage || d.status != DeviceStatus::Approved {
            bail!("This action requires a user device or a manager");
        }
        Ok(d)
    }

    /// The device IDs of manager `manager` and its fleet.
    fn fleet_ids(&self, manager: &str) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();
        for k in self
            .db
            .fleet(manager)?
            .iter()
            .map(String::as_str)
            .chain([manager])
        {
            if let Some((_, d)) = self.db.device(k)? {
                ids.insert(remotesync_coord::ids::device_id(&d)?);
            }
        }
        Ok(ids)
    }

    /// Checks capabilities `caps` that manager `manager` gives a
    /// device of its fleet (ID `target`; `None`: a new one, by a key):
    /// entries name only the fleet and the manager, never people;
    /// SSH Out reaches only them; never Manage.
    pub(super) fn check_fleet_caps(
        &self,
        manager: &str,
        target: Option<&str>,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Desktop, Devices, Who};
        caps.check()?;
        known_only(caps)?;
        if caps.manage {
            bail!("Granting Manage requires the sponsor or an Owner");
        }
        if !caps.ssh_in.is_empty() {
            bail!("Permitting collaborators to connect over SSH requires the sponsor");
        }
        let gives_desktop = match &caps.accept {
            Accept::Any => false,
            Accept::Selection(es) => es.iter().any(|e| e.gets.desktop != Desktop::None),
        };
        if caps.desktop != Desktop::None || gives_desktop {
            bail!("Granting Remote Desktop requires the sponsor or an Owner");
        }
        let ids = self.fleet_ids(manager)?;
        let entries = match &caps.accept {
            Accept::Any => bail!("Accept: Select the fleet's devices"),
            Accept::Selection(es) => es,
        };
        if entries.len() > 100 {
            bail!("Too many entries");
        }
        for e in entries {
            match &e.who {
                Who::Device(id) if Some(id.as_str()) != target && ids.contains(id) => {}
                Who::Device(_) => bail!("Not a device of this fleet"),
                Who::Person(_) => bail!("Granting access to people requires the sponsor"),
            }
        }
        match &caps.ssh_out {
            Devices::None => {}
            Devices::Any => bail!("SSH Out: Select the fleet's devices"),
            Devices::Only(out) if out.iter().all(|id| ids.contains(id)) => {}
            Devices::Only(_) => bail!("SSH Out: Not a device of this fleet"),
        }
        Ok(())
    }

    /// Checks capabilities `caps` that manager `me` (whose record
    /// is `d`) sets for itself: only its Accept entries for devices of its
    /// fleet change; the rest stays as its sponsor set it. On a service
    /// account, Accept Any gives no one (it has no user devices), so it
    /// may become a selection.
    pub(super) fn check_own_fleet_entries(
        &self,
        me: &str,
        d: &DeviceInfo,
        service: bool,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Caps, Who};
        caps.check()?;
        known_only(caps)?;
        let Some(now) = d.caps.as_ref().and_then(|c| c.peek()).map(|b| b.caps) else {
            bail!("No capabilities to change");
        };
        let mut ids = self.fleet_ids(me)?;
        ids.remove(&remotesync_coord::ids::device_id(d)?);
        let fleet = |e: &remotesync_coord::caps::Entry| matches!(&e.who, Who::Device(id) if ids.contains(id));
        let rest = |c: &Caps| match &c.accept {
            Accept::Any if service => Caps {
                accept: Accept::Selection(Vec::new()),
                ..c.clone()
            },
            Accept::Any => c.clone(),
            Accept::Selection(es) => Caps {
                accept: Accept::Selection(es.iter().filter(|e| !fleet(e)).cloned().collect()),
                ..c.clone()
            },
        };
        if rest(caps) != rest(&now) {
            bail!("Changing this device's capabilities requires its sponsor or an Owner");
        }
        Ok(())
    }

    /// Checks capabilities `caps` for a device of account `owner` with ID
    /// `target`: entries name the owner or its collaborators, and the
    /// owner's other managed devices; SSH In only collaborators.
    pub(super) fn check_caps(
        &self,
        owner: u64,
        target: &str,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Who};
        caps.check()?;
        known_only(caps)?;
        let collaborators: HashSet<u64> = self
            .db
            .contacts(owner)?
            .0
            .into_iter()
            .map(|a| a.id)
            .collect();
        let managed = self.db.managed_ids(owner)?;
        let entries = match &caps.accept {
            Accept::Any => &[][..],
            Accept::Selection(es) => es,
        };
        if entries.len() > 100 || caps.ssh_in.len() > 100 {
            bail!("Too many entries");
        }
        if caps.tunnel.len() + caps.listen.len() > 64
            || entries
                .iter()
                .any(|e| e.gets.tunnel.len() + e.gets.listen.len() > 64)
        {
            bail!("Too many port ranges");
        }
        for e in entries {
            match &e.who {
                Who::Person(a) if *a == owner || collaborators.contains(a) => {}
                Who::Person(_) => bail!("Not a collaborator"),
                Who::Device(id) if id != target && managed.contains(id) => {}
                Who::Device(_) => bail!("Not one of this account's managed devices"),
            }
        }
        if caps.ssh_in.iter().any(|a| !collaborators.contains(a)) {
            bail!("Not a collaborator");
        }
        Ok(())
    }

    pub(super) fn own_device(&self, account: u64, key: &str) -> Result<DeviceInfo> {
        match self.db.device(key)? {
            Some((a, d)) if a == account => Ok(d),
            _ => bail!("no such device on this account"),
        }
    }

    pub(super) fn is_approved(&self, key: &str) -> Result<bool> {
        Ok(matches!(self.db.device(key)?, Some((_, d)) if d.status == DeviceStatus::Approved))
    }

    /// Whether device `me` (of `account`) may reach `target`: the
    /// target's record, and whether it's the same account's.
    pub(super) fn may_reach(
        &self,
        me: &str,
        account: u64,
        target: &str,
    ) -> Result<(DeviceInfo, bool)> {
        let (t_account, t) = self
            .db
            .device(target)?
            .ok_or_else(|| anyhow!("no such device"))?;
        let own = t_account == account;
        if own && (t.status != DeviceStatus::Approved || !self.is_approved(me)?) {
            bail!("Not permitted to connect to that device");
        }
        if !own {
            // Contacts: both devices approved, both accounts agreed.
            if !self.db.are_contacts(account, t_account)?
                || t.status != DeviceStatus::Approved
                || !self.is_approved(me)?
            {
                bail!("Not permitted to connect to that device");
            }
        }
        Ok((t, own))
    }
}

/// Refuses capabilities with fields this server does not know (sent by a
/// newer app): it would sign permissions it cannot check.
pub(super) fn known_only(caps: &remotesync_coord::caps::Caps) -> Result<()> {
    match caps.unknown().first() {
        Some(f) => bail!("This server does not support the capability “{f}”: update the server"),
        None => Ok(()),
    }
}
