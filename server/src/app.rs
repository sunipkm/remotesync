//! The coordination service: one WebSocket per signed-in device.
//!
//! Presence (who's online, at which addresses) lives in memory; accounts,
//! devices, sessions and contacts in the database. Every change is pushed
//! to the devices it concerns: the account's own devices, and the devices
//! of accounts that accepted it as a contact.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use axum::extract::ws::{Message, WebSocket};
use remotesync_coord::PeerAddr;
use remotesync_coord::endorse::{Endorsement, parse_hex};
use remotesync_coord::proto::{
    Account, ClientMsg, Contact, Contacts, DeviceInfo, DeviceStatus, HELLO_CONTEXT, MAX_FRAME,
    PROTOCOL, ServerInfo, ServerMsg,
};
use remotesync_net::identity;
use remotesync_net::remote::{hex, parse_key};
use tokio::sync::{mpsc, oneshot};

use crate::auth::{self, Membership, Provider};
use crate::config::Config;
use crate::db::{Db, Registered};

/// How long a sign-in may wait for the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// A connection silent this long is dropped (clients ping every 25 s).
const IDLE: Duration = Duration::from_secs(90);

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("OS randomness");
    hex(&b)
}

struct Conn {
    key: String,
    account: u64,
    /// Hash of the session it signed in with.
    session: String,
    ip: IpAddr,
    since_ms: i64,
    tx: mpsc::UnboundedSender<ServerMsg>,
    addr: Option<PeerAddr>,
}

pub struct PendingLogin {
    verifier: String,
    created: Instant,
    done: oneshot::Sender<std::result::Result<auth::Identity, String>>,
}

/// Fixed-window counter per client address.
#[derive(Default)]
struct RateLimiter(Mutex<HashMap<IpAddr, (Instant, u32)>>);

impl RateLimiter {
    fn allow(&self, ip: IpAddr, per_minute: u32) -> bool {
        let mut m = self.0.lock().unwrap();
        let now = Instant::now();
        if m.len() > 10_000 {
            m.retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(60));
        }
        let e = m.entry(ip).or_insert((now, 0));
        if now.duration_since(e.0) >= Duration::from_secs(60) {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1 <= per_minute
    }
}

pub struct App {
    pub cfg: Config,
    pub db: Db,
    pub provider: Arc<dyn Provider>,
    pub info: ServerInfo,
    /// Live connections by connection ID. A device may hold several (the
    /// app, and a CLI command run meanwhile); the newest one with an
    /// address is where others reach it, as on the relay.
    conns: Mutex<HashMap<u64, Conn>>,
    logins: Mutex<HashMap<String, PendingLogin>>,
    next_conn: AtomicU64,
    limiter: RateLimiter,
    /// Set once the relay runs, so removed devices can be cut off at once.
    pub relay: OnceLock<iroh_relay::server::http_server::RelayService>,
    /// Session hashes the relay admitted each device key with, so that
    /// ending a session elsewhere (the admin commands) also cuts the relay.
    pub(crate) admitted: Mutex<HashMap<String, HashSet<String>>>,
    started_ms: i64,
}

impl App {
    pub fn new(cfg: Config, db: Db, provider: Arc<dyn Provider>) -> Arc<App> {
        let info = ServerInfo {
            protocol: PROTOCOL,
            relay_url: cfg.relay.as_ref().map(|r| r.url.clone()),
            relay_quic_port: cfg
                .relay
                .as_ref()
                .and_then(|r| r.quic_listen)
                .map(|a| a.port()),
            github_org: provider.org().map(String::from),
        };
        Arc::new(App {
            cfg,
            db,
            provider,
            info,
            conns: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            limiter: RateLimiter::default(),
            relay: OnceLock::new(),
            admitted: Mutex::new(HashMap::new()),
            started_ms: crate::db::now_ms(),
        })
    }

