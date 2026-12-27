//! Organizations: the list the server checks against, their roles,
//! settings and directory, and invitations into them.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{Account, ServerMsg};

use super::App;

impl App {
    /// The organizations: the server's records, and the one in
    /// `[github] org` while GitHub hasn't been asked its ID (checked by its
    /// login meanwhile, so that sign-in stays limited).
    pub fn load_orgs(&self) -> Result<Vec<crate::auth::Org>> {
        let mut orgs = self.db.orgs()?;
        if let Some(login) = self.cfg.github.as_ref().and_then(|g| g.org.clone())
            && !orgs.iter().any(|o| o.login.eq_ignore_ascii_case(&login))
        {
            orgs.push(crate::auth::Org { id: 0, login });
        }
        self.provider.set_orgs(orgs.clone());
        Ok(orgs)
    }

    /// Looks up on GitHub the organizations known by login only (the one in
    /// `[github] org`, the first time), and records them. Whether any is
    /// left to look up.
    pub async fn resolve_orgs(&self) -> bool {
        let pending: Vec<crate::auth::Org> = self
            .provider
            .orgs()
            .into_iter()
            .filter(|o| o.id == 0)
            .collect();
        let mut left = false;
        for o in pending {
            match self.provider.find_org(&o.login).await {
                Ok(found) => {
                    log::info!("organization {} (ID {}) recorded", found.login, found.id);
                    if let Err(e) = self.db.add_org(&found) {
                        log::warn!("recording organization {}: {e:#}", found.login);
                        left = true;
                    }
                }
                Err(e) => {
                    log::warn!("looking up organization {} on GitHub: {e:#}", o.login);
                    left = true;
                }
            }
        }
        if let Err(e) = self.load_orgs() {
            log::warn!("organizations: {e:#}");
        }
        left
    }

    /// Adds the organization with this GitHub login: its members may sign in.
    pub async fn add_org(&self, login: &str) -> Result<String> {
        let had = self.db.orgs()?;
        let org = self.provider.find_org(login.trim()).await?;
        if had.iter().any(|o| o.id == org.id) {
            bail!("{} is already on this server", org.login);
        }
        self.db.add_org(&org)?;
        self.load_orgs()?;
        // Accounts already here may belong to it: their memberships are
        // checked now (not at the next periodic check), and their devices
        // hear.
        let found = self.check_all(org.id).await;
        let mut msg = format!(
            "Added {} (GitHub ID {}). Its members may sign in immediately; {found} account(s) on this server are members.",
            org.login, org.id
        );
        if had.is_empty()
            && self
                .cfg
                .github
                .as_ref()
                .and_then(|g| g.org.as_ref())
                .is_none()
        {
            msg.push_str(
                " Sign-in is now limited to members of the organizations. Accounts that signed in \
                 earlier have no token for checking their membership: revoke those that \
                 should not remain (remotesync-server revoke LOGIN), so that they must sign in again.",
            );
        }
        Ok(msg)
    }

    /// Removes the organization with this login: accounts left without any
    /// membership are signed out (none, if no organization is left: anyone
    /// may then sign in).
    pub(super) fn remove_org(&self, login: &str) -> Result<String> {
        let org = self
            .db
            .orgs()?
            .into_iter()
            .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
            .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
        let members = self.db.remove_org(org.id)?;
        let orgs = self.load_orgs()?;
        for &account in &members {
            self.memberships_changed(account);
        }
        if orgs.is_empty() {
            return Ok(format!(
                "Removed {}. No organization is left: any GitHub user may sign in.",
                org.login
            ));
        }
        let mut ended = 0;
        for account in members {
            if self.db.memberships(account)?.is_empty() {
                self.revoke_account(
                    account,
                    "The account's organization was removed from this server.",
                )?;
                ended += 1;
            }
        }
        Ok(format!(
            "Removed {}; signed out {ended} account(s) without another organization.",
            org.login
        ))
    }

    /// The account's memberships changed: its devices hear, and the
    /// conversations it began through an organization it no longer shares
    /// with the other person end.
    pub(super) fn memberships_changed(&self, account: u64) {
        self.push_orgs(account);
        self.push_requests(account);
        match self.db.prune_org_contacts(account) {
            Ok(ended) => {
                for other in ended {
                    log::info!(
                        "accounts {account} and {other}: no organization in common any more"
                    );
                    self.collaboration_ended(account, other);
                }
            }
            Err(e) => {
                log::warn!("account {account}: its conversations through organizations: {e:#}")
            }
        }
    }

