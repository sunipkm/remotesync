//! Devices: registration, capabilities, fleets, and what each person sees
//! of them.

use anyhow::{Result, bail};
use remotesync_coord::caps::{self, Caps};
use remotesync_coord::proto::{DeviceInfo, DeviceStatus, Role};

use super::keys::KeyGives;
use super::{DEVICES, Db, DeviceRec, SESSIONS, SessionRec, T, all, get, now_ms, put, remove_where};

fn device_info(signer: &ed25519_dalek::SigningKey, key: &str, d: &DeviceRec) -> DeviceInfo {
    use ed25519_dalek::Signer;
    let role = d.caps.as_ref().map_or(d.role, Caps::role);
    let caps = d.caps.clone().map(|caps| {
        let body = caps::Body {
            device: key.to_string(),
            account: d.account,
            caps,
            issued_ms: d.caps_ms.max(d.created_ms),
        };
        caps::Signed::new(&body, |m| signer.sign(m).to_bytes())
    });
    DeviceInfo {
        key: key.to_string(),
        cert: d.cert.clone(),
        name: d.name.clone(),
        platform: d.platform.clone(),
        cli: d.cli,
        host: d.host,
        asleep: false,
        away: false,
        status: if d.pending {
            DeviceStatus::Pending
        } else {
            DeviceStatus::Approved
        },
        online: false,
        addr: None,
        last_seen_ms: d.last_seen_ms,
        role,
        caps,
        user: d.is_user(),
        manager: d.manager.clone(),
        access: None,
    }
}

/// A user device as a collaborator it does not let in sees it: what chat
/// and file offers need to reach it, and whether its person is there. Not
/// its name, its system or when it was last seen.
fn unnamed(d: DeviceInfo) -> DeviceInfo {
    DeviceInfo {
        key: d.key,
        cert: d.cert,
        name: String::new(),
        platform: String::new(),
        cli: false,
        host: false,
        asleep: false,
        away: d.away,
        status: d.status,
        online: d.online,
        addr: d.addr,
        last_seen_ms: 0,
        role: Default::default(),
        caps: None,
        user: d.user,
        manager: None,
        access: None,
    }
}

#[allow(clippy::large_enum_variant)]
/// A device signing in.
pub struct NewDevice<'a> {
    /// Its public key (hex).
    pub key: &'a str,
    /// Its certificate (hex DER).
    pub cert: &'a str,
    pub name: &'a str,
    pub platform: &'a str,
}

pub enum Registered {
    /// Device row exists for this account (new or already known).
    Ok(Box<DeviceInfo>),
    /// The device belongs to another account.
    OtherAccount,
    TooManyDevices,
    /// A managed device's name, taken on the account (see
    /// [`Db::name_taken`]).
    NameTaken,
}

impl Db {
    fn info(&self, key: &str, d: &DeviceRec) -> DeviceInfo {
        device_info(&self.1, key, d)
    }

    /// Device `d` as collaborator `person` sees it: a device with
    /// capabilities only if it has something for them, signed again with
    /// only their part (no one else's entries). `None`: not shown to them.
    /// A user device is shown whole only if it lets them in, with what it
    /// gives them; otherwise only what chat and offers need to reach it.
    pub fn for_person(&self, mut d: DeviceInfo, person: u64) -> Option<DeviceInfo> {
        use ed25519_dalek::Signer;
        let Some(signed) = &d.caps else {
            let access = self
                .read::<DeviceRec>(DEVICES, &d.key)
                .ok()
                .flatten()
                .and_then(|r| r.guests.into_iter().find(|g| g.account == person))
                .map(|g| g.access);
            return Some(match access {
                Some(access) => DeviceInfo {
                    access: Some(access),
                    ..d
                },
                None => unnamed(d),
            });
        };
        let body = signed.peek()?;
        if !body.caps.mentions(person) {
            return None;
        }
        let ids: Vec<String> = self
            .devices(person)
            .unwrap_or_default()
            .iter()
            .filter_map(|d| remotesync_coord::ids::device_id(d).ok())
            .collect();
        let theirs = caps::Body {
            caps: body.caps.for_person(person, &ids),
            ..body
        };
        d.caps = Some(caps::Signed::new(&theirs, |m| self.1.sign(m).to_bytes()));
        Some(d)
    }

