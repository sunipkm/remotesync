//! What the account server says, and what follows from it here.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use remotesync_coord::client::Event;
use remotesync_coord::ids;
use remotesync_coord::proto::{Account, Contacts, DeviceInfo, Member, ServerInfo, ServerMsg};
use remotesync_net::remote::hex;

use super::session::write_session;
use super::{DirectoryPage, NewKey, Status, clean_name, forget_people};
use crate::Locked;
use crate::config::{Config, Peer, Person, Relation};
use crate::node::{Node, UiEvent};

impl Node {
    pub(super) async fn account_events(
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
        self.server_message(msg).await
    }

    /// What the account server says.
    async fn server_message(self: &Arc<Self>, msg: ServerMsg) -> Result<()> {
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
            ServerMsg::Welcome { account, me, info } => self.welcomed(account, me, info).await?,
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
            ServerMsg::Denied { reason } => self.denied(reason).await,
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
            } => self.directory_page(id, members, more, error),
            ServerMsg::Invited { id, pending, error } => self.invited(id, pending, error),
            ServerMsg::Requests { to_decide, mine } => self.account_requests(to_decide, mine),
            ServerMsg::Owners { owners } => self.account_owners(owners),
            ServerMsg::AwayMinutes { minutes } => {
                self.account.locked().away_minutes = Some(minutes);
                self.notify();
            }
            ServerMsg::Name { name, github } => self.account_name(name, github),
            ServerMsg::Busy { until_ms, reason } => {
                let mut st = self.account.locked();
                st.busy = until_ms.map(|t| (t, reason));
                st.busy_kept = true;
                drop(st);
                self.notify();
            }
            ServerMsg::KeyCreated { id } => self.enroll_key_created(id),
            ServerMsg::Error { message } => {
                self.log(format!("Account server: {message}"));
                self.account.locked().server_error = Some(message);
            }
        }
        Ok(())
    }

    /// Signed in: keeps what the server says of this account and device, and
    /// sets up the endpoint.
    async fn welcomed(
        self: &Arc<Self>,
        account: Account,
        me: DeviceInfo,
        info: ServerInfo,
    ) -> Result<()> {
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
        self.ensure_remote(&info).await
    }

    /// The server rejects this device: signed out, and the account's devices
    /// and collaborators forgotten.
    async fn denied(&self, reason: String) {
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

    /// A page of the directory, for the call waiting for it (see
    /// [`Node::directory`]).
    fn directory_page(&self, id: u64, members: Vec<Member>, more: bool, error: Option<String>) {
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

    /// An invitation's result, for the call waiting for it (see
    /// [`Node::invite_member`]).
    fn invited(&self, id: u64, pending: bool, error: Option<String>) {
        let waiting = self.account.locked().invite_waiting.remove(&id);
        if let Some(tx) = waiting {
            let _ = tx.send(match error {
                Some(e) => Err(e),
                None => Ok(pending),
            });
        }
    }

    /// The accounts that own the server.
    fn account_owners(&self, owners: Vec<Account>) {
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

    /// The account's display name, and the one GitHub gives it.
    fn account_name(&self, name: Option<String>, github: Option<String>) {
        let mut st = self.account.locked();
        if let Some(a) = st.account.as_mut() {
            a.name = name.clone().or_else(|| github.clone());
        }
        st.names = Some((name, github));
        drop(st);
        self.notify();
    }

    /// The server took an enrollment key made here: shown once.
    fn enroll_key_created(&self, id: String) {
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