    /// The invitation requests `account` decides and asked for, to each of
    /// its connections.
    pub(super) fn push_requests(&self, account: u64) {
        match self.db.requests_for(account) {
            Ok((to_decide, mine)) => {
                self.send_account(account, &ServerMsg::Requests { to_decide, mine })
            }
            Err(e) => log::warn!("account {account}: its invitation requests: {e:#}"),
        }
    }

    /// `org`'s requests changed: its approvers and the members who asked
    /// hear.
    fn push_org_requests(&self, org: u64) {
        match self.db.request_audience(org) {
            Ok(list) => {
                for a in list {
                    self.push_requests(a);
                }
            }
            Err(e) => log::warn!("organization {org}: its invitation requests: {e:#}"),
        }
    }

    /// An Admin of `org` (or the server's administrator, `by` 0) gives
    /// `account` a role there, or none.
    pub fn set_role(
        &self,
        by: u64,
        org: u64,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
    ) -> Result<()> {
        if by != 0 && !self.db.org_roles(org, by)?.admin {
            bail!("Changing an organization's roles requires the Admin role");
        }
        if Account::is_service(account) {
            bail!("A service account has no role in an organization");
        }
        self.db.set_role(org, account, role, by)?;
        log::info!("organization {org}: account {account} made {role:?} by {by}");
        for member in self.db.members_of(org)? {
            self.push_orgs(member);
        }
        self.push_org_requests(org);
        self.push_to_contacts(account);
        Ok(())
    }

