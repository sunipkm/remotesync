//! Collaborators: invitations, conversations through an organization, and
//! blocks.

use std::collections::HashMap;

use anyhow::{Result, bail};
use redb::ReadableDatabase;
use remotesync_coord::proto::Account;

use super::accounts::account_of;
use super::{
    ACCOUNTS, AccountRec, BLOCKS, BlockRec, CONTACTS, ContactRec, Db, INVITED, InvitedRec,
    MEMBERSHIPS, MemberRec, all, get, now_ms, put,
};

fn pair(x: u64, y: u64) -> String {
    let (a, b) = if x < y { (x, y) } else { (y, x) };
    format!("{a}:{b}")
}

pub(super) fn involves(pair: &str, account: u64) -> Option<u64> {
    let (a, b) = pair.split_once(':')?;
    let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
    if a == account {
        Some(b)
    } else if b == account {
        Some(a)
    } else {
        None
    }
}

impl Db {
    // ── contacts ──

    /// Invites `to` from `from`. If `to` had already invited `from`, the
    /// contact is accepted.
    /// `from` asks `to` to collaborate. If `to` blocked `from`, nothing
    /// happens (and `from` isn't told). Asking someone `from` blocked
    /// unblocks them.
    /// `from` invites a GitHub account that hasn't signed in yet: the
    /// invitation waits for it, listed under `login` until then.
    pub fn invite_unsigned(&self, from: u64, to: u64, login: &str) -> Result<()> {
        if self.account(to)?.is_some() {
            return self.invite(from, to);
        }
        self.write(|w| {
            put(
                &mut w.open_table(INVITED)?,
                &to.to_string(),
                &InvitedRec {
                    login: login.to_string(),
                },
            )
        })?;
        self.invite(from, to)
    }

