//! Signing in to a RemoteSync server, and what follows from it:
//!
//! - an iroh endpoint (see `remotesync_net::remote`) so this device can be
//!   reached, and reach others, anywhere: hole-punched or through the relay;
//! - the account's devices appear as paired devices, but only those whose
//!   endorsement chain leads to a device this one already trusts
//!   (`remotesync_coord::endorse`): the server can't add devices by itself;
//! - new devices are approved by pairing with them (both screens show the
//!   same code), then signing an endorsement;
//! - contacts' devices appear as contacts, marked unverified until a code
//!   is compared.
//!
//! LAN discovery and `host:port` keep working without any of this.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_coord::client::{Client, Config as ClientConfig, Event};
use remotesync_coord::endorse::{self, Endorsement};
use remotesync_coord::proto::{
    Account, ClientMsg, Contacts, DeviceInfo, DeviceStatus, ServerInfo, ServerMsg,
};
use remotesync_net::identity::{self, Identity};
use remotesync_net::remote::{PeerAddr, Remote, RemoteConfig, hex, parse_key};

use crate::config::{AccountConfig, Peer, Relation};
use crate::node::{Node, Target, UiEvent};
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
    /// Refused (not allowed, removed from the account): sign in again.
    Denied(String),
}

/// What the app knows about its account, for the UI and CLI.
#[derive(Default)]
pub struct State {
    pub status: Status,
    pub server: Option<String>,
    pub account: Option<Account>,
    pub info: Option<ServerInfo>,
    /// This device as the server lists it (pending until approved).
    pub me: Option<DeviceInfo>,
    pub devices: Vec<DeviceInfo>,
    pub contacts: Contacts,
    /// Keys of the account's devices this device trusts (see module docs).
    pub trusted: HashSet<String>,
    client: Option<Client>,
    remote: Option<Remote>,
    /// Keys allowed to connect over iroh (account devices, contacts).
    allow: Arc<Mutex<HashSet<[u8; 32]>>>,
    /// Untrusted listed devices already reported, so the log isn't flooded.
    warned: HashSet<String>,
    /// Enrollment key to sign in with (terminal clients), used once.
    enroll_key: Option<String>,
    pub keys: Vec<remotesync_coord::proto::KeyInfo>,
    /// The last enrollment key created here (shown once).
    pub new_key: Option<String>,
    /// A one-shot CLI command: reach out, but don't publish presence or
    /// accept connections (the running app stays the device others reach).
    pub passive: bool,
}

impl State {
    pub fn remote(&self) -> Option<Remote> {
        self.remote.clone()
    }

    pub fn pending(&self) -> Vec<DeviceInfo> {
        let me = self.me.as_ref().map(|d| d.key.clone());
        self.devices
            .iter()
            .filter(|d| d.status == DeviceStatus::Pending && Some(&d.key) != me.as_ref())
            .cloned()
            .collect()
    }

