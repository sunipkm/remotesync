//! Signing in to a RemoteSync server, and what follows from it:
//!
//! - an iroh endpoint (see `remotesync_net::remote`) so this device can be
//!   reached, and reach others, anywhere: hole-punched or through the relay;
//! - every device signed in to the same account is one of this user's
//!   devices (full access), and a device that joins later is announced
//!   (`UiEvent::NewDevice`) so the user can remove it if it isn't theirs;
//! - collaborators (accounts that accepted each other) appear as people
//!   whose devices can chat and offer files.
//!
//! The lists are kept in the config, so known devices stay reachable on the
//! LAN while the server is down. Signing out forgets them.

use crate::Locked;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_coord::client::{Client, Config as ClientConfig, Event};
use remotesync_coord::ids;
use remotesync_coord::proto::{
    Account, ClientMsg, Contacts, DeviceInfo, Role, ServerInfo, ServerMsg,
};
use remotesync_net::identity;
use remotesync_net::remote::{PeerAddr, Remote, hex, parse_key};

use crate::config::{AccountConfig, Config, Peer, Person, Relation};
use crate::node::{Node, UiEvent};
use crate::transport::Stream;

const SESSION_FILE: &str = "session.token";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    SignedOut,
    Connecting,
    /// Waiting for the user to sign in at this URL.
    SignIn(String),
    Online,
    /// Lost the server; retrying.
    Offline(String),
    /// The server couldn't prove it is the one this device signed in to
    /// (see `Client::check_server`); retrying, in case the network in
    /// between is to blame.
    Unverified(String),
    /// Refused (not allowed, removed from the account): sign in again.
    Denied(String),
}

/// How a device signs in to its account.
pub enum SignInHow {
    /// A link to open in a browser, on any device.
    Browser,
    /// A code to enter at a GitHub page, on any device (servers from
    /// protocol 1.2; older ones give the link).
    Code,
    /// A GitHub token, which the server checks with GitHub.
    Token(String),
    /// An enrollment key from one of the account's devices.
    Key(String),
}

/// How long a new enrollment key stays on screen. It's never written down:
/// after this (or "Done") it exists only with whoever copied it.
pub const NEW_KEY_SHOWN: Duration = Duration::from_secs(10 * 60);

/// An enrollment key just created on this device.
#[derive(Debug, Clone)]
pub struct NewKey {
    pub key: String,
    pub id: String,
    pub name: String,
    made: std::time::Instant,
}

impl State {
    /// The new key, while it may still be shown; forgotten after
    /// [`NEW_KEY_SHOWN`].
    pub fn shown_key(&mut self) -> Option<&NewKey> {
        if self
            .new_key
            .as_ref()
            .is_some_and(|k| k.made.elapsed() > NEW_KEY_SHOWN)
        {
            self.new_key = None;
        }
        self.new_key.as_ref()
    }
}

/// A page of an organization's directory (see [`Node::directory`]).
#[derive(Debug, Clone, Default)]
pub struct DirectoryPage {
    pub members: Vec<remotesync_coord::proto::Member>,
    /// More pages follow.
    pub more: bool,
}

/// What the app knows about its account, for the UI and CLI.
#[derive(Default)]
pub struct State {
    /// Devices waiting for approval that this one has announced already.
    pub waiting_told: HashSet<String>,
    pub status: Status,
    /// Counts the sign-ins to the account server (each connection).
    pub signed_in: u64,
    /// This connection to the server has had this device's presence: the
    /// server introduces devices only once it knows where this one is.
    presence_sent: bool,
    /// Introductions asked for before that, sent right after it.
    held_introductions: Vec<String>,
    pub server: Option<String>,
    pub account: Option<Account>,
    pub info: Option<ServerInfo>,
    /// This device as the server lists it.
    pub me: Option<DeviceInfo>,
    pub devices: Vec<DeviceInfo>,
    pub contacts: Contacts,
    /// The accounts tagged as the server's owners.
    pub owners: Vec<Account>,
    /// The organizations this account belongs to, with its role and their
    /// settings (protocol 1.6).
    pub orgs: Vec<remotesync_coord::proto::Org>,
    /// Directory searches waiting for their page, by request ID.
    directory_waiting: HashMap<u64, tokio::sync::oneshot::Sender<DirectoryPage>>,
    next_directory: u64,
    /// Invitations waiting for the server's answer (`true`: a request
    /// waiting for vetting; `Err`: refused, why), by ID.
    invite_waiting: HashMap<u64, tokio::sync::oneshot::Sender<std::result::Result<bool, String>>>,
    /// Invitation requests this account decides (pending), and those it
    /// asked for (protocol 1.6).
    pub to_decide: Vec<remotesync_coord::proto::InviteRequest>,
    pub my_requests: Vec<remotesync_coord::proto::InviteRequest>,
    /// The first lists arrived (the ones already there aren't notified).
    requests_loaded: bool,
    /// To an owner: every managed device on the server, by account (see
    /// `ServerMsg::Managed`).
    pub managed: Vec<remotesync_coord::proto::Contact>,
    /// The account's away time, in minutes, as the server said (none from
    /// older servers).
    pub away_minutes: Option<u32>,
    /// The account's Do not disturb, as the server said: until when (Unix
    /// milliseconds), and why; and whether the server keeps it at all (it
    /// said, after `Welcome`).
    pub busy: Option<(i64, Option<String>)>,
    pub busy_kept: bool,
    /// The account's display name as set, and its GitHub profile name, as
    /// the server said (none from servers older than protocol 1.7).
    pub names: Option<(Option<String>, Option<String>)>,
    client: Option<Client>,
    remote: Option<Remote>,
    /// Enrollment key to sign in with (terminal clients), used once.
    enroll_key: Option<String>,
    login_with: Option<remotesync_coord::proto::LoginWith>,
    /// The code to enter at the sign-in URL (GitHub's device sign-in).
    pub code: Option<String>,
    pub keys: Vec<remotesync_coord::proto::KeyInfo>,
    /// The last enrollment key created here: shown once, for a while, and
    /// kept nowhere else (see [`State::shown_key`]).
    pub new_key: Option<NewKey>,
    /// Keys sent to the server, not yet confirmed: ID -> (secret, name).
    pending_keys: HashMap<String, (String, String)>,
    /// The server's last refusal of a request (its message), for a command
    /// waiting on an answer to report it.
    pub server_error: Option<String>,
    /// A one-shot CLI command: reach out, but don't publish presence or
    /// accept connections (the running app stays the device others reach).
    pub passive: bool,
}