    pub fn invite(&self, from: u64, to: u64) -> Result<()> {
        if from == to {
            bail!("that is your account");
        }
        let key = pair(from, to);
        self.write(|w| {
            let mut blocks = w.open_table(BLOCKS)?;
            if get::<BlockRec>(&blocks, &format!("{to}:{from}"))?.is_some() {
                return Ok(());
            }
            blocks.remove(format!("{from}:{to}").as_str())?;
            drop(blocks);
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                None => put(
                    &mut t,
                    &key,
                    &ContactRec {
                        inviter: from,
                        accepted: false,
                        created_ms: now_ms(),
                        org: None,
                    },
                ),
                Some(mut c) if !c.accepted && c.inviter != from => {
                    c.accepted = true;
                    put(&mut t, &key, &c)
                }
                // Begun through an organization: now it outlasts it.
                Some(mut c) if c.org.is_some() => {
                    c.org = None;
                    put(&mut t, &key, &c)
                }
                Some(_) => Ok(()),
            }
        })
    }

    /// `from` writes to `to`, a member of `org` too, without an
    /// invitation: they become collaborators, for as long as they share an
    /// organization. Nothing happens if `to` blocked `from` (`false`; `from`
    /// isn't told). Writing to someone `from` blocked unblocks them.
    pub fn converse(&self, from: u64, to: u64, org: u64) -> Result<bool> {
        if from == to {
            bail!("that is your account");
        }
        let key = pair(from, to);
        self.write(|w| {
            let mut blocks = w.open_table(BLOCKS)?;
            if get::<BlockRec>(&blocks, &format!("{to}:{from}"))?.is_some() {
                return Ok(false);
            }
            blocks.remove(format!("{from}:{to}").as_str())?;
            drop(blocks);
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                None => put(
                    &mut t,
                    &key,
                    &ContactRec {
                        inviter: from,
                        accepted: true,
                        created_ms: now_ms(),
                        org: Some(org),
                    },
                )?,
                // An invitation either way: accepted, and kept as one.
                Some(mut c) if !c.accepted => {
                    c.accepted = true;
                    put(&mut t, &key, &c)?;
                }
                Some(_) => {}
            }
            Ok(true)
        })
    }

    /// Ends `account`'s conversations begun through an organization with
    /// those it no longer shares one with; the others it shares one with
    /// are kept under that one. Returns whom it no longer collaborates with.
    pub fn prune_org_contacts(&self, account: u64) -> Result<Vec<u64>> {
        let members: Vec<(String, MemberRec)> = self.read_all::<MemberRec>(MEMBERSHIPS)?;
        let orgs_of = |a: u64| -> std::collections::HashSet<u64> {
            let prefix = format!("{a}:");
            members
                .iter()
                .filter_map(|(k, _)| k.strip_prefix(&prefix)?.parse().ok())
                .collect()
        };
        let mine = orgs_of(account);
        let mut ended = Vec::new();
        self.write(|w| {
            let mut t = w.open_table(CONTACTS)?;
            for (k, mut c) in all::<ContactRec>(&t)? {
                let (Some(org), Some(other)) = (c.org, involves(&k, account)) else {
                    continue;
                };
                let theirs = orgs_of(other);
                if mine.contains(&org) && theirs.contains(&org) {
                    continue;
                }
                match mine.intersection(&theirs).min() {
                    Some(&shared) => {
                        c.org = Some(shared);
                        put(&mut t, &k, &c)?;
                    }
                    None => {
                        t.remove(k.as_str())?;
                        ended.push(other);
                    }
                }
            }
            Ok(())
        })?;
        Ok(ended)
    }

    /// `account` answers an invitation from `from`.
    pub fn answer(&self, account: u64, from: u64, accept: bool) -> Result<bool> {
        let key = pair(account, from);
        self.write(|w| {
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                Some(mut c) if c.inviter == from && !c.accepted => {
                    if accept {
                        c.accepted = true;
                        put(&mut t, &key, &c)?;
                    } else {
                        t.remove(key.as_str())?;
                    }
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    /// `blocker` blocks `blocked`: their collaboration (or invitation, either
    /// way) ends, and `blocked`'s invitations are dropped from now on.
    pub fn block(&self, blocker: u64, blocked: u64) -> Result<()> {
        if blocker == blocked {
            bail!("that is your account");
        }
        self.write(|w| {
            if get::<AccountRec>(&w.open_table(ACCOUNTS)?, &blocked.to_string())?
                .is_some_and(|a| a.owner)
            {
                bail!("the server's Owners cannot be blocked");
            }
            w.open_table(CONTACTS)?
                .remove(pair(blocker, blocked).as_str())?;
            put(
                &mut w.open_table(BLOCKS)?,
                &format!("{blocker}:{blocked}"),
                &BlockRec { at_ms: now_ms() },
            )
        })
    }

    pub fn unblock(&self, blocker: u64, blocked: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(BLOCKS)?
                .remove(format!("{blocker}:{blocked}").as_str())?;
            Ok(())
        })
    }

    /// The accounts `account` blocked, by login.
    pub fn blocked(&self, account: u64) -> Result<Vec<Account>> {
        let r = self.0.begin_read()?;
        let accounts = r.open_table(ACCOUNTS)?;
        let mut out = Vec::new();
        for (k, _) in all::<BlockRec>(&r.open_table(BLOCKS)?)? {
            let Some((by, other)) = k.split_once(':') else {
                continue;
            };
            if by != account.to_string() {
                continue;
            }
            let Ok(other) = other.parse::<u64>() else {
                continue;
            };
            if let Some(a) = get::<AccountRec>(&accounts, &other.to_string())? {
                out.push(account_of(other, &a));
            }
        }
        out.sort_by(|x, y| x.login.cmp(&y.login));
        Ok(out)
    }

    pub fn remove_contact(&self, x: u64, y: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(CONTACTS)?.remove(pair(x, y).as_str())?;
            Ok(())
        })
    }

    pub fn are_contacts(&self, x: u64, y: u64) -> Result<bool> {
        Ok(self
            .read::<ContactRec>(CONTACTS, &pair(x, y))?
            .is_some_and(|c| c.accepted))
    }

    /// The collaborators of `account` begun through an organization, with
    /// that organization.
    pub fn contact_orgs(&self, account: u64) -> Result<HashMap<u64, u64>> {
        Ok(self
            .read_all::<ContactRec>(CONTACTS)?
            .into_iter()
            .filter_map(|(k, c)| Some((involves(&k, account)?, c.org?)))
            .collect())
    }

    /// (accepted, invites to `account`, invites from `account`).
    pub fn contacts(&self, account: u64) -> Result<(Vec<Account>, Vec<Account>, Vec<Account>)> {
        let r = self.0.begin_read()?;
        let accounts = r.open_table(ACCOUNTS)?;
        let invited = r.open_table(INVITED)?;
        let mut rows: Vec<(Account, ContactRec)> = Vec::new();
        for (k, c) in all::<ContactRec>(&r.open_table(CONTACTS)?)? {
            let Some(other) = involves(&k, account) else {
                continue;
            };
            if let Some(a) = get::<AccountRec>(&accounts, &other.to_string())? {
                rows.push((account_of(other, &a), c));
            } else if c.inviter == account
                && let Some(i) = get::<InvitedRec>(&invited, &other.to_string())?
            {
                // Invited before signing in: listed as any invitation.
                rows.push((
                    Account {
                        id: other,
                        login: i.login,
                        ..Default::default()
                    },
                    c,
                ));
            }
        }
        rows.sort_by(|x, y| x.0.login.cmp(&y.0.login));
        let (mut acc, mut inc, mut out) = (vec![], vec![], vec![]);
        for (a, c) in rows {
            if c.accepted {
                acc.push(a);
            } else if c.inviter == account {
                out.push(a);
            } else {
                inc.push(a);
            }
        }
        Ok((acc, inc, out))
    }
}
