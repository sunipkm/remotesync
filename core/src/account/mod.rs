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

mod events;
mod manage;
mod orgs;
mod reach;
mod session;

pub use manage::clean_name;
pub use orgs::DirectoryPage;
pub(crate) use reach::my_key;
pub use session::read_session;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use remotesync_coord::client::{Client, Config as ClientConfig};
use remotesync_coord::proto::{Account, ClientMsg, Contacts, DeviceInfo, ServerInfo};
use remotesync_net::remote::Remote;

use crate::Locked;
use crate::config::{AccountConfig, Config};
use crate::node::Node;
use session::write_session;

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

/// What the app knows about its account, for the UI and CLI.
#[derive(Default)]
pub struct State {
    /// Devices waiting for approval that this one has announced already.
    pub waiting_told: HashSet<String>,
    pub status: Status,
    /// Counts the sign-ins to the account server (each connection).
    pub signed_in: u64,
    /// Counts the endpoints given the account's relay (`remote`): one lasts
    /// until this device signs out, over any number of connections.
    endpoints: u64,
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
    /// [`Status::SignIn`] (and a [`UiEvent::OpenUrl`](crate::node::UiEvent::OpenUrl)).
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

    pub(crate) fn send_server(&self, msg: ClientMsg) -> Result<()> {
        let st = self.account.locked();
        let c = st.client.as_ref().ok_or_else(|| anyhow!("not signed in"))?;
        c.send(msg);
        Ok(())
    }
}

/// Signed out: no account, so no devices or collaborators either.
fn forget_people(cfg: &mut Config) {
    cfg.peers.clear();
    cfg.people.clear();
    cfg.tunnel.guests.clear();
}

#[cfg(test)]
mod tests;