impl State {
    pub fn remote(&self) -> Option<Remote> {
        self.remote.clone()
    }
}

pub fn read_session(home: &Path) -> Option<String> {
    std::fs::read_to_string(home.join(SESSION_FILE))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn write_session(home: &Path, token: Option<&str>) {
    let path = home.join(SESSION_FILE);
    match token {
        Some(t) => {
            if let Err(e) = identity::write_private(&path, t.as_bytes()) {
                log::warn!("saving the session: {e:#}");
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn platform() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

impl Node {
    /// A one-off command's end: closes the account connection's endpoint
    /// (dropped open, it ends abruptly, and says so in the log).
    pub async fn close_account(&self) {
        let (client, remote) = {
            let mut st = self.account.locked();
            (st.client.take(), st.remote.take())
        };
        if let Some(c) = client {
            c.stop();
        }
        drop(remote);
        // The process ends: the endpoint goes too.
        let endpoint = self.endpoint.locked().take();
        if let Some(r) = endpoint {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), r.close()).await;
        }
    }

    /// Connects to the account server if this device is signed in (or
    /// signing in). Called at start-up and after the config changes.
    pub fn start_account(self: &Arc<Self>) {
        if crate::node::WINDOW_ONLY.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(acct) = self.config.locked().account.clone() else {
            return;
        };
        let mut st = self.account.locked();
        if st.client.is_some() && st.server.as_deref() == Some(&acct.server) {
            return;
        }
        if let Some(c) = st.client.take() {
            c.stop();
        }
        st.server = Some(acct.server.clone());
        st.status = Status::Connecting;
        // Callers include the GUI's main thread, outside any runtime.
        let _rt = self.rt.enter();
        let (client, events) = Client::spawn(
            ClientConfig {
                server: acct.server.clone(),
                name: self.name(),
                platform: platform(),
                cli: self.cli.load(std::sync::atomic::Ordering::Relaxed),
                host: self.host.load(std::sync::atomic::Ordering::Relaxed),
                asleep: self.asleep.clone(),
                away: self.away.clone(),
                session: read_session(&self.home),
                enroll_key: st.enroll_key.take(),
                login_with: st.login_with.take(),
                server_key: acct
                    .caps_key
                    .as_deref()
                    .and_then(|h| remotesync_coord::ids::parse_hex(h).ok())
                    .and_then(|b| b.try_into().ok()),
                tls: None,
            },
            Arc::new(self.identity.clone()),
        );
        st.client = Some(client);
        drop(st);
        let node = self.clone();
        self.rt
            .spawn(async move { node.account_events(events).await });
    }

    /// After config.toml changed on disk (e.g. `remotesync login` in a
    /// terminal): follow its account setting.
    pub fn follow_account_config(self: &Arc<Self>) {
        let want = self
            .config
            .locked()
            .account
            .as_ref()
            .map(|a| a.server.clone());
        let (have, stuck) = {
            let st = self.account.locked();
            (
                st.server.clone(),
                matches!(st.status, Status::Denied(_) | Status::SignedOut) || st.client.is_none(),
            )
        };
        if want == have && !(want.is_some() && stuck) {
            return;
        }
        let (client, remote) = {
            let mut st = self.account.locked();
            let c = st.client.take();
            let r = st.remote.take();
            *st = State::default();
            (c, r)
        };
        if let Some(c) = client {
            c.stop();
        }
        // The endpoint stays (its local path and the connections on it);
        // only the relay was the server's.
        if let Some(r) = remote {
            self.rt.spawn(async move { r.clear_relay().await });
        }
        if want.is_some() {
            self.start_account();
        }
        self.notify();
    }

    /// Waits (up to `timeout`) until the account connection has listed the
    /// account's devices, so a one-shot command can reach them. Returns at
    /// once when not signed in.
    pub async fn account_ready(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let st = self.account.locked();
                let done = match st.status {
                    Status::Online => st.remote.is_some() && !st.devices.is_empty(),
                    Status::Connecting | Status::Offline(_) => false,
                    _ => true,
                };
                if done || st.server.is_none() {
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Starts signing in to `server`. The sign-in URL arrives as
    /// [`Status::SignIn`] (and a [`UiEvent::OpenUrl`]).
    pub fn sign_in(self: &Arc<Self>, server: &str) -> Result<()> {
        self.sign_in_with(server, None)
    }

    /// Signs in with an enrollment key (from `remotesync account key
    /// create` on another of the account's devices) or, without one,
    /// through the browser.
    pub fn sign_in_with(self: &Arc<Self>, server: &str, enroll_key: Option<String>) -> Result<()> {
        let how = match enroll_key {
            Some(k) => SignInHow::Key(k),
            None => SignInHow::Browser,
        };
        self.sign_in_how(server, how)
    }

    /// Signs in to `server`, `how` (see [`SignInHow`]).
    pub fn sign_in_how(self: &Arc<Self>, server: &str, how: SignInHow) -> Result<()> {
        use remotesync_coord::proto::LoginWith;
        let server = server.trim().trim_end_matches('/').to_string();
        remotesync_coord::client::ws_url(&server)?;
        self.sign_out();
        {
            let mut st = self.account.locked();
            match how {
                SignInHow::Browser => {}
                SignInHow::Code => st.login_with = Some(LoginWith::Code),
                SignInHow::Token(t) => st.login_with = Some(LoginWith::Token(t.trim().into())),
                SignInHow::Key(k) => st.enroll_key = Some(k),
            }
        }
        {
            let mut cfg = self.config.locked();
            cfg.account = Some(AccountConfig {
                server,
                login: None,
                id: None,
                ..Default::default()
            });
        }
        self.save_config()?;
        self.start_account();
        Ok(())
    }

    /// Ends this device's session and forgets the account, its devices and
    /// collaborators.
    pub fn sign_out(&self) {
        let (client, remote) = {
            let mut st = self.account.locked();
            let c = st.client.take();
            let r = st.remote.take();
            let passive = st.passive;
            *st = State::default();
            st.passive = passive;
            (c, r)
        };
        if let Some(c) = client {
            c.send(ClientMsg::SignOut);
        }
        self.allow.locked().clear();
        if let Some(r) = remote {
            self.rt.spawn(async move { r.clear_relay().await });
        }
        write_session(&self.home, None);
        let had = {
            let mut cfg = self.config.locked();
            forget_people(&mut cfg);
            cfg.account.take().is_some()
        };
        if had {
            let _ = self.save_config();
        }
        self.notify();
    }

    /// Checks that the connection to the account server still answers, and
    /// connects again at once if not (see `Client::check_connection`).
    pub(crate) fn check_server_connection(&self) {
        if let Some(c) = self.account.locked().client.as_ref() {
            c.check_connection();
        }
    }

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

    pub(crate) fn send_server(&self, msg: ClientMsg) -> Result<()> {
        let st = self.account.locked();
        let c = st.client.as_ref().ok_or_else(|| anyhow!("not signed in"))?;
        c.send(msg);
        Ok(())
    }

    /// Tells the account server this device's name (its own; the server
    /// only takes a device's name from the device itself). Nothing to do
    /// when not signed in.
    pub fn publish_name(&self, name: &str) {
        let key = hex(&self.identity.public_key());
        if let Err(e) = self.send_server(ClientMsg::Rename {
            key,
            name: clean_name(name),
        }) {
            log::debug!("publishing this device's name: {e:#}");
        }
    }

    /// Approves a device waiting to join the account (it signed in with a
    /// GitHub code or token).
    pub fn approve_account_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::Approve { key: key.into() })
    }

    pub fn remove_account_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::Remove { key: key.into() })
    }

    pub fn invite_contact(&self, login: &str) -> Result<()> {
        self.send_server(ClientMsg::Invite {
            login: login.into(),
        })
    }

    pub fn answer_invite(&self, account: u64, accept: bool) -> Result<()> {
        self.send_server(ClientMsg::Answer { account, accept })
    }

    /// Creates an enrollment key for one device, valid for `hours` (0:
    /// until used or revoked). This device makes the secret and sends the
    /// server only its hash; once the server confirms, the key is in
    /// `State::new_key`.
    pub fn create_enroll_key(
        &self,
        name: &str,
        hours: u32,
        role: Role,
        caps: Option<remotesync_coord::caps::Caps>,
    ) -> Result<()> {
        if caps.as_ref().is_some_and(|c| c.is_empty()) {
            bail!("Capabilities required");
        }
        use remotesync_coord::keys;
        let name = keys::name(name).map_err(|e| anyhow!(e))?;
        let (id, secret) = {
            let mut st = self.account.locked();
            if keys::name_taken(&name, st.keys.iter().map(|k| k.label.as_str())) {
                bail!("you already have a key named “{name}”");
            }
            st.new_key = None;
            let id = hex(&rand::random::<[u8; 4]>());
            let secret = hex(&rand::random::<[u8; 24]>());
            st.pending_keys
                .insert(id.clone(), (secret.clone(), name.clone()));
            (id, secret)
        };
        self.send_server(ClientMsg::CreateKey {
            hash: keys::hash(&secret),
            id,
            label: name,
            hours,
            role,
            caps,
        })
    }

    /// Takes a managed device over, as an owner: it moves to this account.
    pub fn take_over_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::TakeOver { key: key.into() })
    }

    /// Sets a managed device's capabilities (as its sponsor; see
    /// docs/CAPABILITIES.md). `key`: the device's key on the account.
    pub fn set_device_caps(&self, key: &str, caps: remotesync_coord::caps::Caps) -> Result<()> {
        caps.check()?;
        self.send_server(ClientMsg::SetCaps {
            key: key.into(),
            caps,
        })
    }

    pub fn revoke_enroll_key(&self, id: &str) -> Result<()> {
        self.send_server(ClientMsg::RevokeKey { id: id.into() })
    }

    pub fn remove_contact_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::RemoveContact { account })
    }

    /// Ends any collaboration or request with `account`, and drops its
    /// requests from now on (it isn't told it's blocked).
    pub fn block_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::Block { account })
    }

    pub fn unblock_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::Unblock { account })
    }

    async fn account_events(
        self: Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<Event>,
    ) {
        while let Some(ev) = events.recv().await {
            if let Err(e) = self.account_event(ev).await {
                log::warn!("account: {e:#}");
            }
            self.notify();
        }
    }

    async fn account_event(self: &Arc<Self>, ev: Event) -> Result<()> {
        let msg = match ev {
            Event::Connecting => {
                let mut st = self.account.locked();
                if !matches!(st.status, Status::SignIn(_)) {
                    st.status = Status::Connecting;
                }
                return Ok(());
            }
            Event::Disconnected { error } => {
                let unverified = error.contains(remotesync_coord::client::UNVERIFIED);
                if unverified {
                    log::warn!("account server: {error}");
                } else {
                    log::info!("account server: {error}");
                }
                self.account.locked().status = if unverified {
                    Status::Unverified(error)
                } else {
                    Status::Offline(error)
                };
                return Ok(());
            }
            Event::Stopped => {
                self.account.locked().client = None;
                return Ok(());
            }
            Event::Server(m) => m,
        };
        match msg {
            // `Unknown`: from a newer server, nothing this app knows to do.
            ServerMsg::Challenge { .. } | ServerMsg::Unknown => {}
            ServerMsg::LoginCode { url, code } => {
                self.log(format!("Sign in: enter {code} at {url}"));
                let mut st = self.account.locked();
                st.status = Status::SignIn(url);
                st.code = Some(code);
            }
            ServerMsg::LoginRequired { url } => {
                self.log(format!("Sign in to your RemoteSync account: {url}"));
                self.account.locked().status = Status::SignIn(url.clone());
                self.push_ui_event(UiEvent::OpenUrl(url));
            }
            ServerMsg::LoggedIn { session } => {
                // The server's key stays pinned across sign-ins: only
                // signing out forgets it (see `Client::check_server`).
                write_session(&self.home, Some(&session));
            }
            ServerMsg::Welcome { account, me, info } => {
                {
                    let mut cfg = self.config.locked();
                    if let Some(a) = cfg.account.as_mut() {
                        a.login = Some(account.login.clone());
                        a.id = Some(account.id);
                        a.role = me.role;
                        a.key = Some(me.key.clone());
                        a.caps = me.caps.clone();
                        a.caps_confirmed_ms = crate::chat::now_ms();
                        // The server's key for capabilities: the first it
                        // gave, kept (another is never taken on its word).
                        a.caps_key = next_caps_key(a.caps_key.as_deref(), &info);
                    }
                }
                let _ = self.save_config();
                {
                    let mut st = self.account.locked();
                    st.status = Status::Online;
                    st.signed_in += 1;
                    // A new connection: the server knows nothing of this one yet.
                    st.presence_sent = false;
                    st.account = Some(account.clone());
                    st.me = Some(me);
                    st.info = Some(info.clone());
                }
                self.log(format!("Signed in as @{}", account.login));
                self.publish_guests();
                self.ensure_remote(&info).await?;
            }
            ServerMsg::Devices { devices } => {
                self.account_devices(devices);
                self.tunnel_rules_changed();
            }
            ServerMsg::Contacts { contacts } => {
                self.account_contacts(contacts);
                self.tunnel_rules_changed();
                // Collaborators' devices that let this one SSH in.
                self.devices_changed();
            }
            ServerMsg::Punch { from, offer } => self.punch_offer(from, offer),
            ServerMsg::Introduce { addr, .. } => {
                if let Some(r) = self.account.locked().remote.clone() {
                    r.add_peer(&addr)?;
                }
            }
            ServerMsg::Denied { reason } => {
                self.log(format!("Account: {reason}"));
                write_session(&self.home, None);
                // Removed from the account (or refused): this device no
                // longer belongs with the others.
                forget_people(&mut self.config.locked());
                let _ = self.save_config();
                let remote = {
                    let mut st = self.account.locked();
                    st.status = Status::Denied(reason);
                    st.client = None;
                    st.remote.take()
                };
                self.allow.locked().clear();
                if let Some(r) = remote {
                    r.clear_relay().await;
                }
            }
            ServerMsg::Keys { keys } => self.account.locked().keys = keys,
            ServerMsg::Managed { accounts } => {
                self.account.locked().managed = accounts;
                self.notify();
            }
            ServerMsg::Orgs { orgs } => {
                self.account.locked().orgs = orgs;
                self.notify();
            }
            ServerMsg::Directory {
                id,
                members,
                more,
                error,
            } => {
                let waiting = self.account.locked().directory_waiting.remove(&id);
                if let Some(tx) = waiting {
                    let page = match error {
                        Some(e) => {
                            self.account.locked().server_error = Some(e);
                            None
                        }
                        None => Some(DirectoryPage { members, more }),
                    };
                    if let Some(page) = page {
                        let _ = tx.send(page);
                    }
                }
            }
            ServerMsg::Invited { id, pending, error } => {
                let waiting = self.account.locked().invite_waiting.remove(&id);
                if let Some(tx) = waiting {
                    let _ = tx.send(match error {
                        Some(e) => Err(e),
                        None => Ok(pending),
                    });
                }
            }
            ServerMsg::Requests { to_decide, mine } => self.account_requests(to_decide, mine),
            ServerMsg::Owners { owners } => {
                {
                    let mut st = self.account.locked();
                    // This account's own tag, too.
                    if let Some(me) = st.account.as_mut() {
                        me.owner = owners.iter().any(|a| a.id == me.id);
                    }
                    st.owners = owners;
                }
                self.notify();
            }
            ServerMsg::AwayMinutes { minutes } => {
                self.account.locked().away_minutes = Some(minutes);
                self.notify();
            }
            ServerMsg::Name { name, github } => {
                let mut st = self.account.locked();
                if let Some(a) = st.account.as_mut() {
                    a.name = name.clone().or_else(|| github.clone());
                }
                st.names = Some((name, github));
                drop(st);
                self.notify();
            }
            ServerMsg::Busy { until_ms, reason } => {
                let mut st = self.account.locked();
                st.busy = until_ms.map(|t| (t, reason));
                st.busy_kept = true;
                drop(st);
                self.notify();
            }
            ServerMsg::KeyCreated { id } => {
                let mut st = self.account.locked();
                if let Some((secret, name)) = st.pending_keys.remove(&id) {
                    st.new_key = Some(NewKey {
                        key: format!("rsk_{id}_{secret}"),
                        id,
                        name,
                        made: std::time::Instant::now(),
                    });
                }
                drop(st);
                self.notify();
            }
            ServerMsg::Error { message } => {
                self.log(format!("Account server: {message}"));
                self.account.locked().server_error = Some(message);
            }
        }
        Ok(())
    }

    /// Gives the endpoint the account's relay once signed in, and keeps the
    /// server told where this device can be reached.
    async fn ensure_remote(self: &Arc<Self>, info: &ServerInfo) -> Result<()> {
        if self.account.locked().remote.is_some() {
            return Ok(());
        }
        let remote = self.bind_endpoint().await?;
        match &info.relay_url {
            Some(url) => {
                remote
                    .set_relay(url, read_session(&self.home), info.relay_quic_port)
                    .await?
            }
            None => remote.clear_relay().await,
        }
        let signed_in = {
            let mut st = self.account.locked();
            st.remote = Some(remote.clone());
            st.signed_in
        };
        self.local_paths();

        if self.account.locked().passive {
            return Ok(());
        }

        // Presence: at once (the server introduces devices only once it has
        // it), again once on the relay, and whenever the address changes.
        let node = self.clone();
        self.rt.spawn(async move {
            if node.publish_presence(remote.addr()).is_err() {
                return;
            }
            if !remote.online(Duration::from_secs(10)).await {
                log::info!("relay not reachable yet; direct connections only for now");
            }
            loop {
                if node.publish_presence(remote.addr()).is_err() {
                    return;
                }
                tokio::select! {
                    _ = remote.addr_changed() => {
                        // A new network: on its LAN at once, too; and the
                        // connection to the server may have died with the
                        // old one, so the server (which tells the other
                        // devices where this one is) is checked at once.
                        crate::discovery::refresh(&node);
                        node.check_server_connection();
                    }
                    // Re-announce now and then (the server forgets on reconnect).
                    _ = tokio::time::sleep(Duration::from_secs(300)) => {}
                }
                // Signed out, or signed in again (another loop for that).
                let st = node.account.locked();
                if st.remote.is_none() || st.signed_in != signed_in {
                    return;
                }
            }
        });
        Ok(())
    }

    fn update_allow(&self) {
        let st = self.account.locked();
        let keys: HashSet<[u8; 32]> = st
            .devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .filter_map(|d| parse_key(&d.key).ok())
            .collect();
        *self.allow.locked() = keys;
        // The transport, told what the server lists: who is online, and where.
        if let Some(r) = self.remote() {
            for d in st
                .devices
                .iter()
                .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            {
                if let Ok(k) = parse_key(&d.key) {
                    let _ = r.set_listed(&k, d.online, d.addr.clone().filter(|_| d.online));
                }
            }
        }
    }

    /// The account's devices changed: they're this device's own devices
    /// (full access). One that joins after the first list is announced.
    fn account_devices(self: &Arc<Self>, devices: Vec<DeviceInfo>) {
        let my_key = hex(&self.identity.public_key());
        let Some(account) = self.account.locked().account.clone() else {
            return;
        };
        let mut joined = Vec::new();
        let mut waiting = Vec::new();
        let mut logs = Vec::new();
        // The account's name for this device, if it isn't this device's own
        // (the device's is the one that counts).
        let mut stale = false;
        {
            let mut st = self.account.locked();
            let mut cfg = self.config.locked();
            let listed_before = cfg.account.as_ref().is_some_and(|a| a.listed);
            st.me = devices
                .iter()
                .find(|d| d.key == my_key)
                .cloned()
                .or(st.me.take());
            if let Some(me) = &st.me
                && me.name != clean_name(&cfg.name)
                && !st.passive
            {
                stale = true;
            }
            if let (Some(me), Some(a)) = (&st.me, cfg.account.as_mut()) {
                a.role = me.role;
                a.caps = me.caps.clone();
                a.caps_confirmed_ms = crate::chat::now_ms();
            }
            let mut mine = Vec::new();
            for d in &devices {
                if d.key == my_key {
                    continue;
                }
                // Not one of the account's until approved.
                if d.status != remotesync_coord::proto::DeviceStatus::Approved {
                    if st.waiting_told.insert(d.key.clone()) {
                        waiting.push((d.key.clone(), d.name.clone()));
                    }
                    continue;
                }
                let Ok(id) = ids::device_id(d) else {
                    continue;
                };
                mine.push(id.clone());
                match cfg.peer_mut(&id) {
                    Some(p) => {
                        p.name = d.name.clone();
                        p.key = Some(d.key.clone());
                        p.relation = Relation::Device;
                        p.account = account.id;
                        p.role = d.role;
                        p.caps = d.caps.clone();
                        p.user = d.user;
                    }
                    None => {
                        cfg.peers.push(Peer {
                            id: id.clone(),
                            name: d.name.clone(),
                            relation: Relation::Device,
                            key: Some(d.key.clone()),
                            account: account.id,
                            role: d.role,
                            caps: d.caps.clone(),
                            user: d.user,
                            ..Default::default()
                        });
                        if listed_before {
                            joined.push((d.key.clone(), d.name.clone()));
                        }
                    }
                }
            }
            let gone: Vec<(String, String)> = cfg
                .peers
                .iter()
                .filter(|p| p.relation == Relation::Device && !mine.contains(&p.id))
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect();
            for (id, name) in gone {
                cfg.peers.retain(|p| p.id != id);
                logs.push(format!("{name} was removed from your account"));
            }
            set_person(&mut cfg, &account, mine);
            if let Some(a) = cfg.account.as_mut() {
                a.listed = true;
            }
            st.devices = devices;
        }
        let _ = self.save_config();
        if stale {
            let name = self.config.locked().name.clone();
            self.publish_name(&name);
        }
        for l in logs {
            self.log(l);
        }
        for (key, name) in waiting {
            self.log(format!(
                "\"{name}\" requests to join your account (signed in with a GitHub code or token). \
                 Approve it only if it is yours."
            ));
            self.push_ui_event(UiEvent::DeviceWaiting { key, name });
        }
        for (key, name) in joined {
            self.log(format!(
                "New device \"{name}\" signed in to your account. If it is not yours, remove it."
            ));
            self.push_ui_event(UiEvent::NewDevice { key, name });
        }
        self.update_allow();
        self.devices_changed();
    }

    /// Collaborators changed: each accepted one is a person whose devices
    /// can chat and offer files here; removed ones go away.
    fn account_contacts(self: &Arc<Self>, contacts: Contacts) {
        let mut logs = Vec::new();
        let mut requests = Vec::new();
        {
            let mut st = self.account.locked();
            let mut cfg = self.config.locked();
            let mut keep: HashSet<String> = st.account.iter().map(|a| a.id.to_string()).collect();
            let mut theirs: HashSet<String> = HashSet::new();
            for c in &contacts.accepted {
                let mut devices = Vec::new();
                for d in &c.devices {
                    let Ok(id) = ids::device_id(d) else {
                        continue;
                    };
                    // Never a way to lower one of this account's devices.
                    if cfg.relation(&id) == Some(Relation::Device) {
                        continue;
                    }
                    devices.push(id.clone());
                    theirs.insert(id.clone());
                    match cfg.peer_mut(&id) {
                        Some(p) => {
                            p.name = d.name.clone();
                            p.key = Some(d.key.clone());
                            p.account = c.account.id;
                            p.role = d.role;
                            p.caps = d.caps.clone();
                            p.user = d.user;
                            p.access = d.access.clone();
                        }
                        None => cfg.peers.push(Peer {
                            id,
                            name: d.name.clone(),
                            relation: Relation::Contact,
                            key: Some(d.key.clone()),
                            account: c.account.id,
                            role: d.role,
                            caps: d.caps.clone(),
                            user: d.user,
                            access: d.access.clone(),
                            ..Default::default()
                        }),
                    }
                }
                let pid = c.account.id.to_string();
                if !cfg.people.iter().any(|p| p.id == pid) {
                    logs.push(format!("@{} is now a collaborator", c.account.login));
                }
                keep.insert(pid);
                set_person(&mut cfg, &c.account, devices);
            }
            cfg.peers
                .retain(|p| p.relation != Relation::Contact || theirs.contains(&p.id));
            cfg.people.retain(|p| keep.contains(&p.id));
            // The collaboration ended: so does the access, for good.
            cfg.tunnel
                .guests
                .retain(|g| keep.contains(&g.account.to_string()));
            for a in &contacts.invites_in {
                if !st.contacts.invites_in.contains(a) {
                    requests.push(a.login.clone());
                }
            }
            st.contacts = contacts;
        }
        let _ = self.save_config();
        for l in logs {
            self.log(l);
        }
        for login in requests {
            self.log(format!("@{login} asks to collaborate"));
            self.push_ui_event(UiEvent::CollaboratorRequest(login));
        }
        self.update_allow();
    }

    /// New lists of invitation requests: new ones to decide, and decisions
    /// on this account's, are notified.
    fn account_requests(
        &self,
        to_decide: Vec<remotesync_coord::proto::InviteRequest>,
        mine: Vec<remotesync_coord::proto::InviteRequest>,
    ) {
        use remotesync_coord::proto::RequestState;
        let mut events = Vec::new();
        {
            let mut st = self.account.locked();
            // Those already there when the lists first arrive aren't news.
            let first = !st.requests_loaded;
            st.requests_loaded = true;
            let org_login = |org: u64| {
                st.orgs
                    .iter()
                    .find(|o| o.id == org)
                    .map_or_else(|| "an organization".to_string(), |o| o.login.clone())
            };
            for r in &to_decide {
                if !first && !st.to_decide.iter().any(|x| x.id == r.id) {
                    events.push(UiEvent::InviteRequest {
                        org: org_login(r.org),
                        from: r.from.login.clone(),
                        invitee: r.invitee.clone(),
                    });
                }
            }
            for r in &mine {
                let was_pending = st
                    .my_requests
                    .iter()
                    .any(|x| x.id == r.id && x.state == RequestState::Pending);
                if !was_pending {
                    continue;
                }
                let what = match &r.state {
                    RequestState::Pending => continue,
                    RequestState::Sent { by } => format!(
                        "@{} approved your invitation of {}. GitHub sent the invitation.",
                        by.login, r.invitee
                    ),
                    RequestState::Declined { by } => {
                        format!("@{} declined your invitation of {}", by.login, r.invitee)
                    }
                    RequestState::Failed { why, .. } => {
                        format!("Your invitation of {} was approved, but {why}", r.invitee)
                    }
                    RequestState::Expired => {
                        format!(
                            "Your invitation of {} expired without a decision",
                            r.invitee
                        )
                    }
                };
                events.push(UiEvent::InviteDecided(what));
            }
            st.to_decide = to_decide;
            st.my_requests = mine;
        }
        for e in events {
            self.push_ui_event(e);
        }
        self.notify();
    }

    /// The iroh key of a device, if it can be reached through the account.
    pub(crate) fn remote_key(&self, id: &str) -> Option<String> {
        if let Some(k) = self.config.locked().peer(id).and_then(|p| p.key.clone()) {
            return Some(k);
        }
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| ids::device_id(d).is_ok_and(|x| x == id))
            .map(|d| d.key.clone())
    }

    /// Device `id` as the server lists it: one of the account's, or a
    /// contact's.
    fn listed_device(&self, id: &str) -> Option<DeviceInfo> {
        let key = self.remote_key(id)?;
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| d.key == key)
            .cloned()
    }

    /// Whether device `id`'s user is away (see `away.rs`).
    pub fn device_away(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.away)
    }

    /// Whether device `id` is headless (`remotesync-cli`).
    pub fn device_cli(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.cli)
    }

    /// Whether device `id` is a host device (`remotesync-host`).
    pub fn device_host(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.host)
    }

    /// Whether device `id` said it's asleep (see `sleep/`).
    pub fn device_asleep(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.asleep)
    }

    pub fn online_via_account(&self, id: &str) -> bool {
        let Some(key) = self.remote_key(id) else {
            return false;
        };
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .any(|d| d.key == key && d.online)
    }

    /// Tells the transport where device `id` may be on this network: the
    /// addresses mDNS finds for it, and those it was last reached at (where
    /// mDNS doesn't get through), each with its listening port.
    pub(crate) fn local_path_for(&self, id: &str) {
        let Some(remote) = self.remote() else {
            return;
        };
        let Some(key) = self.remote_key(id).and_then(|k| parse_key(&k).ok()) else {
            return;
        };
        let found = self
            .discovered
            .locked()
            .get(id)
            .map(|d| d.addrs.clone())
            .unwrap_or_default();
        let remembered = self
            .config
            .locked()
            .peer(id)
            .map(|p| p.last_addrs.clone())
            .unwrap_or_default();
        if let Err(e) = remote.set_lan(&key, found, remembered) {
            log::debug!("addresses of {}: {e:#}", crate::identity::short_id(id));
        }
    }

    /// [`Node::local_path_for`] every device mDNS found, and every device
    /// with an address on record.
    pub(crate) fn local_paths(&self) {
        let mut ids: Vec<String> = self.discovered.locked().keys().cloned().collect();
        ids.extend(
            self.config
                .locked()
                .peers
                .iter()
                .filter(|p| !p.last_addrs.is_empty())
                .map(|p| p.id.clone()),
        );
        ids.sort();
        ids.dedup();
        for id in ids {
            self.local_path_for(&id);
        }
    }

    /// The key of device `id` if it may be reached over a local path: mDNS
    /// found it, or it has an address on record.
    pub(crate) fn local_path_key(&self, id: &str) -> Option<String> {
        let remote = self.remote()?;
        let key = self.remote_key(id)?;
        remote.has_local(&parse_key(&key).ok()?).then_some(key)
    }

    /// Asks the server to introduce this device and device `key`, so that
    /// both start iroh's hole punching (not from a one-off command).
    /// Held until this device's presence has gone to the server (which
    /// refuses introductions before it), and sent right after it.
    pub(crate) fn introduce(&self, key: String) {
        let client = {
            let mut st = self.account.locked();
            if st.passive {
                return;
            }
            if !st.presence_sent {
                if !st.held_introductions.contains(&key) {
                    st.held_introductions.push(key);
                }
                return;
            }
            st.client.clone()
        };
        if let Some(c) = client {
            c.send(ClientMsg::Connect { key });
        }
    }

    /// Tells the server where this device is, and sends the introductions
    /// held until it knew.
    fn publish_presence(&self, addr: PeerAddr) -> Result<()> {
        log::debug!(
            "presence: relay {:?}, {} direct address(es)",
            addr.relay,
            addr.direct.len()
        );
        self.send_server(ClientMsg::Presence { addr })?;
        let (client, held) = {
            let mut st = self.account.locked();
            st.presence_sent = true;
            (
                st.client.clone(),
                std::mem::take(&mut st.held_introductions),
            )
        };
        if let Some(c) = client {
            for key in held {
                c.send(ClientMsg::Connect { key });
            }
        }
        Ok(())
    }

    /// A stream to a device by key over the iroh connection, whatever its
    /// path (the transport asks the server to introduce both sides first).
    pub(crate) async fn connect_remote(&self, key: &str) -> Result<Stream> {
        let remote = self.remote().context("no endpoint yet")?;
        remote.connect(&parse_key(key)?).await
    }
}