    /// Where a device (by key) can be reached now, as the server last said.
    fn addr_of(&self, key: &str) -> Option<PeerAddr> {
        self.devices
            .iter()
            .chain(self.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| d.key == key)
            .and_then(|d| d.addr.clone())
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

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn platform() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

impl Node {
    /// Connects to the account server if this device is signed in (or
    /// signing in). Called at start-up and after the config changes.
    pub fn start_account(self: &Arc<Self>) {
        let Some(acct) = self.config.lock().unwrap().account.clone() else {
            return;
        };
        let mut st = self.account.lock().unwrap();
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
                session: read_session(&self.home),
                enroll_key: st.enroll_key.take(),
            },
            Arc::new(Identity::load_or_create(&self.home).expect("identity loaded at start")),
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
            .lock()
            .unwrap()
            .account
            .as_ref()
            .map(|a| a.server.clone());
        let (have, stuck) = {
            let st = self.account.lock().unwrap();
            (
                st.server.clone(),
                matches!(st.status, Status::Denied(_) | Status::SignedOut) || st.client.is_none(),
            )
        };
        if want == have && !(want.is_some() && stuck) {
            return;
        }
        let (client, remote) = {
            let mut st = self.account.lock().unwrap();
            let c = st.client.take();
            let r = st.remote.take();
            *st = State::default();
            (c, r)
        };
        if let Some(c) = client {
            c.stop();
        }
        if let Some(r) = remote {
            self.rt.spawn(async move { r.close().await });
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
                let st = self.account.lock().unwrap();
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
    /// create` on an approved device) or, without one, through the
    /// browser. Either way a new device waits for approval.
    pub fn sign_in_with(self: &Arc<Self>, server: &str, enroll_key: Option<String>) -> Result<()> {
        let server = server.trim().trim_end_matches('/').to_string();
        remotesync_coord::client::ws_url(&server)?;
        self.sign_out();
        self.account.lock().unwrap().enroll_key = enroll_key;
        {
            let mut cfg = self.config.lock().unwrap();
            cfg.account = Some(AccountConfig {
                server,
                login: None,
                id: None,
            });
        }
        self.save_config()?;
        self.start_account();
        Ok(())
    }

    /// Ends this device's session and forgets the account. Paired devices
    /// stay paired (and reachable on the LAN).
    pub fn sign_out(&self) {
        let (client, remote) = {
            let mut st = self.account.lock().unwrap();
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
        if let Some(r) = remote {
            self.rt.spawn(async move { r.close().await });
        }
        write_session(&self.home, None);
        let had = self.config.lock().unwrap().account.take().is_some();
        if had {
            let _ = self.save_config();
        }
        self.notify();
    }

    fn send_server(&self, msg: ClientMsg) -> Result<()> {
        let st = self.account.lock().unwrap();
        let c = st.client.as_ref().ok_or_else(|| anyhow!("not signed in"))?;
        c.send(msg);
        Ok(())
    }

    pub fn rename_account_device(&self, key: &str, name: &str) -> Result<()> {
        self.send_server(ClientMsg::Rename {
            key: key.into(),
            name: name.into(),
        })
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

    /// Creates an enrollment key; it arrives in `State::new_key`.
    pub fn create_enroll_key(&self, label: &str, uses: u32, hours: u32) -> Result<()> {
        self.account.lock().unwrap().new_key = None;
        self.send_server(ClientMsg::CreateKey {
            label: label.into(),
            uses,
            hours,
        })
    }

    pub fn revoke_enroll_key(&self, id: &str) -> Result<()> {
        self.send_server(ClientMsg::RevokeKey { id: id.into() })
    }

    pub fn remove_contact_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::RemoveContact { account })
    }

    /// Approves a pending device of this account: pairs with it (both
    /// users confirm the same code), then signs its endorsement.
    pub async fn approve_device(self: &Arc<Self>, key: &str) -> Result<()> {
        let (account, device) = {
            let st = self.account.lock().unwrap();
            let account = st.account.clone().ok_or_else(|| anyhow!("not signed in"))?;
            if st.me.as_ref().map(|m| m.status) != Some(DeviceStatus::Approved) {
                bail!("this device isn't approved itself yet");
            }
            let d = st
                .devices
                .iter()
                .find(|d| d.key == key)
                .cloned()
                .ok_or_else(|| anyhow!("no such device on the account"))?;
            (account, d)
        };
        let id = endorse::device_id(&device)?;
        self.pair(&Target::Device(id.clone()), Relation::Device)
            .await?;
        if self.config.lock().unwrap().relation(&id) != Some(Relation::Device) {
            bail!("{} accepted only as a contact; not approved", device.name);
        }
        let k = parse_key(key)?;
        let e = Endorsement::sign(account.id, &k, &self.identity.public_key(), now_ms(), |m| {
            self.identity.sign(m)
        })?;
        self.send_server(ClientMsg::Approve { endorsement: e })?;
        if let Some(p) = self.config.lock().unwrap().peer_mut(&id) {
            p.key = Some(key.to_string());
            p.via_account = true;
        }
        let _ = self.save_config();
        self.log(format!("Approved {} for your account", device.name));
        Ok(())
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
                let mut st = self.account.lock().unwrap();
                if !matches!(st.status, Status::SignIn(_)) {
                    st.status = Status::Connecting;
                }
                return Ok(());
            }
            Event::Disconnected { error } => {
                log::info!("account server: {error}");
                self.account.lock().unwrap().status = Status::Offline(error);
                return Ok(());
            }
            Event::Stopped => {
                self.account.lock().unwrap().client = None;
                return Ok(());
            }
            Event::Server(m) => m,
        };
        match msg {
            ServerMsg::Challenge { .. } => {}
            ServerMsg::LoginRequired { url } => {
                self.log(format!("Sign in to your RemoteSync account: {url}"));
                self.account.lock().unwrap().status = Status::SignIn(url.clone());
                self.push_ui_event(UiEvent::OpenUrl(url));
            }
            ServerMsg::LoggedIn { session } => write_session(&self.home, Some(&session)),
            ServerMsg::Welcome { account, me, info } => {
                {
                    let mut cfg = self.config.lock().unwrap();
                    if let Some(a) = cfg.account.as_mut() {
                        a.login = Some(account.login.clone());
                        a.id = Some(account.id);
                    }
                }
                let _ = self.save_config();
                let pending = me.status == DeviceStatus::Pending;
                {
                    let mut st = self.account.lock().unwrap();
                    st.status = Status::Online;
                    st.account = Some(account.clone());
                    st.me = Some(me);
                    st.info = Some(info.clone());
                }
                self.log(format!("Signed in as @{}", account.login));
                if pending {
                    self.log(
                        "This device needs approval: on one of your other devices, open \
                         Settings → Account and approve it (both screens show the same code)."
                            .to_string(),
                    );
                }
                self.ensure_remote(&info).await?;
            }
            ServerMsg::Devices { devices } => self.account_devices(devices),
            ServerMsg::Contacts { contacts } => self.account_contacts(contacts),
            ServerMsg::Introduce { addr, .. } => {
                if let Some(r) = self.account.lock().unwrap().remote.clone() {
                    r.add_peer(&addr)?;
                }
            }
            ServerMsg::Denied { reason } => {
                self.log(format!("Account: {reason}"));
                write_session(&self.home, None);
                let remote = {
                    let mut st = self.account.lock().unwrap();
                    st.status = Status::Denied(reason);
                    st.client = None;
                    st.remote.take()
                };
                if let Some(r) = remote {
                    r.close().await;
                }
            }
            ServerMsg::Keys { keys } => self.account.lock().unwrap().keys = keys,
            ServerMsg::KeyCreated { key, .. } => self.account.lock().unwrap().new_key = Some(key),
            ServerMsg::Error { message } => self.log(format!("Account server: {message}")),
        }
        Ok(())
    }

    /// Binds the iroh endpoint once signed in, and keeps the server told
    /// where it can be reached.
    async fn ensure_remote(self: &Arc<Self>, info: &ServerInfo) -> Result<()> {
        if self.account.lock().unwrap().remote.is_some() {
            return Ok(());
        }
        let allow = self.account.lock().unwrap().allow.clone();
        let cfg = RemoteConfig {
            relay_url: info.relay_url.clone(),
            relay_token: read_session(&self.home),
            relay_quic_port: info.relay_quic_port,
            port: 0,
            loopback: false,
            // Testing: no direct paths at all (measures the relay alone).
            relay_only: std::env::var_os("REMOTESYNC_RELAY_ONLY").is_some(),
        };
        let remote = Remote::bind(
            &self.identity,
            cfg,
            Arc::new(move |k| allow.lock().unwrap().contains(k)),
        )
        .await?;
        self.account.lock().unwrap().remote = Some(remote.clone());

        if self.account.lock().unwrap().passive {
            return Ok(());
        }
        // Incoming connections from anywhere: same handling as on the LAN.
        let node = self.clone();
        let r = remote.clone();
        self.rt.spawn(async move {
            while let Some(res) = r.accept().await {
                let node = node.clone();
                tokio::spawn(async move {
                    let res = async {
                        let s = res?;
                        node.handle_stream(s).await
                    };
                    if let Err(e) = res.await {
                        log::debug!("remote connection: {e:#}");
                    }
                });
            }
        });

        // Presence: now, and whenever the address changes.
        let node = self.clone();
        self.rt.spawn(async move {
            if !remote.online(Duration::from_secs(10)).await {
                log::info!("relay not reachable yet; direct connections only for now");
            }
            loop {
                let addr = remote.addr();
                log::debug!(
                    "presence: relay {:?}, {} direct address(es)",
                    addr.relay,
                    addr.direct.len()
                );
                if node.send_server(ClientMsg::Presence { addr }).is_err() {
                    return;
                }
                tokio::select! {
                    _ = remote.addr_changed() => {}
                    // Re-announce now and then (the server forgets on reconnect).
                    _ = tokio::time::sleep(Duration::from_secs(300)) => {}
                }
                if node.account.lock().unwrap().remote.is_none() {
                    return;
                }
            }
        });
        Ok(())
    }

    fn update_allow(&self) {
        let st = self.account.lock().unwrap();
        let keys: HashSet<[u8; 32]> = st
            .devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .filter_map(|d| parse_key(&d.key).ok())
            .collect();
        *st.allow.lock().unwrap() = keys;
        if let Some(r) = &st.remote {
            for d in st
                .devices
                .iter()
                .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            {
                if let Some(a) = &d.addr {
                    let _ = r.add_peer(a);
                }
            }
        }
    }

    /// The account's devices changed: trust those with a valid chain, add
    /// them as paired devices, drop the ones the account no longer lists.
    fn account_devices(self: &Arc<Self>, devices: Vec<DeviceInfo>) {
        let my_key = hex(&self.identity.public_key());
        let account_id = match &self.account.lock().unwrap().account {
            Some(a) => a.id,
            None => return,
        };
        // Anchors: this device, and every device paired by code as one of
        // ours (LAN pairing, or an earlier approval).
        let mut anchors: HashSet<String> = [my_key.clone()].into();
        {
            let cfg = self.config.lock().unwrap();
            for d in &devices {
                if let Ok(id) = endorse::device_id(d)
                    && cfg.relation(&id) == Some(Relation::Device)
                    && cfg
                        .peer(&id)
                        .is_some_and(|p| !p.via_account || p.key.as_deref() == Some(&d.key))
                {
                    anchors.insert(d.key.clone());
                }
            }
        }
        let trusted = endorse::trusted(account_id, &devices, &anchors);

        let mut logs = Vec::new();
        let mut changed = false;
        {
            let mut st = self.account.lock().unwrap();
            let mut cfg = self.config.lock().unwrap();
            let listed: HashMap<String, &DeviceInfo> =
                devices.iter().map(|d| (d.key.clone(), d)).collect();
            st.me = devices
                .iter()
                .find(|d| d.key == my_key)
                .cloned()
                .or(st.me.take());
            for d in &devices {
                if d.key == my_key {
                    continue;
                }
                let Ok(id) = endorse::device_id(d) else {
                    continue;
                };
                if trusted.contains(&d.key) {
                    match cfg.peer_mut(&id) {
                        // Already paired: fill in what the account knows, but
                        // never raise its access (the user may have made it
                        // a contact on purpose).
                        Some(p) => {
                            if p.key.as_deref() != Some(&d.key) || p.name != d.name {
                                p.key = Some(d.key.clone());
                                p.name = d.name.clone();
                                changed = true;
                            }
                        }
                        None => {
                            cfg.set_person(&id, None);
                            cfg.peers.push(Peer {
                                id: id.clone(),
                                name: d.name.clone(),
                                relation: Relation::Device,
                                key: Some(d.key.clone()),
                                via_account: true,
                                ..Default::default()
                            });
                            cfg.touch(&id);
                            logs.push(format!(
                                "{} (from your account) is now one of your devices",
                                d.name
                            ));
                            changed = true;
                        }
                    }
                } else if st.warned.insert(d.key.clone()) {
                    if d.status == DeviceStatus::Pending {
                        logs.push(format!(
                            "New device \"{}\" wants to join your account. Approve it in Settings → Account.",
                            d.name
                        ));
                    } else {
                        // Listed as approved, but not by anyone this device
                        // trusts: possibly added by the server itself.
                        logs.push(format!(
                            "Warning: \"{}\" ({}) is listed on your account but wasn't approved by a \
                             device this one trusts. It has no access.",
                            d.name,
                            identity::short_id(&id)
                        ));
                    }
                }
            }
            // Account devices the server no longer lists were removed.
            let gone: Vec<(String, String)> = cfg
                .peers
                .iter()
                .filter(|p| {
                    p.via_account
                        && p.relation == Relation::Device
                        && p.key.as_ref().is_some_and(|k| !listed.contains_key(k))
                })
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect();
            for (id, name) in gone {
                cfg.peers.retain(|p| p.id != id);
                logs.push(format!("{name} was removed from your account"));
                changed = true;
            }
            st.trusted = trusted;
            st.devices = devices;
        }
        if changed {
            let _ = self.save_config();
        }
        for l in logs {
            self.log(l);
        }
        self.update_allow();
    }

    /// Contacts changed: their devices become contacts here (grouped
    /// under the person's GitHub login), unverified until a code is
    /// compared; devices of removed contacts go away.
    fn account_contacts(self: &Arc<Self>, contacts: Contacts) {
        let mut logs = Vec::new();
        let mut changed = false;
        {
            let mut st = self.account.lock().unwrap();
            let mut cfg = self.config.lock().unwrap();
            let mut listed: HashSet<String> = HashSet::new();
            for c in &contacts.accepted {
                for d in &c.devices {
                    let Ok(id) = endorse::device_id(d) else {
                        continue;
                    };
                    listed.insert(d.key.clone());
                    if cfg.removed_at(&id).is_some() && cfg.peer(&id).is_none() {
                        continue;
                    }
                    match cfg.peer_mut(&id) {
                        Some(p) => {
                            if p.key.is_none() {
                                p.key = Some(d.key.clone());
                                changed = true;
                            }
                        }
                        None => {
                            cfg.peers.push(Peer {
                                id: id.clone(),
                                name: d.name.clone(),
                                relation: Relation::Contact,
                                key: Some(d.key.clone()),
                                via_account: true,
                                verified: false,
                                ..Default::default()
                            });
                            cfg.set_person(&id, Some(&c.account.login));
                            cfg.touch(&id);
                            logs.push(format!(
                                "Added {} (@{}) as a contact",
                                d.name, c.account.login
                            ));
                            changed = true;
                        }
                    }
                }
            }
            for a in &contacts.invites_in {
                if !st.contacts.invites_in.contains(a) {
                    logs.push(format!(
                        "@{} wants to be your contact. Answer in Settings → Account.",
                        a.login
                    ));
                }
            }
            let gone: Vec<String> = cfg
                .peers
                .iter()
                .filter(|p| {
                    p.via_account
                        && p.relation == Relation::Contact
                        && p.key.as_ref().is_some_and(|k| !listed.contains(k))
                })
                .map(|p| p.id.clone())
                .collect();
            for id in gone {
                cfg.peers.retain(|p| p.id != id);
                cfg.set_person(&id, None);
                changed = true;
            }
            st.contacts = contacts;
        }
        if changed {
            let _ = self.save_config();
            self.contacts_changed();
        }
        for l in logs {
            self.log(l);
        }
        self.update_allow();
    }

    /// The iroh key of a device, if it can be reached through the account.
    pub(crate) fn remote_key(&self, id: &str) -> Option<String> {
        if let Some(k) = self
            .config
            .lock()
            .unwrap()
            .peer(id)
            .and_then(|p| p.key.clone())
        {
            return Some(k);
        }
        let st = self.account.lock().unwrap();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| endorse::device_id(d).is_ok_and(|x| x == id))
            .map(|d| d.key.clone())
    }

