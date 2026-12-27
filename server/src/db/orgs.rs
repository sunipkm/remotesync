//! Organizations on the server: their settings, members, roles and
//! directory.

use std::collections::HashMap;

use anyhow::{Result, bail};
use remotesync_coord::proto::Account;

use super::accounts::account_of;
use super::{
    ACCOUNTS, AccountRec, Db, MEMBERSHIPS, MemberRec, ORGS, OrgRec, REQUESTS, ROLES, RequestRec,
    RoleRec, get, now_ms, put, remove_where,
};

/// An account's roles in one organization.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrgRoles {
    pub member: bool,
    /// A GitHub owner of it, appointed Admin, or an Owner of the server.
    pub admin: bool,
    pub inviter: bool,
    /// A GitHub owner of it: an Admin that can't be removed here.
    pub github_owner: bool,
}

impl OrgRoles {
    /// Decides invitation requests, and invites without vetting.
    pub fn vets(&self) -> bool {
        self.admin || self.inviter
    }
}

/// Members listed on one page of a directory.
pub const DIRECTORY_PAGE: usize = 50;

fn membership_key(account: u64, org: u64) -> String {
    format!("{account}:{org}")
}

impl Db {
    /// The organizations on this server.
    pub fn orgs(&self) -> Result<Vec<crate::auth::Org>> {
        Ok(self
            .read_all::<OrgRec>(ORGS)?
            .into_iter()
            .filter_map(|(k, o)| {
                Some(crate::auth::Org {
                    id: k.parse().ok()?,
                    login: o.login,
                })
            })
            .collect())
    }