    /// Whether `name` is taken on `account` for device `key`: another
    /// device there has the same name (compared as host labels), and one
    /// of the two is a managed device (signed in with a key). A managed
    /// device's name is unique on its account; its sponsor's collaborators
    /// write it `name@sponsor`.
    fn name_taken(
        devices: &[(String, DeviceRec)],
        account: u64,
        key: &str,
        name: &str,
        managed: bool,
    ) -> bool {
        let alias = remotesync_coord::names::alias(name);
        devices.iter().any(|(k, d)| {
            k != key
                && d.account == account
                && (managed || !d.is_user())
                && remotesync_coord::names::alias(&d.name) == alias
        })
    }

    /// Registers a device with an account: signing in is enough to join it.
    pub fn register_device(
        &self,
        account: u64,
        new: &NewDevice<'_>,
        max_devices: usize,
        gives: Option<KeyGives>,
        pending: bool,
    ) -> Result<Registered> {
        let key = new.key;
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            if let Some(mut d) = get::<DeviceRec>(&t, key)? {
                if d.account != account {
                    return Ok(Registered::OtherAccount);
                }
                // Signed in again: with a key, what the key gives now (a
                // key without capabilities never takes them away); through
                // GitHub, the person's own device.
                match gives {
                    Some(g) => {
                        let caps = g.caps.or_else(|| d.caps.clone());
                        let role = caps.as_ref().map_or(g.role, Caps::role);
                        if (role, &caps, d.user, &g.manager)
                            != (d.role, &d.caps, Some(false), &d.manager)
                        {
                            d.role = role;
                            d.caps_ms = now_ms();
                            d.caps = caps;
                            d.user = Some(false);
                            d.manager = g.manager;
                            put(&mut t, key, &d)?;
                        }
                    }
                    None if d.user != Some(true) => {
                        d.user = Some(true);
                        put(&mut t, key, &d)?;
                    }
                    None => {}
                }
                return Ok(Registered::Ok(Box::new(self.info(key, &d))));
            }
            let all = all::<DeviceRec>(&t)?;
            let count = all.iter().filter(|(_, d)| d.account == account).count();
            if count >= max_devices {
                return Ok(Registered::TooManyDevices);
            }
            if Db::name_taken(&all, account, key, new.name, gives.is_some()) {
                return Ok(Registered::NameTaken);
            }
            // The account's first device has no one to approve it.
            let pending = pending && all.iter().any(|(_, d)| d.account == account && !d.pending);
            let d = DeviceRec {
                account,
                cert: new.cert.into(),
                name: new.name.into(),
                platform: new.platform.into(),
                created_ms: now_ms(),
                last_seen_ms: 0,
                role: gives.as_ref().map_or(Role::Both, |g| g.role),
                pending,
                cli: false,
                host: false,
                caps_ms: now_ms(),
                user: Some(gives.is_none()),
                manager: gives.as_ref().and_then(|g| g.manager.clone()),
                guests: Vec::new(),
                caps: gives.and_then(|g| g.caps),
            };
            put(&mut t, key, &d)?;
            Ok(Registered::Ok(Box::new(self.info(key, &d))))
        })
    }

    /// How a device signed in, for the server's administrator: "user"
    /// (through GitHub, as the account's person) or "managed" (with an
    /// enrollment key), with "(assumed)" for a device registered before
    /// this was recorded, whose kind is inferred (see `DeviceRec::is_user`).
    pub fn device_kind(&self, key: &str) -> Result<String> {
        let Some(d) = self.read::<DeviceRec>(DEVICES, key)? else {
            bail!("no such device");
        };
        Ok(match d.user {
            Some(true) => "user".into(),
            Some(false) => "managed".into(),
            None if d.is_user() => "user (assumed)".into(),
            None => "managed (assumed)".into(),
        })
    }

    /// Records how a device signed in (`user`: as the account's person),
    /// as the server's administrator states it: for a device registered
    /// before this was recorded, whose inferred kind may be wrong. Its
    /// account and name.
    pub fn set_device_user(&self, key: &str, user: bool) -> Result<(u64, String)> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                bail!("no such device");
            };
            d.user = Some(user);
            put(&mut t, key, &d)?;
            Ok((d.account, d.name))
        })
    }

    /// Records whether device `key` is a headless one, and a host device
    /// (as it says); whether that changed.
    pub fn set_cli(&self, key: &str, cli: bool, host: bool) -> Result<bool> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            match get::<DeviceRec>(&t, key)? {
                Some(mut d) if d.cli != cli || d.host != host => {
                    d.cli = cli;
                    d.host = host;
                    put(&mut t, key, &d)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    /// Every managed device (with capabilities), by account.
    pub fn managed(&self) -> Result<Vec<(u64, Vec<DeviceInfo>)>> {
        let mut by: std::collections::BTreeMap<u64, Vec<DeviceInfo>> = Default::default();
        for (k, d) in self.read_all::<DeviceRec>(DEVICES)? {
            if d.caps.is_some() {
                by.entry(d.account).or_default().push(self.info(&k, &d));
            }
        }
        Ok(by.into_iter().collect())
    }

    /// Moves managed device `key` to account `to` (an admin taking it
    /// over), with its sessions; its capabilities keep only what's valid
    /// there: `to` and its collaborators (`collaborators`), and `to`'s own
    /// managed devices (`managed`, IDs). The account it was on.
    pub fn move_device(
        &self,
        key: &str,
        to: u64,
        collaborators: &[u64],
        managed: &[String],
    ) -> Result<u64> {
        use remotesync_coord::caps::{Accept, Who};
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                bail!("No such device");
            };
            let Some(c) = d.caps.as_mut() else {
                bail!("Only managed devices may be taken over");
            };
            let from = d.account;
            if from == to {
                bail!("The device is already on this account");
            }
            let devices = all::<DeviceRec>(&t)?;
            if Db::name_taken(&devices, to, key, &d.name, true) {
                bail!("The device name is in use on this account");
            }
            if let Accept::Selection(es) = &mut c.accept {
                es.retain(|e| match &e.who {
                    Who::Person(a) => *a == to || collaborators.contains(a),
                    Who::Device(id) => managed.contains(id),
                });
            }
            c.ssh_in.retain(|a| collaborators.contains(a));
            d.account = to;
            d.caps_ms = now_ms();
            // It leaves its fleet; a fleet it managed stays behind.
            d.manager = None;
            put(&mut t, key, &d)?;
            Db::release_fleet(&mut t, key)?;
            let mut s = w.open_table(SESSIONS)?;
            for (h, mut r) in all::<SessionRec>(&s)? {
                if r.device == key {
                    r.account = to;
                    put(&mut s, &h, &r)?;
                }
            }
            Ok(from)
        })
    }

    /// Takes `person` out of the capabilities of `owner`'s devices (Accept
    /// entries, SSH In): the collaboration ended. Whether any changed.
    pub fn prune_person(&self, owner: u64, person: u64) -> Result<bool> {
        use remotesync_coord::caps::{Accept, Who};
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let mut changed = false;
            for (key, mut d) in all::<DeviceRec>(&t)? {
                if d.account == owner && d.guests.iter().any(|g| g.account == person) {
                    d.guests.retain(|g| g.account != person);
                    put(&mut t, &key, &d)?;
                    changed = true;
                }
                let Some(c) = d.caps.as_mut().filter(|_| d.account == owner) else {
                    continue;
                };
                let before = c.clone();
                c.ssh_in.retain(|a| *a != person);
                if let Accept::Selection(es) = &mut c.accept {
                    es.retain(|e| e.who != Who::Person(person));
                }
                if *c != before {
                    d.caps_ms = now_ms();
                    put(&mut t, &key, &d)?;
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    /// Records the collaborators user device `key` lets in (protocol 1.5),
    /// keeping only `contacts` (its account's collaborators): whether the
    /// list changed. A managed device has capabilities for this instead.
    pub fn set_guests(
        &self,
        key: &str,
        mut guests: Vec<remotesync_coord::proto::Guest>,
        contacts: &[u64],
    ) -> Result<bool> {
        use remotesync_coord::proto::{GUEST_PORTS_MAX, GUESTS_MAX};
        if guests.len() > GUESTS_MAX
            || guests
                .iter()
                .any(|g| g.access.ports.len() > GUEST_PORTS_MAX)
        {
            bail!("too many collaborators or ports");
        }
        guests.retain(|g| {
            contacts.contains(&g.account) && (g.access.ssh || !g.access.ports.is_empty())
        });
        guests.sort_by_key(|g| g.account);
        guests.dedup_by_key(|g| g.account);
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(false);
            };
            if !d.is_user() {
                bail!("the capabilities of a managed device determine whom it admits");
            }
            if d.guests == guests {
                return Ok(false);
            }
            d.guests = guests;
            put(&mut t, key, &d)?;
            Ok(true)
        })
    }

    /// The IDs of `account`'s managed devices (signed in with a key).
    pub fn managed_ids(&self, account: u64) -> Result<Vec<String>> {
        Ok(self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.account == account && !d.is_user())
            .filter_map(|(k, d)| remotesync_coord::ids::device_id(&self.info(&k, &d)).ok())
            .collect())
    }

    /// Sets device `key`'s capabilities: the account it's on, if it has
    /// capabilities to set (a managed device).
    pub fn set_caps(&self, key: &str, caps: Caps) -> Result<Option<u64>> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(None);
            };
            // Managed devices only, and headless devices signed in with a
            // key before capabilities (they get some now).
            if d.caps.is_none() && !d.cli {
                return Ok(None);
            }
            d.role = caps.role();
            d.caps = Some(caps);
            d.caps_ms = now_ms();
            put(&mut t, key, &d)?;
            Ok(Some(d.account))
        })
    }

    /// Approves `account`'s pending device `key`: whether it was one.
    pub fn approve_device(&self, account: u64, key: &str) -> Result<bool> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            match get::<DeviceRec>(&t, key)? {
                Some(mut d) if d.account == account && d.pending => {
                    d.pending = false;
                    put(&mut t, key, &d)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    pub fn device(&self, key: &str) -> Result<Option<(u64, DeviceInfo)>> {
        Ok(self
            .read::<DeviceRec>(DEVICES, key)?
            .map(|d| (d.account, self.info(key, &d))))
    }

    pub fn devices(&self, account: u64) -> Result<Vec<DeviceInfo>> {
        let mut list: Vec<(String, DeviceRec)> = self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.account == account)
            .collect();
        list.sort_by_key(|(_, d)| d.created_ms);
        Ok(list.iter().map(|(k, d)| self.info(k, d)).collect())
    }

    fn update_device(&self, key: &str, f: impl FnOnce(&mut DeviceRec)) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            if let Some(mut d) = get::<DeviceRec>(&t, key)? {
                f(&mut d);
                put(&mut t, key, &d)?;
            }
            Ok(())
        })
    }

    /// Renames device `key`; refused if a managed device's name would be
    /// taken twice on its account (see [`Db::name_taken`]).
    pub fn rename(&self, key: &str, name: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(());
            };
            let all = all::<DeviceRec>(&t)?;
            if Db::name_taken(&all, d.account, key, name, !d.is_user()) {
                bail!("The device name is in use on this account");
            }
            d.name = name.into();
            put(&mut t, key, &d)
        })
    }

    pub fn seen(&self, key: &str) -> Result<()> {
        self.update_device(key, |d| d.last_seen_ms = now_ms())
    }

    /// The keys of the devices in manager `manager`'s fleet.
    pub fn fleet(&self, manager: &str) -> Result<Vec<String>> {
        Ok(self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.manager.as_deref() == Some(manager))
            .map(|(k, _)| k)
            .collect())
    }

    /// The devices of `manager`'s fleet stay, under their sponsor alone.
    fn release_fleet(t: &mut T<'_>, manager: &str) -> Result<()> {
        for (k, mut d) in all::<DeviceRec>(t)? {
            if d.manager.as_deref() == Some(manager) {
                d.manager = None;
                put(t, &k, &d)?;
            }
        }
        Ok(())
    }

    /// Removes a device and its sessions; a fleet it managed stays.
    pub fn remove_device(&self, key: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            t.remove(key)?;
            Db::release_fleet(&mut t, key)?;
            drop(t);
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.device == key)?;
            Ok(())
        })
    }
}
