//! Accounts: people (from GitHub) and service accounts, their settings,
//! the Owners, and bans.

use anyhow::{Result, bail};
use remotesync_coord::proto::{Account, SERVICE_BASE};
use serde::{Deserialize, Serialize};

use super::contacts::involves;
use super::{
    ACCOUNTS, AccountRec, BANS, BLOCKS, BanRec, BlockRec, CONTACTS, ContactRec, DEVICES, Db,
    DeviceRec, INVITED, KEYS, KeyRec, MEMBERSHIPS, MemberRec, REQUESTS, ROLES, RequestRec, RoleRec,
    SESSIONS, SessionRec, all, get, now_ms, put, remove_where,
};

/// An account due a membership re-check.
pub struct ToCheck {
    pub id: u64,
    pub token: crate::auth::GhToken,
    /// When membership was last confirmed.
    pub checked_ms: i64,
}

/// An account the administrator banned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ban {
    pub id: u64,
    pub login: String,
    pub at_ms: i64,
}

fn set_gh(a: &mut AccountRec, gh: &crate::auth::GhToken) {
    a.gh_token = Some(gh.access.clone());
    a.gh_refresh = gh.refresh.clone();
    a.gh_expires_ms = gh.expires_ms;
}

pub(super) fn account_of(id: u64, a: &AccountRec) -> Account {
    Account {
        id,
        login: a.login.clone(),
        name: a.display_name.clone().or_else(|| a.name.clone()),
        owner: a.owner,
        busy_until_ms: a.busy_until_ms.filter(|t| *t > now_ms()),
        busy_reason: a
            .busy_reason
            .clone()
            .filter(|_| a.busy_until_ms.is_some_and(|t| t > now_ms())),
    }
}

