//! What a signed-in device asks for (see [`ClientMsg`]).

use anyhow::{Result, anyhow, bail};
use remotesync_coord::PeerAddr;
use remotesync_coord::caps::Caps;
use remotesync_coord::proto::{Account, ClientMsg, Guest, OrgSettings, ServerMsg};
use remotesync_net::Locked;

use super::{App, clean_name};

impl App {
    pub(super) fn handle(
        &self,
        key: &str,
        account: u64,
        conn_id: u64,
        msg: ClientMsg,
    ) -> Result<()> {
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::SignOut => bail!("unexpected message"),
            // From a newer device: nothing this server can do with it.
            ClientMsg::Unknown => {}
            ClientMsg::Directory {
                id,
                org,
                query,
                page,
            } => self.send_directory(account, conn_id, id, org, &query, page)?,
            ClientMsg::Converse {
                account: other,
                org,
            } => self.converse(key, account, other, org)?,
            ClientMsg::SetRole {
                org,
                account: other,
                role,
            } => {
                self.sponsor_device(account, key)?;
                self.set_role(account, org, other, role)?;
            }
            // Answered with the socket (they ask GitHub), before here.
            ClientMsg::InviteMember { .. } | ClientMsg::Decide { .. } => {
                bail!("invitations are handled on the connection")
            }
            ClientMsg::OrgSettings { org, settings } => {
                self.change_org_settings(account, conn_id, org, &settings)?
            }
            ClientMsg::Presence { addr } => self.set_presence(key, account, conn_id, addr)?,
            ClientMsg::Connect { key: target } => self.introduce(key, account, conn_id, &target)?,
            ClientMsg::Punch { key: target, offer } => {
                self.forward_punch(key, account, &target, offer)?
            }
            ClientMsg::Rename { key: target, name } => self.rename(key, account, &target, &name)?,
            ClientMsg::Guests { guests } => self.set_guests(key, account, guests)?,
            ClientMsg::Sleeping { asleep } => self.set_asleep(key, account, conn_id, asleep),
            ClientMsg::Away { away } => self.set_away(key, account, conn_id, away),
            ClientMsg::SetBusy { until_ms, reason } => {
                self.set_busy(key, account, until_ms, reason)?
            }
            ClientMsg::SetName { name } => self.set_name(key, account, name)?,
            ClientMsg::SetAwayMinutes { minutes } => {
                self.set_away_minutes(key, account, minutes)?
            }
            ClientMsg::Approve { key: target } => self.approve(key, account, &target)?,
            ClientMsg::SetCaps { key: target, caps } => {
                self.set_caps(key, account, &target, caps)?
            }
            ClientMsg::TakeOver { key: target } => self.take_over(key, account, &target)?,
            ClientMsg::Remove { key: target } => self.remove(key, account, &target)?,
            // Answered with the socket (it may ask GitHub), before here.
            ClientMsg::Invite { .. } => bail!("invitations are handled on the connection"),
            ClientMsg::Answer {
                account: from,
                accept,
            } => self.answer(key, account, from, accept)?,
            // Answered with the socket (they reply on it), before here.
            ClientMsg::CreateKey { .. } | ClientMsg::RevokeKey { .. } => {
                bail!("enrollment keys are handled on the connection")
            }
            ClientMsg::RemoveContact { account: other } => {
                self.remove_contact(key, account, other)?
            }
            ClientMsg::Block { account: other } => self.block(key, account, other)?,
            ClientMsg::Unblock { account: other } => self.unblock(key, account, other)?,
        }
        Ok(())
    }

    /// Answers a search in an organization's directory, on the connection
    /// that asked.
    fn send_directory(
        &self,
        account: u64,
        conn_id: u64,
        id: u64,
        org: u64,
        query: &str,
        page: u32,
    ) -> Result<()> {
        if query.len() > 256 {
            bail!("search too long");
        }
        let user_device = self
            .conns
            .locked()
            .get(&conn_id)
            .is_some_and(|c| c.user_device);
        let mut reply = self.directory(account, user_device, org, query, page);
        if let ServerMsg::Directory { id: reply_id, .. } = &mut reply {
            *reply_id = id;
        }
        if let Some(c) = self.conns.locked().get(&conn_id) {
            let _ = c.tx.send(reply);
        }
        Ok(())
    }

    /// Changes an organization's settings, asked on connection `conn_id`.
    fn change_org_settings(
        &self,
        account: u64,
        conn_id: u64,
        org: u64,
        settings: &OrgSettings,
    ) -> Result<()> {
        let user_device = self
            .conns
            .locked()
            .get(&conn_id)
            .is_some_and(|c| c.user_device);
        self.set_org_settings(account, user_device, org, settings)?;
        Ok(())
    }

    /// The device says at which addresses it is reached.
    fn set_presence(&self, key: &str, account: u64, conn_id: u64, addr: PeerAddr) -> Result<()> {
        if addr.key != key {
            bail!("presence for another key");
        }
        if addr.direct.len() > 32 {
            bail!("too many addresses");
        }
        if let Some(c) = self.conns.locked().get_mut(&conn_id) {
            c.addr = Some(addr);
        }
        self.push_devices(account);
        self.push_to_contacts(account);
        Ok(())
    }

    /// Hands a hole-punching offer to device `target`.
    fn forward_punch(
        &self,
        key: &str,
        account: u64,
        target: &str,
        offer: remotesync_net::punch::Offer,
    ) -> Result<()> {
        let (t, _) = self.may_reach(key, account, target)?;
        let conns = self.conns.locked();
        // Its server connection is all a punch needs (not an iroh
        // address).
        let theirs = conns
            .iter()
            .filter(|(_, c)| c.key == target)
            .max_by_key(|(id, _)| **id)
            .map(|(_, c)| c)
            .ok_or_else(|| anyhow!("{} is offline", t.name))?;
        let _ = theirs.tx.send(ServerMsg::Punch {
            from: key.to_string(),
            offer,
        });
        Ok(())
    }

    /// Names the device itself.
    fn rename(&self, key: &str, account: u64, target: &str, name: &str) -> Result<()> {
        // A device's name is its own: other devices ask it, and
        // it says so here.
        if target != key {
            bail!("A device name is set only on the device itself: update RemoteSync");
        }
        self.own_device(account, target)?;
        self.db.rename(target, &clean_name(name))?;
        self.push_devices(account);
        self.push_to_contacts(account);
        Ok(())
    }

    /// Records whom the device lets in, for them to see it.
    fn set_guests(&self, key: &str, account: u64, guests: Vec<Guest>) -> Result<()> {
        let contacts: Vec<u64> = self.db.contacts(account)?.0.iter().map(|a| a.id).collect();
        if self.db.set_guests(key, guests, &contacts)? {
            self.push_to_contacts(account);
        }
        Ok(())
    }

    /// The device goes to sleep, or woke.
    fn set_asleep(&self, key: &str, account: u64, conn_id: u64, asleep: bool) {
        if let Some(c) = self.conns.locked().get_mut(&conn_id) {
            c.asleep = asleep;
        }
        log::info!(
            "{}: {}",
            crate::short(key, 8),
            if asleep { "asleep" } else { "awake" }
        );
        self.push_devices(account);
        self.push_to_contacts(account);
    }

    /// The device's user left it, or is back.
    fn set_away(&self, key: &str, account: u64, conn_id: u64, away: bool) {
        let changed = match self.conns.locked().get_mut(&conn_id) {
            Some(c) if c.away != away => {
                c.away = away;
                true
            }
            _ => false,
        };
        if changed {
            log::debug!(
                "{}: {}",
                crate::short(key, 8),
                if away { "away" } else { "back" }
            );
            self.push_devices(account);
            self.push_to_contacts(account);
        }
    }

    /// Sets or ends the person's "Do not disturb".
    fn set_busy(
        &self,
        key: &str,
        account: u64,
        until_ms: Option<i64>,
        reason: Option<String>,
    ) -> Result<()> {
        self.sponsor_device(account, key)?;
        let now = crate::db::now_ms();
        if let Some(t) = until_ms
            && (t <= now || t > now + remotesync_coord::proto::BUSY_MAX_MS)
        {
            bail!("Do not disturb is limited to 24 hours");
        }
        let reason = reason
            .map(|r| {
                r.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(remotesync_coord::proto::BUSY_REASON_MAX)
                    .collect::<String>()
            })
            .filter(|r| !r.is_empty());
        self.db.set_busy(account, until_ms, reason.clone())?;
        let reason = reason.filter(|_| until_ms.is_some());
        self.send_account(account, &ServerMsg::Busy { until_ms, reason });
        self.push_to_contacts(account);
        Ok(())
    }

    /// Sets the person's display name.
    fn set_name(&self, key: &str, account: u64, name: Option<String>) -> Result<()> {
        self.sponsor_device(account, key)?;
        let name = name
            .map(|n| clean_display_name(&n))
            .filter(|n| !n.is_empty());
        self.db.set_display_name(account, name)?;
        let (name, github) = self.db.names(account)?;
        self.send_account(account, &ServerMsg::Name { name, github });
        self.push_contacts(account);
        self.push_to_contacts(account);
        Ok(())
    }

    /// Sets after how long without input the account's devices are away.
    fn set_away_minutes(&self, key: &str, account: u64, minutes: u32) -> Result<()> {
        self.sponsor_device(account, key)?;
        if !(1..=remotesync_coord::proto::AWAY_MINUTES_MAX).contains(&minutes) {
            bail!(
                "the away time must be between 1 and {} minutes",
                remotesync_coord::proto::AWAY_MINUTES_MAX
            );
        }
        self.db.set_away_minutes(account, minutes)?;
        let msg = ServerMsg::AwayMinutes { minutes };
        for c in self.conns.locked().values() {
            if c.account == account {
                let _ = c.tx.send(msg.clone());
            }
        }
        Ok(())
    }

    /// Approves a device waiting to join the account.
    fn approve(&self, key: &str, account: u64, target: &str) -> Result<()> {
        self.sponsor_device(account, key)?;
        let d = self.own_device(account, target)?;
        if self.db.approve_device(account, target)? {
            log::info!(
                "{} approved {} ({})",
                crate::short(key, 8),
                &target[..8.min(target.len())],
                d.name
            );
            self.push_devices(account);
            self.push_to_contacts(account);
        }
        Ok(())
    }

    /// Sets a managed device's capabilities: asked by its sponsor, an Owner
    /// or its manager.
    fn set_caps(&self, key: &str, account: u64, target: &str, caps: Caps) -> Result<()> {
        let Some((owner, d)) = self.db.device(target)? else {
            bail!("No such device");
        };
        let admin = self.db.account(account)?.is_some_and(|a| a.owner)
            && self
                .own_device(account, key)
                .is_ok_and(|d| d.user && d.caps.is_none());
        // Its sponsor (a user device of its account; service
        // accounts have none) or an admin's user device.
        let sponsor = owner == account
            && !Account::is_service(owner)
            && self.sponsor_device(account, key).is_ok();
        let id = remotesync_coord::ids::device_id(&d)?;
        if admin || sponsor {
            self.check_caps(owner, &id, &caps)?;
        } else if owner == account && self.managing_device(account, key).is_ok() {
            // A manager: its fleet's, and its own Accept
            // entries for its fleet.
            if target == key {
                self.check_own_fleet_entries(key, &d, Account::is_service(owner), &caps)?;
            } else if d.manager.as_deref() == Some(key) {
                self.check_fleet_caps(key, Some(&id), &caps)?;
            } else {
                bail!("Not a device of this device's fleet");
            }
        } else {
            bail!("Changing a device's capabilities requires its sponsor or an Owner");
        }
        match self.db.set_caps(target, caps)? {
            Some(owner) => {
                log::info!(
                    "{} set the capabilities of {}",
                    crate::short(key, 8),
                    crate::short(target, 8)
                );
                self.push_devices(owner);
                self.push_to_contacts(owner);
            }
            None => bail!("Only managed devices have capabilities"),
        }
        Ok(())
    }

    /// Moves a managed device to the account of the Owner who asks.
    fn take_over(&self, key: &str, account: u64, target: &str) -> Result<()> {
        self.sponsor_device(account, key)?;
        if !self.db.account(account)?.is_some_and(|a| a.owner) {
            bail!("Taking over a device requires the Owner role");
        }
        let collaborators: Vec<u64> = self
            .db
            .contacts(account)?
            .0
            .into_iter()
            .map(|a| a.id)
            .collect();
        let managed = self.db.managed_ids(account)?;
        let from = self
            .db
            .move_device(target, account, &collaborators, &managed)?;
        log::info!(
            "admin {} took over {}",
            crate::short(key, 8),
            crate::short(target, 8)
        );
        // It reconnects, on its new account.
        self.conns.locked().retain(|_, c| c.key != target);
        for a in [from, account] {
            self.push_devices(a);
            self.push_to_contacts(a);
        }
        Ok(())
    }

    /// Removes a device from the account.
    fn remove(&self, key: &str, account: u64, target: &str) -> Result<()> {
        // Itself, or (from a user device) another of the
        // account's, or (from a manager) one of its fleet.
        let d = self.own_device(account, target)?;
        if target != key
            && self.sponsor_device(account, key).is_err()
            && !(d.manager.as_deref() == Some(key) && self.managing_device(account, key).is_ok())
        {
            self.sponsor_device(account, key)?;
        }
        self.remove_device(account, target, "This device was removed from the account.")?;
        Ok(())
    }

    /// Answers the invitation of account `from` to collaborate.
    fn answer(&self, key: &str, account: u64, from: u64, accept: bool) -> Result<()> {
        self.sponsor_device(account, key)?;
        if !self.db.answer(account, from, accept)? {
            bail!("no such invitation");
        }
        self.push_contacts(account);
        self.push_contacts(from);
        Ok(())
    }

    /// Ends the collaboration with account `other`.
    fn remove_contact(&self, key: &str, account: u64, other: u64) -> Result<()> {
        self.sponsor_device(account, key)?;
        self.db.remove_contact(account, other)?;
        self.collaboration_ended(account, other);
        Ok(())
    }

    /// Blocks account `other`.
    fn block(&self, key: &str, account: u64, other: u64) -> Result<()> {
        self.sponsor_device(account, key)?;
        self.db.block(account, other)?;
        // They only see the collaboration end, not the block.
        self.collaboration_ended(account, other);
        Ok(())
    }

    /// Lifts the block of account `other`.
    fn unblock(&self, key: &str, account: u64, other: u64) -> Result<()> {
        self.sponsor_device(account, key)?;
        self.db.unblock(account, other)?;
        self.push_contacts(account);
        Ok(())
    }
}

/// A display name as kept: trimmed, without control characters, at most
/// [`remotesync_coord::proto::NAME_MAX`] characters.
fn clean_display_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(remotesync_coord::proto::NAME_MAX)
        .collect::<String>()
        .trim()
        .to_string()
}
