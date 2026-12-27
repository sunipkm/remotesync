//! Presence: which devices are online and where, introductions between
//! them, and the device lists pushed to those who see them.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{Contact, DeviceInfo, DeviceStatus, ServerMsg};
use remotesync_net::Locked;
use remotesync_net::remote::parse_key;

use super::{App, Conn};

impl App {
    pub(super) fn introduce(
        &self,
        me: &str,
        account: u64,
        conn_id: u64,
        target: &str,
    ) -> Result<()> {
        let (t, own) = self.may_reach(me, account, target)?;
        let conns = self.conns.locked();
        let me_conn = conns
            .get(&conn_id)
            .filter(|c| c.key == me)
            .ok_or_else(|| anyhow!("not connected"))?;
        let mine = me_conn
            .addr
            .clone()
            .ok_or_else(|| anyhow!("publish presence first"))?;
        let theirs = reachable(&conns, target).ok_or_else(|| anyhow!("{} is offline", t.name))?;
        let Some(their_addr) = theirs.addr.clone() else {
            bail!("{} is offline", t.name);
        };
        crate::stats::Counters::bump(&self.stats.counters.introductions);
        let _ = theirs.tx.send(ServerMsg::Introduce { addr: mine, own });
        let _ = me_conn.tx.send(ServerMsg::Introduce {
            addr: their_addr,
            own,
        });
        Ok(())
    }

    /// Removes a device: its sessions end, its connection and relay
    /// access are cut, and everyone who could see it is told.
    pub fn remove_device(&self, account: u64, key: &str, reason: &str) -> Result<()> {
        self.db.remove_device(key)?;
        self.kick(key, reason);
        log::info!("removed: {}", &key[..8.min(key.len())]);
        self.push_devices(account);
        self.push_to_contacts(account);
        Ok(())
    }

    pub(super) fn kick(&self, key: &str, reason: &str) {
        self.conns.locked().retain(|_, c| {
            if c.key == key {
                let _ = c.tx.send(ServerMsg::Denied {
                    reason: reason.into(),
                });
                false
            } else {
                true
            }
        });
        self.admitted.locked().remove(key);
        if let (Some(relay), Ok(k)) = (self.relay.get(), parse_key(key))
            && let Ok(id) = iroh_base::EndpointId::from_bytes(&k)
        {
            relay.clients().disconnect(id, None);
        }
    }

    pub(super) fn with_presence(&self, mut devices: Vec<DeviceInfo>) -> Vec<DeviceInfo> {
        let conns = self.conns.locked();
        for d in &mut devices {
            let newest = conns
                .iter()
                .filter(|(_, c)| c.key == d.key)
                .max_by_key(|(id, _)| **id)
                .map(|(_, c)| c);
            // Asleep: not online, as far as reaching it goes.
            d.asleep = newest.is_some_and(|c| c.asleep);
            d.online = newest.is_some() && !d.asleep;
            d.away = d.online && newest.is_some_and(|c| c.away);
            d.addr = reachable(&conns, &d.key)
                .filter(|_| !d.asleep)
                .and_then(|c| c.addr.clone());
        }
        devices
    }

    /// Every device hears the new list; each account's contacts are sent
    /// again, so the tag shows on collaborators too.
    pub(super) fn push_owners(&self) {
        let Ok(owners) = self.db.owners() else {
            return;
        };
        let msg = ServerMsg::Owners { owners };
        let accounts: HashSet<u64> = {
            let conns = self.conns.locked();
            for c in conns.values() {
                let _ = c.tx.send(msg.clone());
            }
            conns.values().map(|c| c.account).collect()
        };
        for a in accounts {
            self.push_contacts(a);
        }
        self.push_managed();
    }

    pub(super) fn send_account(&self, account: u64, msg: &ServerMsg) {
        for c in self.conns.locked().values() {
            if c.account == account {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    /// The account's devices, to each of its connections: a pending
    /// device sees only itself; an app that doesn't know pending devices
    /// doesn't see them (it would take them for the account's own).
    /// Every managed device, to the owners' user devices.
    fn push_managed(&self) {
        let Ok(list) = self.db.managed() else {
            return;
        };
        let accounts: Vec<Contact> = list
            .into_iter()
            .filter_map(|(a, devices)| {
                Some(Contact {
                    account: self.db.account(a).ok()??,
                    devices: self.with_presence(devices),
                    org: None,
                    admin: false,
                })
            })
            .collect();
        let msg = ServerMsg::Managed { accounts };
        let owners: HashSet<u64> = self
            .db
            .owners()
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.id)
            .collect();
        for c in self.conns.locked().values() {
            if owners.contains(&c.account) && c.user_device {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    pub(super) fn push_devices(&self, account: u64) {
        let all = match self.db.devices(account) {
            Ok(d) => self.with_presence(d),
            Err(e) => return log::error!("devices: {e:#}"),
        };
        let all: Vec<DeviceInfo> = all
            .into_iter()
            .map(|mut d| {
                if d.status == DeviceStatus::Pending {
                    d.addr = None;
                }
                d
            })
            .collect();
        let approved: Vec<DeviceInfo> = all
            .iter()
            .filter(|d| d.status == DeviceStatus::Approved)
            .cloned()
            .collect();
        for c in self.conns.locked().values() {
            if c.account != account {
                continue;
            }
            let mine = all.iter().find(|d| d.key == c.key);
            let devices = if mine.is_some_and(|d| d.status == DeviceStatus::Pending) {
                mine.into_iter().cloned().collect()
            } else if c.sees_pending {
                all.clone()
            } else {
                approved.clone()
            };
            let _ = c.tx.send(ServerMsg::Devices { devices });
        }
        self.push_managed();
    }
}

/// A device's newest connection that published an address.
fn reachable<'a>(conns: &'a HashMap<u64, Conn>, key: &str) -> Option<&'a Conn> {
    conns
        .iter()
        .filter(|(_, c)| c.key == key && c.addr.is_some())
        .max_by_key(|(id, _)| **id)
        .map(|(_, c)| c)
}