    /// Whether the server says this device is online now.
    pub fn online_via_account(&self, id: &str) -> bool {
        let Some(key) = self.remote_key(id) else {
            return false;
        };
        let st = self.account.lock().unwrap();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .any(|d| d.key == key && d.online)
    }

    /// Connects to a device by key through iroh: asks the server to
    /// introduce both sides (so both start punching), then connects.
    pub(crate) async fn connect_remote(&self, key: &str) -> Result<Stream> {
        let (remote, addr, client) = {
            let st = self.account.lock().unwrap();
            let client = if st.passive { None } else { st.client.clone() };
            // Not announced yet: every device attaches to the server's
            // relay, so the key and that relay are enough to reach it.
            let addr = st.addr_of(key).or_else(|| {
                Some(PeerAddr {
                    key: key.to_string(),
                    relay: st.info.as_ref()?.relay_url.clone(),
                    direct: Vec::new(),
                })
            });
            (st.remote.clone(), addr, client)
        };
        let remote = remote.context("not signed in to an account")?;
        let addr = addr.ok_or_else(|| anyhow!("offline"))?;
        remote.add_peer(&addr)?;
        if let Some(c) = client {
            c.send(ClientMsg::Connect { key: key.into() });
        }
        remote.connect(&parse_key(key)?).await
    }
}