    /// Adds an organization (or renames it, if its ID is there already).
    pub fn add_org(&self, org: &crate::auth::Org) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = org.id.to_string();
            let old = get::<OrgRec>(&t, &key)?;
            put(
                &mut t,
                &key,
                &OrgRec {
                    login: org.login.clone(),
                    added_ms: old.as_ref().map_or_else(now_ms, |o| o.added_ms),
                    settings: old.as_ref().map(|o| o.settings.clone()).unwrap_or_default(),
                    token: old.and_then(|o| o.token),
                },
            )
        })
    }

    /// Removes an organization and its memberships. Returns the accounts that
    /// were its members.
    pub fn remove_org(&self, id: u64) -> Result<Vec<u64>> {
        let members: Vec<u64> = self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| {
                let (account, org) = k.split_once(':')?;
                (org.parse::<u64>().ok()? == id).then(|| account.parse().ok())?
            })
            .collect();
        self.write(|w| {
            w.open_table(ORGS)?.remove(id.to_string().as_str())?;
            let suffix = format!(":{id}");
            remove_where::<MemberRec>(&mut w.open_table(MEMBERSHIPS)?, |k, _| {
                k.ends_with(&suffix)
            })?;
            let prefix = format!("{id}:");
            remove_where::<RoleRec>(&mut w.open_table(ROLES)?, |k, _| k.starts_with(&prefix))?;
            remove_where::<RequestRec>(&mut w.open_table(REQUESTS)?, |_, r| r.org == id)?;
            Ok(())
        })?;
        Ok(members)
    }

    /// Records what checking an account's memberships found: a membership is
    /// kept or added where found, and removed where GitHub says it ended; one
    /// that couldn't be checked stays as it was.
    pub fn set_memberships(&self, account: u64, checks: &[crate::auth::OrgCheck]) -> Result<()> {
        use crate::auth::Membership;
        self.write(|w| {
            let mut t = w.open_table(MEMBERSHIPS)?;
            for c in checks.iter().filter(|c| c.org != 0) {
                let key = membership_key(account, c.org);
                match &c.membership {
                    Membership::Member => put(
                        &mut t,
                        &key,
                        &MemberRec {
                            owner: c.owner,
                            checked_ms: now_ms(),
                        },
                    )?,
                    Membership::NotMember(_) => {
                        t.remove(key.as_str())?;
                    }
                    Membership::BadToken | Membership::Unknown => {}
                }
            }
            Ok(())
        })
    }

    /// An account's memberships: each organization's ID, and whether it is
    /// an owner there.
    pub fn memberships(&self, account: u64) -> Result<Vec<(u64, bool)>> {
        let prefix = format!("{account}:");
        Ok(self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, m)| Some((k.strip_prefix(&prefix)?.parse().ok()?, m.owner)))
            .collect())
    }

    /// Changes an organization's settings.
    pub fn set_org_settings(
        &self,
        id: u64,
        settings: &remotesync_coord::proto::OrgSettings,
    ) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = id.to_string();
            let Some(mut o) = get::<OrgRec>(&t, &key)? else {
                bail!("no such organization");
            };
            o.settings = settings.clone();
            put(&mut t, &key, &o)
        })
    }

    /// The organizations the account belongs to, with its role and their
    /// settings, by login.
    pub fn orgs_of(&self, account: u64) -> Result<Vec<remotesync_coord::proto::Org>> {
        let orgs: HashMap<String, OrgRec> = self.read_all::<OrgRec>(ORGS)?.into_iter().collect();
        let mut out = Vec::new();
        for (id, _) in self.memberships(account)? {
            let Some(o) = orgs.get(&id.to_string()) else {
                continue;
            };
            let r = self.org_roles(id, account)?;
            out.push(remotesync_coord::proto::Org {
                id,
                login: o.login.clone(),
                admin: r.admin,
                inviter: r.inviter,
                invites: o.token.is_some(),
                settings: o.settings.clone(),
                staff: if r.admin { self.staff(id)? } else { Vec::new() },
            });
        }
        out.sort_by_key(|o| o.login.to_lowercase());
        Ok(out)
    }

    /// An account's roles in organization `org`.
    pub fn org_roles(&self, org: u64, account: u64) -> Result<OrgRoles> {
        let membership = self.read::<MemberRec>(MEMBERSHIPS, &format!("{account}:{org}"))?;
        let role = self
            .read::<RoleRec>(ROLES, &format!("{org}:{account}"))?
            .map(|r| r.role);
        let owner = self
            .read::<AccountRec>(ACCOUNTS, &account.to_string())?
            .is_some_and(|a| a.owner);
        let github_owner = membership.as_ref().is_some_and(|m| m.owner);
        use remotesync_coord::proto::OrgRole;
        Ok(OrgRoles {
            member: membership.is_some(),
            admin: github_owner || owner || role == Some(OrgRole::Admin),
            inviter: role == Some(OrgRole::Inviter),
            github_owner,
        })
    }

    /// An organization's members who are Admins or Inviters, by login.
    pub fn staff(&self, org: u64) -> Result<Vec<remotesync_coord::proto::Member>> {
        let mut out = Vec::new();
        for id in self.members_of(org)? {
            let r = self.org_roles(org, id)?;
            if !r.vets() {
                continue;
            }
            if let Some(a) = self.account(id)? {
                out.push(remotesync_coord::proto::Member {
                    account: a,
                    admin: r.admin,
                    inviter: r.inviter,
                });
            }
        }
        out.sort_by_key(|m| m.account.login.to_lowercase());
        Ok(out)
    }

    /// Gives `account`, a member of `org`, a role there, or none; `by`
    /// appoints it (0: the server's administrator).
    pub fn set_role(
        &self,
        org: u64,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
        by: u64,
    ) -> Result<()> {
        let r = self.org_roles(org, account)?;
        if !r.member {
            bail!("not a member of this organization");
        }
        if r.github_owner && role != Some(remotesync_coord::proto::OrgRole::Admin) {
            bail!("an owner of the organization on GitHub is always one of its Admins");
        }
        let key = format!("{org}:{account}");
        self.write(|w| {
            let mut t = w.open_table(ROLES)?;
            match role {
                Some(role) => put(
                    &mut t,
                    &key,
                    &RoleRec {
                        role,
                        by,
                        at_ms: now_ms(),
                    },
                ),
                None => {
                    t.remove(key.as_str())?;
                    Ok(())
                }
            }
        })
    }

    /// Who decides `org`'s invitation requests: its Admins and Inviters
    /// among its members, or the server's Owners when there are none.
    pub fn approvers(&self, org: u64) -> Result<Vec<u64>> {
        let staff: Vec<u64> = self.staff(org)?.into_iter().map(|m| m.account.id).collect();
        if !staff.is_empty() {
            return Ok(staff);
        }
        Ok(self.owners()?.into_iter().map(|a| a.id).collect())
    }

    /// Keeps (or with `None`, forgets) the token that invites members to
    /// `org`.
    pub fn set_org_token(&self, org: u64, token: Option<String>) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = org.to_string();
            let Some(mut o) = get::<OrgRec>(&t, &key)? else {
                bail!("no such organization");
            };
            o.token = token;
            put(&mut t, &key, &o)
        })
    }

    /// `org`'s login and invitation token, if it has one.
    pub fn org_token(&self, org: u64) -> Result<Option<(String, String)>> {
        Ok(self
            .read::<OrgRec>(ORGS, &org.to_string())?
            .and_then(|o| Some((o.login, o.token?))))
    }

    /// The accounts recorded as members of organization `org`.
    pub fn members_of(&self, org: u64) -> Result<Vec<u64>> {
        let suffix = format!(":{org}");
        Ok(self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| k.strip_suffix(&suffix)?.parse().ok())
            .collect())
    }

    /// Page `page` of organization `org`'s directory: its members (service
    /// accounts aside) whose login or name holds `query`, by login; and
    /// whether more follow.
    pub fn directory(
        &self,
        org: u64,
        query: &str,
        page: u32,
    ) -> Result<(Vec<remotesync_coord::proto::Member>, bool)> {
        let suffix = format!(":{org}");
        let query = query.trim().to_lowercase();
        let members: std::collections::HashSet<u64> = self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| k.strip_suffix(&suffix)?.parse().ok())
            .collect();
        let mut found: Vec<remotesync_coord::proto::Member> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter_map(|(k, a)| {
                let id: u64 = k.parse().ok()?;
                if !members.contains(&id) || Account::is_service(id) {
                    return None;
                }
                let matches = query.is_empty()
                    || a.login.to_lowercase().contains(&query)
                    || a.name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&query));
                matches.then(|| remotesync_coord::proto::Member {
                    account: account_of(id, &a),
                    admin: false,
                    inviter: false,
                })
            })
            .collect();
        found.sort_by_key(|m| m.account.login.to_lowercase());
        for m in &mut found {
            let r = self.org_roles(org, m.account.id)?;
            m.admin = r.admin;
            m.inviter = r.inviter;
        }
        let skip = (page as usize).saturating_mul(DIRECTORY_PAGE);
        let more = found.len() > skip.saturating_add(DIRECTORY_PAGE);
        Ok((
            found.into_iter().skip(skip).take(DIRECTORY_PAGE).collect(),
            more,
        ))
    }

    /// How many accounts are members of each organization, by its ID.
    pub fn org_members(&self) -> Result<HashMap<u64, usize>> {
        let mut out = HashMap::new();
        for (k, _) in self.read_all::<MemberRec>(MEMBERSHIPS)? {
            if let Some(org) = k.split_once(':').and_then(|(_, o)| o.parse::<u64>().ok()) {
                *out.entry(org).or_insert(0) += 1;
            }
        }
        Ok(out)
    }
}
