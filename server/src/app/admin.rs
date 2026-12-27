//! The administrator's requests, and what the admin screen shows (see
//! [`crate::admin`]).

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use anyhow::{Result, anyhow, bail};
use remotesync_net::Locked;

use super::App;
use super::keys::{issue_key, list_keys, revoke_key};

impl App {
    /// Carries out an admin action, asking GitHub where one needs it.
    pub async fn admin_request(&self, req: crate::admin::Request) -> Result<String> {
        match req {
            crate::admin::Request::AddOrg { login } => self.add_org(&login).await,
            crate::admin::Request::OrgToken { login, token } => {
                self.set_org_token(&login, token).await
            }
            crate::admin::Request::CheckOrg { login } => self.check_org(&login).await,
            req => self.admin(req),
        }
    }

    /// Carries out an admin action; returns what was done.
    pub fn admin(&self, req: crate::admin::Request) -> Result<String> {
        use crate::admin::Request;
        const WHY: &str = "Signed out by the server administrator.";
        match req {
            Request::Subscribe => Ok(String::new()),
            // Looked up on GitHub: see `admin_request`.
            Request::AddOrg { .. } => bail!("adding an organization requires the server's runtime"),
            Request::RemoveOrg { login } => self.remove_org(&login),
            Request::OrgToken { .. } | Request::CheckOrg { .. } => {
                bail!("a GitHub request requires the server's runtime")
            }
            Request::OrgRole {
                login,
                account,
                role,
            } => self.give_org_role(&login, account, role),
            Request::RevokeAccount { account } => {
                let a = self
                    .db
                    .account(account)?
                    .ok_or_else(|| anyhow!("no such account"))?;
                self.revoke_account(account, WHY)?;
                log::info!("admin: revoked @{}", a.login);
                Ok(format!("Signed out @{}", a.login))
            }
            Request::DeleteAccount { account } => {
                let login = self.delete_account_now(account, "Account deleted")?;
                log::info!("admin: deleted @{login}");
                Ok(format!("Deleted @{login}"))
            }
            Request::Ban { account } => {
                let login = self
                    .db
                    .account(account)?
                    .ok_or_else(|| anyhow!("no such account"))?
                    .login;
                // First, so that it cannot sign in again in between.
                self.db.ban(account, &login)?;
                self.delete_account_now(account, "Account banned")?;
                log::info!("admin: banned @{login} ({account})");
                Ok(format!(
                    "Banned @{login}. The account's devices are removed, and the account cannot sign in again"
                ))
            }
            Request::SetOwner { account, owner } => self.set_owner(account, owner),
            Request::Unban { account } => {
                if !self.db.unban(account)? {
                    bail!("account {account} is not banned");
                }
                log::info!("admin: unbanned {account}");
                Ok(format!("Lifted the ban on account {account}"))
            }
            Request::Backup { keep } => {
                let b = self
                    .db
                    .backup_into(&crate::db::backups_dir(&self.cfg.database), keep)?;
                log::info!("admin: backed up to {}", b.path.display());
                Ok(backup_message(&b))
            }
            Request::RotateCapsKey => {
                let key = self.db.rotate_caps_key()?;
                log::info!("admin: new key for capabilities {}", crate::short(&key, 16));
                Ok(format!(
                    "New Capability Signing Key: {}…, vouched for by the previous key. \
                     Restart the server to use it",
                    crate::short(&key, 16)
                ))
            }
            Request::CreateService { name } => {
                let a = self.db.create_service_account(&name)?;
                log::info!("admin: created service account @{}", a.login);
                Ok(format!(
                    "Created service account @{} (ID {})",
                    a.login, a.id
                ))
            }
            Request::CreateKey {
                account,
                name,
                hours,
                role,
                manage,
            } => {
                let made = issue_key(
                    &self.db,
                    &self.cfg.public_url,
                    account,
                    &name,
                    hours,
                    role,
                    manage,
                )?;
                log::info!("admin: created enrollment key {} ({name})", made.id);
                self.push_keys(account);
                Ok(made.message)
            }
            Request::Keys { account } => list_keys(&self.db, account),
            Request::RevokeKey { account, key } => {
                let message = revoke_key(&self.db, account, &key)?;
                self.push_keys(account);
                Ok(message)
            }
            Request::SetDeviceKind { key, managed } => self.set_device_kind(&key, managed),
            Request::RemoveDevice { key } => {
                let (account, d) = self
                    .db
                    .device(&key)?
                    .ok_or_else(|| anyhow!("no such device"))?;
                self.remove_device(account, &key, "Removed by the server administrator.")?;
                log::info!("admin: removed device {}", d.name);
                Ok(format!("Removed {}", d.name))
            }
        }
    }

    /// Gives account `account` a role in organization `login`, or takes it
    /// away (`None`).
    fn give_org_role(
        &self,
        login: &str,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
    ) -> Result<String> {
        let org = self
            .db
            .orgs()?
            .into_iter()
            .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
            .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
        self.set_role(0, org.id, account, role)?;
        let who = self
            .db
            .account(account)?
            .map_or_else(|| account.to_string(), |a| format!("@{}", a.login));
        Ok(match role {
            Some(r) => format!("{who} is now {r:?} of {}", org.login),
            None => format!("{who} no longer has a role in {}", org.login),
        })
    }

