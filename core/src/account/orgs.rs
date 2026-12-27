//! Organizations: their directory, members, settings and requests.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::ClientMsg;

use super::State;
use crate::Locked;
use crate::node::Node;

/// A page of an organization's directory (see [`Node::directory`]).
#[derive(Debug, Clone, Default)]
pub struct DirectoryPage {
    pub members: Vec<remotesync_coord::proto::Member>,
    /// More pages follow.
    pub more: bool,
}

impl Node {
    /// Page `page` (from 0) of organization `org`'s directory: its members
    /// who have signed in whose login or name holds `query` (any, if empty).
    pub async fn directory(&self, org: u64, query: &str, page: u32) -> Result<DirectoryPage> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = {
            let mut st = self.account.locked();
            if !st.orgs.iter().any(|o| o.id == org) {
                bail!("not a member of that organization");
            }
            st.next_directory += 1;
            let id = st.next_directory;
            st.directory_waiting.insert(id, tx);
            st.server_error = None;
            id
        };
        let sent = self.send_server(ClientMsg::Directory {
            id,
            org,
            query: query.to_string(),
            page,
        });
        let answer = match sent {
            Ok(()) => tokio::time::timeout(Duration::from_secs(10), rx).await,
            Err(e) => {
                self.account.locked().directory_waiting.remove(&id);
                return Err(e);
            }
        };
        let mut st = self.account.locked();
        st.directory_waiting.remove(&id);
        match answer {
            Ok(Ok(page)) => Ok(page),
            // Refused: the server said why.
            Ok(Err(_)) => Err(anyhow!(
                "{}",
                st.server_error
                    .take()
                    .unwrap_or_else(|| "the directory is not available".into())
            )),
            Err(_) => bail!("the coordination server did not answer"),
        }
    }

    /// Begins a conversation with `account`, a member of organization
    /// `org`, without an invitation: returns once they are collaborators.
    /// A person who blocked this account never becomes one; that looks
    /// like a server that didn't answer.
    pub async fn converse(&self, account: u64, org: u64) -> Result<()> {
        let known = |st: &State| st.contacts.accepted.iter().any(|c| c.account.id == account);
        {
            let mut st = self.account.locked();
            if known(&st) {
                return Ok(());
            }
            let o = st
                .orgs
                .iter()
                .find(|o| o.id == org)
                .ok_or_else(|| anyhow!("not a member of that organization"))?;
            if !o.settings.direct_messages {
                bail!(
                    "in {}, members message each other by invitation only: add the member as a collaborator",
                    o.login
                );
            }
            st.server_error = None;
        }
        self.send_server(ClientMsg::Converse { account, org })?;
        let until = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut st = self.account.locked();
            if known(&st) {
                return Ok(());
            }
            if let Some(e) = st.server_error.take() {
                bail!("{e}");
            }
        }
        bail!("the conversation could not begin: try again later")
    }

    /// Changes organization `org`'s settings (its owners only; the server
    /// checks too).
    pub fn set_org_settings(
        &self,
        org: u64,
        settings: remotesync_coord::proto::OrgSettings,
    ) -> Result<()> {
        let admin = self
            .account
            .locked()
            .orgs
            .iter()
            .find(|o| o.id == org)
            .map(|o| o.admin);
        match admin {
            None => bail!("not a member of that organization"),
            Some(false) => bail!("changing an organization's settings requires the Admin role"),
            Some(true) => self.send_server(ClientMsg::OrgSettings { org, settings }),
        }
    }

    /// Gives `account` a role in organization `org`, or none (its Admins
    /// only; the server checks too).
    pub fn set_role(
        &self,
        org: u64,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
    ) -> Result<()> {
        let admin = self
            .account
            .locked()
            .orgs
            .iter()
            .any(|o| o.id == org && o.admin);
        if !admin {
            bail!("changing an organization's roles requires the Admin role");
        }
        self.send_server(ClientMsg::SetRole { org, account, role })
    }

    /// Invites `invitee` (a GitHub login or an email address) to
    /// organization `org`: `false` once sent to GitHub, `true` when it
    /// waits for an Admin's or Inviter's approval.
    pub async fn invite_member(&self, org: u64, invitee: &str) -> Result<bool> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = {
            let mut st = self.account.locked();
            if !st.orgs.iter().any(|o| o.id == org && o.invites) {
                bail!("this organization does not accept invitations from RemoteSync");
            }
            st.next_directory += 1;
            let id = st.next_directory;
            st.invite_waiting.insert(id, tx);
            id
        };
        if let Err(e) = self.send_server(ClientMsg::InviteMember {
            id,
            org,
            invitee: invitee.trim().to_string(),
        }) {
            self.account.locked().invite_waiting.remove(&id);
            return Err(e);
        }
        // GitHub may take a while.
        let answer = tokio::time::timeout(Duration::from_secs(30), rx).await;
        self.account.locked().invite_waiting.remove(&id);
        match answer {
            Ok(Ok(Ok(pending))) => Ok(pending),
            Ok(Ok(Err(why))) => bail!("{why}"),
            _ => bail!("the coordination server did not answer"),
        }
    }

    /// Approves or declines an invitation request. The answer arrives as
    /// new lists of requests, or as the server's error (decided already).
    pub async fn decide(&self, request: u64, approve: bool) -> Result<()> {
        self.account.locked().server_error = None;
        self.send_server(ClientMsg::Decide { request, approve })?;
        // Done when it leaves the list, or the server says why not.
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut st = self.account.locked();
            if let Some(e) = st.server_error.take() {
                bail!("{e}");
            }
            if !st.to_decide.iter().any(|r| r.id == request) {
                return Ok(());
            }
        }
        bail!("the coordination server did not answer")
    }
}