    /// `account` invites `invitee` to `org`: sent to GitHub at once, or
    /// (`true`) a request waiting for vetting.
    pub(super) async fn invite_member(
        &self,
        key: &str,
        account: u64,
        org: u64,
        invitee: &str,
    ) -> Result<bool> {
        self.sponsor_device(account, key)?;
        let invitee = invitee.trim().trim_start_matches('@').to_string();
        let email = invitee.contains('@');
        let valid = if email {
            invitee.len() <= 254 && !invitee.contains(char::is_whitespace) && invitee.contains('.')
        } else {
            !invitee.is_empty()
                && invitee.len() <= 39
                && invitee
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        if !valid {
            bail!("“{invitee}” is not a GitHub username or an email address");
        }
        let roles = self.db.org_roles(org, account)?;
        let o = self
            .db
            .orgs_of(account)?
            .into_iter()
            .find(|o| o.id == org)
            .filter(|_| roles.member)
            .ok_or_else(|| anyhow!("You are not a member of this organization"))?;
        let Some((login, token)) = self.db.org_token(org)? else {
            bail!(
                "{} does not accept invitations from RemoteSync: the server has no token for the organization",
                o.login
            );
        };
        if o.settings.vetted && !roles.vets() {
            let id = self.db.add_request(org, account, &invitee)?;
            log::info!(
                "organization {login}: request {id} by account {account} to invite {invitee}"
            );
            self.push_org_requests(org);
            return Ok(true);
        }
        self.provider
            .invite_to_org(&token, &login, &invitee)
            .await?;
        log::info!("organization {login}: account {account} invited {invitee}");
        Ok(false)
    }

    /// An Admin or Inviter decides request `id`. The first decision holds.
    pub(super) async fn decide(
        &self,
        key: &str,
        account: u64,
        id: u64,
        approve: bool,
    ) -> Result<()> {
        self.sponsor_device(account, key)?;
        let org = self
            .db
            .request_org(id)?
            .ok_or_else(|| anyhow!("no such request"))?;
        if !self.db.approvers(org)?.contains(&account) {
            bail!(
                "Deciding an organization's invitation requests requires the Admin or Inviter role"
            );
        }
        let d = self.db.decide(id, account, approve);
        let d = match d {
            Ok(d) => d,
            Err(e) => {
                // Decided by someone else first: their lists are up to date.
                self.push_requests(account);
                return Err(e);
            }
        };
        log::info!(
            "organization {org}: request {id} {} by account {account}",
            if approve { "approved" } else { "declined" }
        );
        let mut outcome = Ok(());
        if approve {
            let sent = match self.db.org_token(d.org)? {
                Some((login, token)) => {
                    self.provider
                        .invite_to_org(&token, &login, &d.invitee)
                        .await
                }
                None => Err(anyhow!(
                    "the server no longer has a token for this organization"
                )),
            };
            if let Err(e) = sent {
                let why = format!("{e:#}");
                self.db.request_failed(id, &why)?;
                outcome = Err(anyhow!("{why}"));
            }
        }
        self.push_org_requests(d.org);
        outcome
    }

    /// Expires requests left undecided too long (hourly).
    pub fn expire_requests(&self) {
        match self.db.expire_requests() {
            Ok(expired) => {
                let orgs: HashSet<u64> = expired.iter().map(|(o, _)| *o).collect();
                for org in orgs {
                    self.push_org_requests(org);
                }
            }
            Err(e) => log::warn!("expiring invitation requests: {e:#}"),
        }
    }

    /// The server's administrator keeps (or forgets) `org`'s invitation
    /// token, after checking it with GitHub.
    pub async fn set_org_token(&self, login: &str, token: Option<String>) -> Result<String> {
        let org = self
            .db
            .orgs()?
            .into_iter()
            .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
            .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
        let msg = match &token {
            Some(t) => {
                let owner = self.provider.check_org_token(t, &org.login).await?;
                format!(
                    "Stored a token of @{owner} for {}. Its members may invite others from the app.",
                    org.login
                )
            }
            None => format!(
                "Deleted the token for {}. Invitations from the app are disabled.",
                org.login
            ),
        };
        self.db.set_org_token(org.id, token)?;
        for member in self.db.members_of(org.id)? {
            self.push_orgs(member);
        }
        log::info!("admin: {}", msg);
        Ok(msg)
    }

    /// The account's organizations, to each of its connections.
    pub(super) fn push_orgs(&self, account: u64) {
        match self.db.orgs_of(account) {
            Ok(orgs) => self.send_account(account, &ServerMsg::Orgs { orgs }),
            Err(e) => log::warn!("account {account}: its organizations: {e:#}"),
        }
    }

    /// Answers a directory search from `account` (see
    /// [`ClientMsg::Directory`](remotesync_coord::proto::ClientMsg::Directory)): for its members, or only its owners if so
    /// set; never from a managed device.
    pub(super) fn directory(
        &self,
        account: u64,
        user_device: bool,
        org: u64,
        query: &str,
        page: u32,
    ) -> ServerMsg {
        let answer = (|| {
            if !user_device {
                bail!("A managed device has no directory");
            }
            let o = self
                .db
                .orgs_of(account)?
                .into_iter()
                .find(|o| o.id == org)
                .ok_or_else(|| anyhow!("You are not a member of this organization"))?;
            if o.settings.directory_for_admins && !o.admin {
                bail!(
                    "Viewing the directory of {} requires the Admin role",
                    o.login
                );
            }
            self.db.directory(org, query, page)
        })();
        match answer {
            Ok((members, more)) => ServerMsg::Directory {
                id: 0,
                members,
                more,
                error: None,
            },
            Err(e) => ServerMsg::Directory {
                id: 0,
                members: Vec::new(),
                more: false,
                error: Some(format!("{e:#}")),
            },
        }
    }

    /// An Admin changes an organization's settings: its members' devices hear.
    pub(super) fn set_org_settings(
        &self,
        account: u64,
        user_device: bool,
        org: u64,
        settings: &remotesync_coord::proto::OrgSettings,
    ) -> Result<()> {
        if !user_device {
            bail!("A managed device is not permitted to change an organization's settings");
        }
        let o = self
            .db
            .orgs_of(account)?
            .into_iter()
            .find(|o| o.id == org)
            .ok_or_else(|| anyhow!("You are not a member of this organization"))?;
        if !o.admin {
            bail!(
                "Changing the settings of {} requires the Admin role",
                o.login
            );
        }
        self.db.set_org_settings(org, settings)?;
        log::info!(
            "organization {}: settings changed by account {account}",
            o.login
        );
        for member in self.db.members_of(org)? {
            self.push_orgs(member);
        }
        Ok(())
    }
}