    /// Makes an account an Owner of the server, or no longer one.
    fn set_owner(&self, account: u64, owner: bool) -> Result<String> {
        let a = self.db.set_owner(account, owner)?;
        log::info!(
            "admin: @{} {}",
            a.login,
            if owner {
                "made an Owner"
            } else {
                "no longer an Owner"
            }
        );
        self.push_owners();
        self.push_orgs(account);
        self.push_requests(account);
        self.push_to_contacts(account);
        Ok(if owner {
            format!("@{} is one of the server's Owners", a.login)
        } else {
            format!("@{} is no longer an Owner", a.login)
        })
    }

    /// Records a device as managed, or as a user device.
    fn set_device_kind(&self, key: &str, managed: bool) -> Result<String> {
        let (account, name) = self.db.set_device_user(key, !managed)?;
        // Its authority follows at once (each request reads the
        // record); its account's devices see the change.
        self.push_devices(account);
        let kind = if managed { "managed" } else { "user" };
        log::info!("admin: {name} recorded as a {kind} device");
        Ok(format!("{name} is recorded as a {kind} device"))
    }

    /// Everything the admin screen shows.
    pub fn admin_snapshot(&self) -> Result<crate::admin::Snapshot> {
        use crate::admin::{AccountView, ConnView, DeviceView, Snapshot};
        let conns: Vec<(u64, String, IpAddr, i64, Vec<String>, u64)> = {
            let c = self.conns.locked();
            let mut v: Vec<_> = c
                .iter()
                .map(|(id, c)| {
                    let direct = c
                        .addr
                        .as_ref()
                        .map(|a| a.direct.iter().map(|d| d.to_string()).collect())
                        .unwrap_or_default();
                    (c.account, c.key.clone(), c.ip, c.since_ms, direct, *id)
                })
                .collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.5));
            v
        };
        let on_relay: HashSet<String> = self.admitted.locked().keys().cloned().collect();
        let mut accounts = Vec::new();
        let mut names: HashMap<String, (String, String)> = HashMap::new();
        for (a, _) in self.db.accounts()? {
            let devices: Vec<DeviceView> = self
                .db
                .devices(a.id)?
                .into_iter()
                .map(|d| {
                    names.insert(d.key.clone(), (a.login.clone(), d.name.clone()));
                    DeviceView {
                        kind: self.db.device_kind(&d.key).unwrap_or_default(),
                        connections: conns.iter().filter(|c| c.1 == d.key).count(),
                        on_relay: on_relay.contains(&d.key),
                        key: d.key,
                        name: d.name,
                        platform: d.platform,
                        status: d.status,
                        last_seen_ms: d.last_seen_ms,
                        role: d.role,
                    }
                })
                .collect();
            accounts.push(AccountView {
                devices,
                keys: self.db.keys(a.id)?,
                contacts: self
                    .db
                    .contacts(a.id)?
                    .0
                    .into_iter()
                    .map(|c| c.login)
                    .collect(),
                id: a.id,
                login: a.login,
                name: a.name,
                owner: a.owner,
            });
        }
        let connections = conns
            .into_iter()
            .map(|(account, key, ip, since_ms, direct, _)| {
                let (login, name) = names.get(&key).cloned().unwrap_or_default();
                ConnView {
                    account,
                    login,
                    name,
                    on_relay: on_relay.contains(&key),
                    key,
                    ip: ip.to_string(),
                    since_ms,
                    direct,
                }
            })
            .collect();
        Ok(Snapshot {
            version: crate::version_text(),
            public_url: self.cfg.public_url.clone(),
            relay_url: self.info.relay_url.clone(),
            org: crate::auth::org_names(&self.provider.orgs()),
            orgs: {
                let members = self.db.org_members().unwrap_or_default();
                self.provider
                    .orgs()
                    .into_iter()
                    .map(|o| crate::admin::OrgView {
                        members: members.get(&o.id).copied().unwrap_or(0),
                        token: self.db.org_token(o.id).ok().flatten().is_some(),
                        staff: self
                            .db
                            .staff(o.id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|m| {
                                format!(
                                    "@{} ({})",
                                    m.account.login,
                                    if m.admin { "admin" } else { "inviter" }
                                )
                            })
                            .collect(),
                        id: o.id,
                        login: o.login,
                    })
                    .collect()
            },
            started_ms: self.started_ms,
            now_ms: crate::db::now_ms(),
            pending_logins: self.logins.locked().len(),
            relay_clients: on_relay.len(),
            accounts,
            connections,
            log: crate::logbuf::recent(),
            update: self.update_available.locked().clone(),
            bans: self.db.bans()?,
            stats: self.stats.view(
                self.devices_online(),
                crate::stats::system(&self.cfg.database),
            ),
        })
    }

    /// Deletes an account with its devices, keys and contacts, and cuts its
    /// devices off at once. Returns its login.
    fn delete_account_now(&self, account: u64, why: &str) -> Result<String> {
        let a = self
            .db
            .account(account)?
            .ok_or_else(|| anyhow!("no such account"))?;
        let contacts = self.db.contacts(account)?.0;
        let devices = self.db.devices(account)?;
        self.db.delete_account(account)?;
        for d in &devices {
            self.kick(&d.key, why);
        }
        for c in contacts {
            self.push_contacts(c.id);
        }
        Ok(a.login)
    }
}

/// What `remotesync-server backup` prints.
pub fn backup_message(b: &crate::db::Backup) -> String {
    let mut m = format!("Saved {} ({} records)", b.path.display(), b.records);
    if b.pruned > 0 {
        m += &format!("; deleted {} older backup(s)", b.pruned);
    }
    m
}