    /// The client's address: the peer's, or Cloudflare's report of it when
    /// the connection comes from cloudflared on this host.
    pub fn client_ip(&self, peer: SocketAddr, headers: &axum::http::HeaderMap) -> IpAddr {
        if self.cfg.behind_cloudflare
            && peer.ip().is_loopback()
            && let Some(ip) = headers
                .get("cf-connecting-ip")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse().ok())
        {
            return ip;
        }
        peer.ip()
    }

    pub fn allow_connect(&self, ip: IpAddr) -> bool {
        self.limiter.allow(ip, self.cfg.limits.connects_per_minute)
    }

    // ───────────────────────────── sign-in ─────────────────────────────

    /// The browser opened the sign-in link: where to send it.
    pub fn login_redirect(&self, state: &str) -> Option<String> {
        let logins = self.logins.lock().unwrap();
        let l = logins.get(state)?;
        (l.created.elapsed() < LOGIN_TIMEOUT).then(|| {
            self.provider
                .authorize_url(state, &auth::pkce_challenge(&l.verifier))
        })
    }

    /// GitHub sent the browser back. Returns the text to show.
    pub async fn login_callback(
        &self,
        state: &str,
        code: &str,
    ) -> std::result::Result<String, String> {
        let pending = self.logins.lock().unwrap().remove(state).ok_or(
            "This sign-in link has expired or was already used. Start again from the app.",
        )?;
        let res = self
            .provider
            .complete(code, &pending.verifier)
            .await
            .map_err(|e| format!("{e:#}"));
        let msg = match &res {
            Ok(id) => Ok(format!(
                "Signed in as @{}. You can close this tab and return to RemoteSync.",
                id.account.login
            )),
            Err(e) => Err(format!("Sign-in failed: {e}")),
        };
        if let Ok(id) = &res {
            log::info!("sign-in: @{} ({})", id.account.login, id.account.id);
        }
        // The device may have gone away meanwhile; nothing to do then.
        let _ = pending.done.send(res);
        msg
    }

    // ─────────────────────────── the socket ───────────────────────────

    pub async fn serve_socket(self: Arc<Self>, mut ws: WebSocket, ip: IpAddr) {
        match self.clone().socket(&mut ws, ip).await {
            Ok(()) => {}
            Err(e) => {
                log::debug!("{ip}: {e:#}");
                let _ = send(
                    &mut ws,
                    &ServerMsg::Error {
                        message: format!("{e:#}"),
                    },
                )
                .await;
            }
        }
        let _ = ws.send(Message::Close(None)).await;
    }

    async fn socket(self: Arc<Self>, ws: &mut WebSocket, ip: IpAddr) -> Result<()> {
        let nonce = random_hex(32);
        send(
            ws,
            &ServerMsg::Challenge {
                nonce: nonce.clone(),
                info: self.info.clone(),
            },
        )
        .await?;
        let hello = match tokio::time::timeout(Duration::from_secs(30), recv(ws)).await {
            Ok(Ok(Some(m))) => m,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("no hello"),
        };
        let ClientMsg::Hello {
            protocol,
            cert,
            name,
            platform,
            proof,
            session,
            enroll_key,
        } = hello
        else {
            bail!("expected hello");
        };
        if protocol != PROTOCOL {
            bail!("protocol {protocol} not supported (server speaks {PROTOCOL})");
        }
        let cert_der = parse_hex(&cert)?;
        let key = identity::cert_public_key(&cert_der)
            .ok_or_else(|| anyhow!("not an Ed25519 certificate"))?;
        let proof = parse_hex(&proof)?;
        let proof: [u8; 64] = proof.try_into().map_err(|_| anyhow!("bad proof"))?;
        let mut signed = HELLO_CONTEXT.to_vec();
        signed.extend_from_slice(&parse_hex(&nonce)?);
        if !identity::verify(&key, &signed, &proof) {
            bail!("proof of key failed");
        }
        let key = hex(&key);
        let name = clean_name(&name);
        let platform: String = platform.chars().take(32).collect();

        // Resume, or sign in through the browser.
        let resumed = match &session {
            Some(tok) => self.db.session(tok)?.filter(|s| s.device == key),
            None => None,
        };
        let (token, account) = match (resumed, enroll_key) {
            (Some(s), _) => (session.unwrap(), s.account),
            (None, Some(k)) => match self.enroll(ws, &k, &key, &cert, &name, &platform).await? {
                Some(v) => v,
                None => return Ok(()),
            },
            (None, None) => match self.sign_in(ws, &key, &cert, &name, &platform).await? {
                Some(v) => v,
                None => return Ok(()),
            },
        };
        let Some(acct) = self.db.account(account)? else {
            bail!("account gone");
        };
        let Some((_, me)) = self.db.device(&key)? else {
            send(
                ws,
                &ServerMsg::Denied {
                    reason: "This device was removed from the account.".into(),
                },
            )
            .await?;
            return Ok(());
        };
        self.db.seen(&key)?;
        send(
            ws,
            &ServerMsg::Welcome {
                account: acct.clone(),
                me,
                info: self.info.clone(),
            },
        )
        .await?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        self.conns.lock().unwrap().insert(
            conn_id,
            Conn {
                key: key.clone(),
                account,
                session: crate::db::hash_token(&token),
                ip,
                since_ms: crate::db::now_ms(),
                tx,
                addr: None,
            },
        );
        log::info!("online: {name} ({}) of @{}", &key[..8], acct.login);
        self.push_devices(account);
        self.push_contacts(account);
        self.push_to_contacts(account);
        self.push_keys(account);

        let res = self
            .clone()
            .connected(ws, &mut rx, &key, account, &token, conn_id)
            .await;

        let was_live = self.conns.lock().unwrap().remove(&conn_id).is_some();
        if was_live {
            let _ = self.db.seen(&key);
            self.push_devices(account);
            self.push_to_contacts(account);
        }
        res
    }

    /// Signs a device in with an enrollment key (no browser). The device
    /// joins the account pending, like any other new device.
    async fn enroll(
        &self,
        ws: &mut WebSocket,
        enroll_key: &str,
        key: &str,
        cert: &str,
        name: &str,
        platform: &str,
    ) -> Result<Option<(String, u64)>> {
        let Some(account) = self.db.use_key(enroll_key.trim())? else {
            // Don't make guessing fast.
            tokio::time::sleep(Duration::from_secs(2)).await;
            send(
                ws,
                &ServerMsg::Denied {
                    reason: "That enrollment key isn't valid (unknown, used up or expired).".into(),
                },
            )
            .await?;
            return Ok(None);
        };
        log::info!("enrollment key used for account {account}");
        self.register(ws, account, key, cert, name, platform).await
    }

    /// Adds the device to the account and starts a session.
    async fn register(
        &self,
        ws: &mut WebSocket,
        account: u64,
        key: &str,
        cert: &str,
        name: &str,
        platform: &str,
    ) -> Result<Option<(String, u64)>> {
        match self.db.register_device(
            account,
            key,
            cert,
            name,
            platform,
            self.cfg.limits.devices_per_account,
        )? {
            Registered::Ok(_) => {}
            Registered::OtherAccount => {
                send(
                    ws,
                    &ServerMsg::Denied {
                        reason:
                            "This device is registered to another account. Remove it there first."
                                .into(),
                    },
                )
                .await?;
                return Ok(None);
            }
            Registered::TooManyDevices => {
                send(
                    ws,
                    &ServerMsg::Denied {
                        reason: "This account has too many devices. Remove one first.".into(),
                    },
                )
                .await?;
                return Ok(None);
            }
        }
        let token = random_hex(32);
        self.db.create_session(&token, key, account)?;
        send(
            ws,
            &ServerMsg::LoggedIn {
                session: token.clone(),
            },
        )
        .await?;
        Ok(Some((token, account)))
    }

    /// Runs the browser sign-in for a device without a session. Returns the
    /// new session and its account, or `None` if refused (already told).
    async fn sign_in(
        &self,
        ws: &mut WebSocket,
        key: &str,
        cert: &str,
        name: &str,
        platform: &str,
    ) -> Result<Option<(String, u64)>> {
        let state = random_hex(24);
        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut logins = self.logins.lock().unwrap();
            logins.retain(|_, l| l.created.elapsed() < LOGIN_TIMEOUT);
            if logins.len() >= self.cfg.limits.pending_logins {
                bail!("too many sign-ins in progress; try again shortly");
            }
            logins.insert(
                state.clone(),
                PendingLogin {
                    verifier: random_hex(32),
                    created: Instant::now(),
                    done: done_tx,
                },
            );
        }
        let url = format!(
            "{}/v1/login/{state}",
            self.cfg.public_url.trim_end_matches('/')
        );
        send(ws, &ServerMsg::LoginRequired { url }).await?;

        // Wait for the browser, while noticing if the device hangs up.
        let result = {
            let wait = tokio::time::timeout(LOGIN_TIMEOUT, done_rx);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    r = &mut wait => break r,
                    m = recv(ws) => match m {
                        Ok(Some(_)) => continue,
                        _ => {
                            self.logins.lock().unwrap().remove(&state);
                            return Ok(None);
                        }
                    },
                }
            }
        };
        self.logins.lock().unwrap().remove(&state);
        let id = match result {
            Ok(Ok(Ok(id))) => id,
            Ok(Ok(Err(reason))) => {
                send(ws, &ServerMsg::Denied { reason }).await?;
                return Ok(None);
            }
            _ => bail!("sign-in timed out"),
        };
        self.db.upsert_account(&id.account, id.token.as_deref())?;
        self.register(ws, id.account.id, key, cert, name, platform)
            .await
    }

    async fn connected(
        self: Arc<Self>,
        ws: &mut WebSocket,
        rx: &mut mpsc::UnboundedReceiver<ServerMsg>,
        key: &str,
        account: u64,
        token: &str,
        conn_id: u64,
    ) -> Result<()> {
        let mut window = (Instant::now(), 0u32);
        loop {
            tokio::select! {
                m = tokio::time::timeout(IDLE, recv(ws)) => {
                    let Some(msg) = m.map_err(|_| anyhow!("idle"))?? else { return Ok(()) };
                    if window.0.elapsed() > Duration::from_secs(60) {
                        window = (Instant::now(), 0);
                    }
                    window.1 += 1;
                    if window.1 > self.cfg.limits.messages_per_minute {
                        bail!("too many messages");
                    }
                    if matches!(msg, ClientMsg::SignOut) {
                        self.db.delete_session(token)?;
                        log::info!("signed out: {}", &key[..8]);
                        return Ok(());
                    }
                    if let ClientMsg::CreateKey { label, uses, hours } = &msg {
                        match self.create_key(key, account, label, *uses, *hours) {
                            Ok(created) => send(ws, &created).await?,
                            Err(e) => send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?,
                        }
                        continue;
                    }
                    if let ClientMsg::RevokeKey { id } = &msg {
                        self.db.revoke_key(account, id)?;
                        self.push_keys(account);
                        continue;
                    }
                    if let Err(e) = self.handle(key, account, conn_id, msg) {
                        send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?;
                    }
                }
                out = rx.recv() => {
                    // `None`: replaced by a newer connection, or removed.
                    let Some(out) = out else { return Ok(()) };
                    let end = matches!(out, ServerMsg::Denied { .. });
                    send(ws, &out).await?;
                    if end {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn handle(&self, key: &str, account: u64, conn_id: u64, msg: ClientMsg) -> Result<()> {
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::SignOut => bail!("unexpected message"),
            ClientMsg::Presence { addr } => {
                if addr.key != key {
                    bail!("presence for another key");
                }
                if addr.direct.len() > 32 {
                    bail!("too many addresses");
                }
                if let Some(c) = self.conns.lock().unwrap().get_mut(&conn_id) {
                    c.addr = Some(addr);
                }
                self.push_devices(account);
                self.push_to_contacts(account);
            }
            ClientMsg::Connect { key: target } => self.introduce(key, account, conn_id, &target)?,
            ClientMsg::Approve { endorsement } => self.approve(key, account, endorsement)?,
            ClientMsg::Rename { key: target, name } => {
                self.own_device(account, &target)?;
                self.db.rename(&target, &clean_name(&name))?;
                self.push_devices(account);
                self.push_to_contacts(account);
            }
            ClientMsg::Remove { key: target } => {
                self.own_device(account, &target)?;
                // A pending device may only remove itself.
                if target != key && !self.is_approved(key)? {
                    bail!("only an approved device can remove other devices");
                }
                self.remove_device(
                    account,
                    &target,
                    "This device was removed from the account.",
                )?;
            }
            ClientMsg::Invite { login } => {
                let login = login.trim().trim_start_matches('@');
                let other = self
                    .db
                    .account_by_login(login)?
                    .ok_or_else(|| anyhow!("@{login} hasn't signed in to this server yet"))?;
                self.db.invite(account, other.id)?;
                self.push_contacts(account);
                self.push_contacts(other.id);
            }
            ClientMsg::Answer {
                account: from,
                accept,
            } => {
                if !self.db.answer(account, from, accept)? {
                    bail!("no such invitation");
                }
                self.push_contacts(account);
                self.push_contacts(from);
            }
            ClientMsg::CreateKey { .. } | ClientMsg::RevokeKey { .. } => {
                unreachable!("handled with the socket")
            }
            ClientMsg::RemoveContact { account: other } => {
                self.db.remove_contact(account, other)?;
                self.push_contacts(account);
                self.push_contacts(other);
            }
        }
        Ok(())
    }

    fn create_key(
        &self,
        me: &str,
        account: u64,
        label: &str,
        uses: u32,
        hours: u32,
    ) -> Result<ServerMsg> {
        if !self.is_approved(me)? {
            bail!("only an approved device can create enrollment keys");
        }
        if self.db.keys(account)?.len() >= 20 {
            bail!("too many enrollment keys; revoke some first");
        }
        let uses = uses.clamp(1, 20);
        let hours = hours.clamp(1, 24 * 30);
        let id = random_hex(4);
        let secret = random_hex(24);
        let expires = crate::db::now_ms() + i64::from(hours) * 3_600_000;
        self.db
            .create_key(&id, account, &clean_name(label), &secret, uses, expires)?;
        log::info!("enrollment key {id} created by {}", &me[..8]);
        self.push_keys(account);
        Ok(ServerMsg::KeyCreated {
            id: id.clone(),
            key: format!("rsk_{id}_{secret}"),
        })
    }

    fn push_keys(&self, account: u64) {
        if let Ok(keys) = self.db.keys(account) {
            self.send_account(account, &ServerMsg::Keys { keys });
        }
    }

    fn own_device(&self, account: u64, key: &str) -> Result<DeviceInfo> {
        match self.db.device(key)? {
            Some((a, d)) if a == account => Ok(d),
            _ => bail!("no such device on this account"),
        }
    }

    fn is_approved(&self, key: &str) -> Result<bool> {
        Ok(matches!(self.db.device(key)?, Some((_, d)) if d.status == DeviceStatus::Approved))
    }

    fn introduce(&self, me: &str, account: u64, conn_id: u64, target: &str) -> Result<()> {
        let (t_account, t) = self
            .db
            .device(target)?
            .ok_or_else(|| anyhow!("no such device"))?;
        let own = t_account == account;
        if !own {
            // Contacts: both devices approved, both accounts agreed.
            if !self.db.are_contacts(account, t_account)?
                || t.status != DeviceStatus::Approved
                || !self.is_approved(me)?
            {
                bail!("not allowed to connect to that device");
            }
        }
        let conns = self.conns.lock().unwrap();
        let me_conn = conns
            .get(&conn_id)
            .filter(|c| c.key == me)
            .ok_or_else(|| anyhow!("not connected"))?;
        let mine = me_conn
            .addr
            .clone()
            .ok_or_else(|| anyhow!("publish presence first"))?;
        let theirs = reachable(&conns, target).ok_or_else(|| anyhow!("{} is offline", t.name))?;
        let their_addr = theirs.addr.clone().expect("reachable has an address");
        let _ = theirs.tx.send(ServerMsg::Introduce { addr: mine, own });
        let _ = me_conn.tx.send(ServerMsg::Introduce {
            addr: their_addr,
            own,
        });
        Ok(())
    }

    fn approve(&self, me: &str, account: u64, e: Endorsement) -> Result<()> {
        if e.account != account || e.by != me {
            bail!("endorsement must be by this device, for this account");
        }
        if !self.is_approved(me)? {
            bail!("only an approved device can approve others");
        }
        let target = self.own_device(account, &e.key)?;
        if target.status == DeviceStatus::Approved {
            return Ok(());
        }
        e.verify()?;
        self.db.approve(&e.key, &e)?;
        log::info!("approved: {} by {}", &e.key[..8], &me[..8]);
        self.push_devices(account);
        self.push_to_contacts(account);
        Ok(())
    }

    /// Removes a device: its sessions end, its connection and relay
    /// access are cut, and everyone who could see it is told.
    pub fn remove_device(&self, account: u64, key: &str, reason: &str) -> Result<()> {
        self.db.remove_device(key)?;
        self.kick(key, reason);
        log::info!("removed: {}", &key[..8.min(key.len())]);
        self.push_devices(account);
        self.push_to_contacts(account);
        Ok(())
    }

    fn kick(&self, key: &str, reason: &str) {
        self.conns.lock().unwrap().retain(|_, c| {
            if c.key == key {
                let _ = c.tx.send(ServerMsg::Denied {
                    reason: reason.into(),
                });
                false
            } else {
                true
            }
        });
        self.admitted.lock().unwrap().remove(key);
        if let (Some(relay), Ok(k)) = (self.relay.get(), parse_key(key))
            && let Ok(id) = iroh_base::EndpointId::from_bytes(&k)
        {
            relay.clients().disconnect(id, None);
        }
    }

    /// Applies session changes made outside this process (the admin
    /// commands `revoke` and `delete-account`): connections and relay
    /// clients whose session no longer exists are cut off.
    pub fn reconcile(&self) -> Result<()> {
        let live = self.db.live_sessions()?;
        let reason = "This device's session was ended by the server's administrator.";
        let mut gone = Vec::new();
        let mut accounts = HashSet::new();
        self.conns.lock().unwrap().retain(|_, c| {
            accounts.insert(c.account);
            if live.contains(&c.session) {
                return true;
            }
            let _ = c.tx.send(ServerMsg::Denied {
                reason: reason.into(),
            });
            gone.push(c.key.clone());
            false
        });
        let mut cut = Vec::new();
        self.admitted.lock().unwrap().retain(|key, sessions| {
            sessions.retain(|h| live.contains(h));
            if sessions.is_empty() {
                cut.push(key.clone());
            }
            !sessions.is_empty()
        });
        if gone.is_empty() && cut.is_empty() {
            return Ok(());
        }
        if let Some(relay) = self.relay.get() {
            for key in &cut {
                if let Ok(k) = parse_key(key)
                    && let Ok(id) = iroh_base::EndpointId::from_bytes(&k)
                {
                    relay.clients().disconnect(id, None);
                }
            }
        }
        gone.sort();
        gone.dedup();
        for key in &gone {
            log::info!("session ended by admin: {}", &key[..8.min(key.len())]);
        }
        // Accounts may have gone too: refresh everyone's view.
        for a in accounts {
            self.push_devices(a);
            self.push_contacts(a);
        }
        Ok(())
    }

    // ───────────────────────────── admin ─────────────────────────────

    /// Carries out an admin action; returns what was done.
    pub fn admin(&self, req: crate::admin::Request) -> Result<String> {
        use crate::admin::Request;
        const WHY: &str = "Signed out by the server's administrator.";
        match req {
            Request::Subscribe => Ok(String::new()),
            Request::RevokeAccount { account } => {
                let a = self
                    .db
                    .account(account)?
                    .ok_or_else(|| anyhow!("no such account"))?;
                self.revoke_account(account, WHY)?;
                log::info!("admin: revoked @{}", a.login);
                Ok(format!("Signed out @{}", a.login))
            }
            Request::DeleteAccount { account } => {
                let a = self
                    .db
                    .account(account)?
                    .ok_or_else(|| anyhow!("no such account"))?;
                let contacts = self.db.contacts(account)?.0;
                let devices = self.db.devices(account)?;
                self.db.delete_account(account)?;
                for d in &devices {
                    self.kick(
                        &d.key,
                        "This account was deleted by the server's administrator.",
                    );
                }
                for c in contacts {
                    self.push_contacts(c.id);
                }
                log::info!("admin: deleted @{}", a.login);
                Ok(format!("Deleted @{}", a.login))
            }
            Request::RemoveDevice { key } => {
                let (account, d) = self
                    .db
                    .device(&key)?
                    .ok_or_else(|| anyhow!("no such device"))?;
                self.remove_device(account, &key, "Removed by the server's administrator.")?;
                log::info!("admin: removed device {}", d.name);
                Ok(format!("Removed {}", d.name))
            }
        }
    }

    /// Everything the admin screen shows.
    pub fn admin_snapshot(&self) -> Result<crate::admin::Snapshot> {
        use crate::admin::{AccountView, ConnView, DeviceView, Snapshot};
        let conns: Vec<(u64, String, IpAddr, i64, Vec<String>, u64)> = {
            let c = self.conns.lock().unwrap();
            let mut v: Vec<_> = c
                .iter()
                .map(|(id, c)| {
                    let direct = c
                        .addr
                        .as_ref()
                        .map(|a| a.direct.iter().map(|d| d.to_string()).collect())
                        .unwrap_or_default();
                    (c.account, c.key.clone(), c.ip, c.since_ms, direct, *id)
                })
                .collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.5));
            v
        };
        let on_relay: HashSet<String> = self.admitted.lock().unwrap().keys().cloned().collect();
        let mut accounts = Vec::new();
        let mut names: HashMap<String, (String, String)> = HashMap::new();
        for (a, _) in self.db.accounts()? {
            let devices: Vec<DeviceView> = self
                .db
                .devices(a.id)?
                .into_iter()
                .map(|d| {
                    names.insert(d.key.clone(), (a.login.clone(), d.name.clone()));
                    DeviceView {
                        connections: conns.iter().filter(|c| c.1 == d.key).count(),
                        on_relay: on_relay.contains(&d.key),
                        key: d.key,
                        name: d.name,
                        platform: d.platform,
                        status: d.status,
                        last_seen_ms: d.last_seen_ms,
                    }
                })
                .collect();
            accounts.push(AccountView {
                devices,
                keys: self.db.keys(a.id)?,
                contacts: self
                    .db
                    .contacts(a.id)?
                    .0
                    .into_iter()
                    .map(|c| c.login)
                    .collect(),
                id: a.id,
                login: a.login,
                name: a.name,
            });
        }
        let connections = conns
            .into_iter()
            .map(|(account, key, ip, since_ms, direct, _)| {
                let (login, name) = names.get(&key).cloned().unwrap_or_default();
                ConnView {
                    account,
                    login,
                    name,
                    on_relay: on_relay.contains(&key),
                    key,
                    ip: ip.to_string(),
                    since_ms,
                    direct,
                }
            })
            .collect();
        Ok(Snapshot {
            version: env!("CARGO_PKG_VERSION").into(),
            public_url: self.cfg.public_url.clone(),
            relay_url: self.info.relay_url.clone(),
            org: self.info.github_org.clone(),
            started_ms: self.started_ms,
            now_ms: crate::db::now_ms(),
            pending_logins: self.logins.lock().unwrap().len(),
            relay_clients: on_relay.len(),
            accounts,
            connections,
            log: crate::logbuf::recent(),
        })
    }

    /// Ends every session of an account (e.g. it left the organisation).
    pub fn revoke_account(&self, account: u64, reason: &str) -> Result<()> {
        self.db.delete_sessions_of_account(account)?;
        self.db.delete_keys_of_account(account)?;
        for d in self.db.devices(account)? {
            self.kick(&d.key, reason);
        }
        Ok(())
    }

    /// Re-checks organisation membership with each account's stored token.
    pub async fn recheck_members(&self, older_than: Duration) {
        let cutoff = crate::db::now_ms() - older_than.as_millis() as i64;
        let Ok(list) = self.db.accounts_to_check(cutoff) else {
            return;
        };
        for (id, token) in list {
            match self.provider.recheck(&token).await {
                Membership::Member => {
                    let _ = self.db.mark_checked(id);
                }
                Membership::NotMember => {
                    log::warn!("account {id} is no longer allowed; ending its sessions");
                    let _ = self.revoke_account(
                        id,
                        "Your account is no longer allowed on this server (organisation membership).",
                    );
                    let _ = self.db.mark_checked(id);
                }
                Membership::Unknown => {}
            }
        }
    }

    // ───────────────────────────── pushes ─────────────────────────────

    fn with_presence(&self, mut devices: Vec<DeviceInfo>) -> Vec<DeviceInfo> {
        let conns = self.conns.lock().unwrap();
        for d in &mut devices {
            d.online = conns.values().any(|c| c.key == d.key);
            d.addr = reachable(&conns, &d.key).and_then(|c| c.addr.clone());
        }
        devices
    }

    fn send_account(&self, account: u64, msg: &ServerMsg) {
        for c in self.conns.lock().unwrap().values() {
            if c.account == account {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    fn push_devices(&self, account: u64) {
        match self.db.devices(account) {
            Ok(d) => self.send_account(
                account,
                &ServerMsg::Devices {
                    devices: self.with_presence(d),
                },
            ),
            Err(e) => log::error!("devices: {e:#}"),
        }
    }

    fn contacts_of(&self, account: u64) -> Result<Contacts> {
        let (accepted, invites_in, invites_out) = self.db.contacts(account)?;
        let accepted = accepted
            .into_iter()
            .map(|a| -> Result<Contact> {
                let devices = self
                    .db
                    .devices(a.id)?
                    .into_iter()
                    .filter(|d| d.status == DeviceStatus::Approved)
                    .collect();
                Ok(Contact {
                    account: a,
                    devices: self.with_presence(devices),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Contacts {
            accepted,
            invites_in,
            invites_out,
        })
    }

    fn push_contacts(&self, account: u64) {
        match self.contacts_of(account) {
            Ok(contacts) => self.send_account(account, &ServerMsg::Contacts { contacts }),
            Err(e) => log::error!("contacts: {e:#}"),
        }
    }

    /// Tells `account`'s contacts that its devices changed.
    fn push_to_contacts(&self, account: u64) {
        if let Ok((accepted, _, _)) = self.db.contacts(account) {
            for a in accepted {
                self.push_contacts(a.id);
            }
        }
    }

    pub fn online_count(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    pub fn account_of_device(&self, key: &str) -> Option<Account> {
        let (a, _) = self.db.device(key).ok()??;
        self.db.account(a).ok()?
    }
}

/// A device's newest connection that published an address.
fn reachable<'a>(conns: &'a HashMap<u64, Conn>, key: &str) -> Option<&'a Conn> {
    conns
        .iter()
        .filter(|(_, c)| c.key == key && c.addr.is_some())
        .max_by_key(|(id, _)| **id)
        .map(|(_, c)| c)
}

/// Device names: printable, trimmed, at most 64 characters.
fn clean_name(name: &str) -> String {
    let n: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if n.is_empty() { "device".into() } else { n }
}

async fn send(ws: &mut WebSocket, msg: &ServerMsg) -> Result<()> {
    ws.send(Message::Text(serde_json::to_string(msg)?.into()))
        .await?;
    Ok(())
}

/// The next client message; `None` when the socket closed.
async fn recv(ws: &mut WebSocket) -> Result<Option<ClientMsg>> {
    loop {
        let Some(msg) = ws.recv().await else {
            return Ok(None);
        };
        match msg? {
            Message::Text(t) => {
                if t.len() > MAX_FRAME {
                    bail!("message too large");
                }
                return Ok(Some(serde_json::from_str(&t)?));
            }
            Message::Close(_) => return Ok(None),
            _ => continue,
        }
    }
}