impl Db {
    /// Records a sign-in: the account, and its new GitHub token if any (else
    /// the stored one stays).
    pub fn upsert_account(&self, a: &Account, gh: Option<&crate::auth::GhToken>) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = a.id.to_string();
            let now = now_ms();
            let mut rec = match get::<AccountRec>(&t, &key)? {
                Some(old) => AccountRec {
                    login: a.login.clone(),
                    name: a.name.clone(),
                    checked_ms: now,
                    ..old
                },
                None => AccountRec {
                    login: a.login.clone(),
                    name: a.name.clone(),
                    display_name: None,
                    gh_token: None,
                    gh_refresh: None,
                    gh_expires_ms: None,
                    created_ms: now,
                    checked_ms: now,
                    tried_ms: 0,
                    owner: false,
                    away_minutes: None,
                    busy_until_ms: None,
                    busy_reason: None,
                },
            };
            if let Some(gh) = gh {
                set_gh(&mut rec, gh);
            }
            put(&mut t, &key, &rec)?;
            drop(t);
            w.open_table(INVITED)?.remove(key.as_str())?;
            Ok(())
        })
    }

    /// An account's GitHub token, while it is valid (for looking users up
    /// on its behalf).
    pub fn gh_access(&self, id: u64) -> Result<Option<String>> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .filter(|a| a.gh_expires_ms.is_none_or(|e| e > now_ms() + 60_000))
            .and_then(|a| a.gh_token))
    }

    /// Stores a renewed GitHub token for an account.
    pub fn set_gh_token(&self, id: u64, gh: &crate::auth::GhToken) -> Result<()> {
        self.update_account(id, |a| set_gh(a, gh))
    }

    /// Forgets an account's GitHub token (GitHub rejects it): not re-checked
    /// until it signs in again.
    pub fn clear_gh_token(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| {
            a.gh_token = None;
            a.gh_refresh = None;
            a.gh_expires_ms = None;
        })
    }

    /// Notes that a re-check was tried now.
    pub fn mark_tried(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| a.tried_ms = now_ms())
    }

    /// Sets when membership was last confirmed (for tests: an old check).
    #[doc(hidden)]
    pub fn set_checked_ms(&self, id: u64, ms: i64) -> Result<()> {
        self.update_account(id, |a| a.checked_ms = ms)
    }

    fn update_account(&self, id: u64, f: impl FnOnce(&mut AccountRec)) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = id.to_string();
            if let Some(mut a) = get::<AccountRec>(&t, &key)? {
                f(&mut a);
                put(&mut t, &key, &a)?;
            }
            Ok(())
        })
    }

    /// The account's away time, in minutes.
    pub fn away_minutes(&self, id: u64) -> Result<u32> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .and_then(|a| a.away_minutes)
            .unwrap_or(remotesync_coord::proto::AWAY_MINUTES))
    }

    /// The account's Do not disturb (its end, ahead, and reason).
    pub fn busy(&self, id: u64) -> Result<(Option<i64>, Option<String>)> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .filter(|a| a.busy_until_ms.is_some_and(|t| t > now_ms()))
            .map(|a| (a.busy_until_ms, a.busy_reason))
            .unwrap_or_default())
    }

    pub fn set_busy(&self, id: u64, until: Option<i64>, reason: Option<String>) -> Result<()> {
        self.update_account(id, |a| {
            a.busy_until_ms = until;
            a.busy_reason = reason.filter(|_| until.is_some());
        })
    }

    /// Sets the account's display name, or clears it (`None`).
    pub fn set_display_name(&self, id: u64, name: Option<String>) -> Result<()> {
        self.update_account(id, |a| a.display_name = name)
    }

    /// The account's display name as set, and its GitHub profile name.
    pub fn names(&self, id: u64) -> Result<(Option<String>, Option<String>)> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .map(|a| (a.display_name, a.name))
            .unwrap_or_default())
    }

    pub fn set_away_minutes(&self, id: u64, minutes: u32) -> Result<()> {
        self.update_account(id, |a| a.away_minutes = Some(minutes))
    }

    pub fn account(&self, id: u64) -> Result<Option<Account>> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .map(|a| account_of(id, &a)))
    }

    /// The account with this login, or this ID. A GitHub login and a
    /// service account's name can be the same: then only the ID will do.
    pub fn account_by_login(&self, login: &str) -> Result<Option<Account>> {
        let all = self.read_all::<AccountRec>(ACCOUNTS)?;
        if let Some((k, a)) = all.iter().find(|(k, _)| k.as_str() == login) {
            return Ok(k.parse().ok().map(|id| account_of(id, a)));
        }
        let mut found = all
            .iter()
            .filter(|(_, a)| a.login.eq_ignore_ascii_case(login))
            .filter_map(|(k, a)| Some(account_of(k.parse().ok()?, a)));
        let first = found.next();
        if found.next().is_some() {
            bail!("more than one account is named @{login}; give its ID instead");
        }
        Ok(first)
    }

    /// Makes a service account: no GitHub, its devices sign in only with
    /// enrollment keys the administrator creates. `name` is its login.
    pub fn create_service_account(&self, name: &str) -> Result<Account> {
        let name = name.trim().trim_start_matches('@');
        if !(3..=39).contains(&name.len())
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            bail!("a service account's name must be 3 to 39 letters, digits, '-', '_' or '.'");
        }
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let all = all::<AccountRec>(&t)?;
            if all.iter().any(|(_, a)| a.login.eq_ignore_ascii_case(name)) {
                bail!("an account named @{name} already exists");
            }
            let id = all
                .iter()
                .filter_map(|(k, _)| k.parse::<u64>().ok())
                .filter(|&id| Account::is_service(id))
                .max()
                .map_or(SERVICE_BASE, |m| m + 1);
            let now = now_ms();
            put(
                &mut t,
                &id.to_string(),
                &AccountRec {
                    login: name.into(),
                    name: None,
                    display_name: None,
                    gh_token: None,
                    gh_refresh: None,
                    gh_expires_ms: None,
                    created_ms: now,
                    checked_ms: now,
                    tried_ms: 0,
                    owner: false,
                    away_minutes: None,
                    busy_until_ms: None,
                    busy_reason: None,
                },
            )?;
            Ok(Account {
                id,
                login: name.into(),
                ..Default::default()
            })
        })
    }

    pub fn accounts(&self) -> Result<Vec<(Account, usize)>> {
        let devices = self.read_all::<DeviceRec>(DEVICES)?;
        let mut out: Vec<(Account, usize)> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter_map(|(k, a)| {
                let id: u64 = k.parse().ok()?;
                let n = devices.iter().filter(|(_, d)| d.account == id).count();
                Some((account_of(id, &a), n))
            })
            .collect();
        out.sort_by(|x, y| x.0.login.cmp(&y.0.login));
        Ok(out)
    }

    /// Accounts whose stored GitHub token should be re-checked.
    /// Those last confirmed before `older_than_ms`, and not tried since
    /// `tried_before_ms`.
    pub fn accounts_to_check(
        &self,
        older_than_ms: i64,
        tried_before_ms: i64,
    ) -> Result<Vec<ToCheck>> {
        Ok(self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter(|(_, a)| a.checked_ms < older_than_ms && a.tried_ms < tried_before_ms)
            .filter_map(|(k, a)| {
                Some(ToCheck {
                    id: k.parse().ok()?,
                    token: crate::auth::GhToken {
                        access: a.gh_token?,
                        refresh: a.gh_refresh,
                        expires_ms: a.gh_expires_ms,
                    },
                    checked_ms: a.checked_ms,
                })
            })
            .collect())
    }

    pub fn mark_checked(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| {
            a.checked_ms = now_ms();
            a.tried_ms = a.checked_ms;
        })
    }

    /// Deletes an account with its devices, sessions, keys and contacts.
    pub fn delete_account(&self, id: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(ACCOUNTS)?.remove(id.to_string().as_str())?;
            remove_where::<DeviceRec>(&mut w.open_table(DEVICES)?, |_, d| d.account == id)?;
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.account == id)?;
            remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |_, k| k.account == id)?;
            remove_where::<ContactRec>(&mut w.open_table(CONTACTS)?, |k, _| {
                involves(k, id).is_some()
            })?;
            remove_where::<BlockRec>(&mut w.open_table(BLOCKS)?, |k, _| involves(k, id).is_some())?;
            w.open_table(INVITED)?.remove(id.to_string().as_str())?;
            let suffix = format!(":{id}");
            remove_where::<RoleRec>(&mut w.open_table(ROLES)?, |k, _| k.ends_with(&suffix))?;
            remove_where::<RequestRec>(&mut w.open_table(REQUESTS)?, |_, r| r.from == id)?;
            let prefix = format!("{id}:");
            remove_where::<MemberRec>(&mut w.open_table(MEMBERSHIPS)?, |k, _| {
                k.starts_with(&prefix)
            })?;
            Ok(())
        })
    }

    // ── owners ──

    /// Makes an account one of the server's Owners, or no longer. That
    /// lifts every block against it: Owners can't be blocked.
    pub fn set_owner(&self, id: u64, owner: bool) -> Result<Account> {
        // Owners are people to reach out to; a service account is machines.
        if owner && Account::is_service(id) {
            bail!("a service account cannot be an Owner");
        }
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = id.to_string();
            let Some(mut rec) = get::<AccountRec>(&t, &key)? else {
                bail!("no such account");
            };
            rec.owner = owner;
            put(&mut t, &key, &rec)?;
            if owner {
                let suffix = format!(":{id}");
                remove_where::<BlockRec>(&mut w.open_table(BLOCKS)?, |k, _| k.ends_with(&suffix))?;
            }
            Ok(account_of(id, &rec))
        })
    }

    /// The server's Owners, by login.
    pub fn owners(&self) -> Result<Vec<Account>> {
        let mut list: Vec<Account> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter(|(_, a)| a.owner)
            .filter_map(|(k, a)| Some(account_of(k.parse().ok()?, &a)))
            .collect();
        list.sort_by(|x, y| x.login.cmp(&y.login));
        Ok(list)
    }

    // ── bans ──

    /// Records a ban (the caller deletes the account itself).
    pub fn ban(&self, id: u64, login: &str) -> Result<()> {
        self.write(|w| {
            put(
                &mut w.open_table(BANS)?,
                &id.to_string(),
                &BanRec {
                    login: login.into(),
                    at_ms: now_ms(),
                },
            )
        })
    }

    /// Lifts a ban; false if there wasn't one.
    pub fn unban(&self, id: u64) -> Result<bool> {
        self.write(|w| {
            Ok(w.open_table(BANS)?
                .remove(id.to_string().as_str())?
                .is_some())
        })
    }

    pub fn is_banned(&self, id: u64) -> Result<bool> {
        Ok(self.read::<BanRec>(BANS, &id.to_string())?.is_some())
    }

    /// Banned accounts, newest first.
    pub fn bans(&self) -> Result<Vec<Ban>> {
        let mut list: Vec<Ban> = self
            .read_all::<BanRec>(BANS)?
            .into_iter()
            .filter_map(|(k, b)| {
                Some(Ban {
                    id: k.parse().ok()?,
                    login: b.login,
                    at_ms: b.at_ms,
                })
            })
            .collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.at_ms));
        Ok(list)
    }
}