/// Records an account and its devices as a person (replacing what was
/// there): this account ("My devices"), or a collaborator.
fn set_person(cfg: &mut Config, account: &Account, devices: Vec<String>) {
    let id = account.id.to_string();
    cfg.people.retain(|p| p.id != id);
    cfg.people.push(Person {
        id,
        name: account.login.clone(),
        devices,
    });
}

/// Signed out: no account, so no devices or collaborators either.
fn forget_people(cfg: &mut Config) {
    cfg.peers.clear();
    cfg.people.clear();
    cfg.tunnel.guests.clear();
}

/// This device's account key (hex).
pub(crate) fn my_key(node: &Node) -> String {
    hex(&node.identity.public_key())
}

/// A device name as the account server keeps it: no control characters, at
/// most 64 characters, trimmed (`device` if nothing's left).
pub fn clean_name(name: &str) -> String {
    let n: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if n.is_empty() { "device".into() } else { n }
}

/// The server's key for capabilities to keep: the first it gave; a new one
/// only with the kept key's word for it (see `caps::Handover`), else the
/// kept one stays (and capabilities signed otherwise aren't believed).
fn next_caps_key(kept: Option<&str>, info: &remotesync_coord::proto::ServerInfo) -> Option<String> {
    let parse =
        |h: &str| -> Option<[u8; 32]> { remotesync_coord::ids::parse_hex(h).ok()?.try_into().ok() };
    match (kept, info.caps_key.as_deref()) {
        (None, new) => new.map(String::from),
        (Some(kept), Some(new)) if kept != new => {
            let chain: Vec<_> = if info.caps_handovers.is_empty() {
                info.caps_handover.iter().cloned().collect()
            } else {
                info.caps_handovers.clone()
            };
            let vouched = matches!((parse(kept), parse(new)),
                (Some(k), Some(n)) if remotesync_coord::caps::follow(&k, &n, &chain).is_some());
            if vouched {
                log::info!("the server's key for capabilities changed, signed by the old one");
                Some(new.to_string())
            } else {
                log::warn!(
                    "the server signs capabilities with a new key nothing vouches for: \
                     keeping the old one (sign in again to take the new one)"
                );
                Some(kept.to_string())
            }
        }
        (kept, _) => kept.map(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An introduction asked for before this device's presence has gone to
    /// the server is held (the server would refuse it), once each.
    #[test]
    fn introductions_wait_for_the_presence() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let node = Node::new(dir.path().to_path_buf(), rt.handle().clone()).unwrap();
        node.introduce("k1".into());
        node.introduce("k2".into());
        node.introduce("k1".into());
        assert_eq!(node.account.locked().held_introductions, ["k1", "k2"]);
        // A new connection to the server starts without presence again.
        node.account.locked().presence_sent = true;
        node.introduce("k3".into());
        assert_eq!(
            node.account.locked().held_introductions,
            ["k1", "k2"],
            "sent, not held"
        );
    }
}
