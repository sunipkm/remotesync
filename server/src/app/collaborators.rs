//! Collaborators: invitations, and the list each account is sent.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{Account, Contact, Contacts, DeviceStatus, ServerMsg};
use remotesync_net::Locked;

use super::App;

impl App {
    /// `account` asks `login` to collaborate. Whether or not that person
    /// has signed in here, the answer is the same: an invitation that
    /// waits for them, so that inviting doesn't tell who uses the server.
    pub(super) async fn invite(&self, key: &str, account: u64, login: &str) -> Result<()> {
        use anyhow::Context as _;
        self.sponsor_device(account, key)?;
        let login = login.trim().trim_start_matches('@');
        if login.is_empty()
            || login.len() > 39
            || !login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("@{login} is not a GitHub username");
        }
        // With organizations, people talk within them: only someone who
        // shares one, or an Owner (whom anyone may reach, and who may reach
        // anyone). The answer is the same for anyone else, signed in or not.
        if !self.db.orgs()?.is_empty() {
            let mine: HashSet<u64> = self
                .db
                .memberships(account)?
                .into_iter()
                .map(|(o, _)| o)
                .collect();
            let i_own = self.db.account(account)?.is_some_and(|a| a.owner);
            let other = self
                .db
                .account_by_login(login)?
                .filter(|a| {
                    i_own
                        || a.owner
                        || self
                            .db
                            .memberships(a.id)
                            .is_ok_and(|m| m.iter().any(|(o, _)| mine.contains(o)))
                })
                .ok_or_else(|| {
                    anyhow!("@{login} is not a member of your organizations on this server")
                })?;
            self.db.invite(account, other.id)?;
            self.push_contacts(account);
            self.push_contacts(other.id);
            return Ok(());
        }
        let other = match self.db.account_by_login(login)? {
            Some(a) => a.id,
            None => {
                let token = self.db.gh_access(account)?;
                let user = self
                    .provider
                    .find_user(login, token.as_deref())
                    .await
                    .with_context(|| format!("could not look up @{login} on GitHub"))?
                    .ok_or_else(|| anyhow!("GitHub has no user @{login}"))?;
                // A login renamed since it signed in here: its account.
                match self.db.account(user.id)? {
                    Some(a) => a.id,
                    None => {
                        self.db.invite_unsigned(account, user.id, &user.login)?;
                        self.push_contacts(account);
                        return Ok(());
                    }
                }
            }
        };
        self.db.invite(account, other)?;
        self.push_contacts(account);
        self.push_contacts(other);
        Ok(())
    }

    /// `account` begins a conversation with `other`, both members of `org`.
    pub(super) fn converse(&self, key: &str, account: u64, other: u64, org: u64) -> Result<()> {
        self.sponsor_device(account, key)?;
        if Account::is_service(other) {
            bail!("A service account does not accept direct messages");
        }
        let o = self
            .db
            .orgs_of(account)?
            .into_iter()
            .find(|o| o.id == org)
            .ok_or_else(|| anyhow!("You are not a member of this organization"))?;
        if !self.db.orgs_of(other)?.iter().any(|x| x.id == org) {
            bail!("That account is not a member of {}", o.login);
        }
        if !o.settings.direct_messages {
            bail!(
                "In {}, members message each other by invitation only: add the member as a collaborator",
                o.login
            );
        }
        // Blocked: nothing happens, and the sender isn't told.
        if self.db.converse(account, other, org)? {
            self.push_contacts(account);
            self.push_contacts(other);
        }
        Ok(())
    }

    fn contacts_of(&self, account: u64) -> Result<Contacts> {
        let (accepted, invites_in, invites_out) = self.db.contacts(account)?;
        let orgs = self.db.contact_orgs(account)?;
        let mine: HashSet<u64> = self
            .db
            .memberships(account)?
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        let accepted = accepted
            .into_iter()
            .map(|a| -> Result<Contact> {
                let devices = self
                    .db
                    .devices(a.id)?
                    .into_iter()
                    .filter(|d| d.status == DeviceStatus::Approved)
                    // A managed device only if it has something for
                    // this person, and only their part of it.
                    .filter_map(|d| self.db.for_person(d, account))
                    .collect();
                // An Admin of an organization both belong to.
                let theirs = self.db.memberships(a.id)?;
                let mut admin = false;
                for (o, _) in theirs {
                    if mine.contains(&o) && self.db.org_roles(o, a.id)?.admin {
                        admin = true;
                        break;
                    }
                }
                Ok(Contact {
                    org: orgs.get(&a.id).copied(),
                    account: a,
                    devices: self.with_presence(devices),
                    admin,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Contacts {
            accepted,
            invites_in,
            invites_out,
            blocked: self.db.blocked(account)?,
        })
    }

    /// `a` and `b` no longer collaborate: each is taken out of the other's
    /// devices' capabilities, and both hear.
    pub(super) fn collaboration_ended(&self, a: u64, b: u64) {
        for (owner, person) in [(a, b), (b, a)] {
            match self.db.prune_person(owner, person) {
                Ok(true) => self.push_devices(owner),
                Ok(false) => {}
                Err(e) => log::error!("capabilities: {e:#}"),
            }
        }
        self.push_contacts(a);
        self.push_contacts(b);
    }

    pub(super) fn push_contacts(&self, account: u64) {
        self.send_contacts(account, true);
    }

    /// Sends `account` its collaborator list: always, or only if it
    /// differs from the one it was last sent.
    fn send_contacts(&self, account: u64, always: bool) {
        let contacts = match self.contacts_of(account) {
            Ok(c) => c,
            Err(e) => {
                log::error!("contacts: {e:#}");
                return;
            }
        };
        let text = serde_json::to_string(&contacts).unwrap_or_default();
        let same = self.sent_contacts.locked().get(&account) == Some(&text);
        if always || !same {
            self.sent_contacts.locked().insert(account, text);
            self.send_account(account, &ServerMsg::Contacts { contacts });
        }
    }

    /// Tells `account`'s contacts that its devices changed, each only if
    /// what it sees of them changed.
    pub(super) fn push_to_contacts(&self, account: u64) {
        if let Ok((accepted, _, _)) = self.db.contacts(account) {
            for a in accepted {
                self.send_contacts(a.id, false);
            }
        }
    }
}
