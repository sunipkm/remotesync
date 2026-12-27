//! The coordination service: one WebSocket per signed-in device.
//!
//! Presence (who's online, at which addresses) lives in memory; accounts,
//! devices, sessions and contacts in the database. Every change is pushed
//! to the devices it concerns: the account's own devices, and the devices
//! of accounts that accepted it as a contact.

use remotesync_net::Locked;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use axum::extract::ws::{Message, WebSocket};
use remotesync_coord::PeerAddr;
use remotesync_coord::ids::parse_hex;
use remotesync_coord::proto::{
    Account, Certs, ClientMsg, Contact, Contacts, DeviceInfo, DeviceStatus, HELLO_CONTEXT,
    MAX_FRAME, PROTOCOL, Role, ServerInfo, ServerMsg,
};
use remotesync_net::identity;
use remotesync_net::remote::{hex, parse_key};
use tokio::sync::{mpsc, oneshot};

use crate::auth::{self, Membership, Provider};
use crate::config::Config;
use crate::db::{Db, NewDevice, Registered};

/// How long a sign-in may wait for the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Why the browser's sign-in didn't complete.
#[derive(Debug)]
pub enum LoginError {
    /// Unknown, used or older than [`LOGIN_TIMEOUT`].
    Expired,
    /// GitHub or this server's rules said no (the reason, for people).
    Refused(String),
}
/// A connection silent this long is dropped (clients ping every 25 s).
const IDLE: Duration = Duration::from_secs(90);

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).map_err(|e| anyhow!("no randomness from the OS: {e}"))?;
    Ok(hex(&b))
}

/// An enrollment key the administrator made: shown once, then only its
/// hash is kept.
pub struct IssuedKey {
    pub id: String,
    pub key: String,
    /// What to print.
    pub message: String,
}

/// The administrator's enrollment key for `account`: signs in one device
/// with `role`, within `hours` (0: until used or revoked).
pub fn issue_key(
    db: &Db,
    server: &str,
    account: u64,
    name: &str,
    hours: u32,
    role: Role,
    manage: bool,
) -> Result<IssuedKey> {
    use remotesync_coord::keys;
    let a = db
        .account(account)?
        .ok_or_else(|| anyhow!("no such account"))?;
    let name = keys::name(name).map_err(|e| anyhow!(e))?;
    let id = random_hex(4)?;
    let secret = random_hex(24)?;
    let expires = match hours {
        0 => 0,
        h => crate::db::now_ms() + i64::from(h) * 3_600_000,
    };
    db.create_key(
        &id,
        account,
        &name,
        &keys::hash(&secret),
        expires,
        // The manager preset: Manage, and Stream In (it chooses whom from
        // in its Accept entries for its fleet).
        if manage {
            crate::db::KeyGives::caps(remotesync_coord::caps::Caps {
                manage: true,
                stream_in: true,
                ..remotesync_coord::caps::Caps::preset(role)
            })
        } else {
            crate::db::KeyGives::role(role)
        },
    )?;
    let key = format!("rsk_{id}_{secret}");
    let until = match hours {
        0 => "until it is used or revoked".to_string(),
        h => format!("for {h} hour(s)"),
    };
    let message = format!(
        "{key}\n\nEnrollment key “{name}” ({}) for @{}: signs in one {} device, {until}.\n\
         It is shown only once. On the device:\n  \
         remotesync-cli login {server} --key {key}",
        keys::fingerprint(&id),
        a.login,
        role.as_str(),
    );
    Ok(IssuedKey { id, key, message })
}

/// The account's live enrollment keys, one per line.
pub fn list_keys(db: &Db, account: u64) -> Result<String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    for k in db.keys(account)? {
        let until = match k.expires_ms {
            0 => "no expiry".to_string(),
            ms => format!(
                "expires in {}h",
                ((ms - crate::db::now_ms()).max(0) + 3_599_999) / 3_600_000
            ),
        };
        let _ = writeln!(
            out,
            "{}  {:<24} {:<8} {until}",
            remotesync_coord::keys::fingerprint(&k.id),
            k.label,
            k.role.as_str()
        );
    }
    if out.is_empty() {
        out.push_str("No enrollment keys.\n");
    }
    Ok(out.trim_end().to_string())
}

/// Revokes a key by fingerprint (`1F2E-3D4C`), ID or name.
pub fn revoke_key(db: &Db, account: u64, which: &str) -> Result<String> {
    let id = remotesync_coord::keys::id_from(which);
    let found = db
        .keys(account)?
        .into_iter()
        .find(|k| k.id == id || k.label.eq_ignore_ascii_case(which.trim()));
    let Some(k) = found else {
        bail!("No live enrollment key “{which}” on that account");
    };
    db.revoke_key(account, &k.id, None)?;
    Ok(format!(
        "Revoked enrollment key {} ({})",
        remotesync_coord::keys::fingerprint(&k.id),
        k.label
    ))
}

struct Conn {
    key: String,
    account: u64,
    ip: IpAddr,
    since_ms: i64,
    tx: mpsc::UnboundedSender<ServerMsg>,
    addr: Option<PeerAddr>,
    /// Its app knows pending devices (protocol 1.2): it's shown them, to
    /// approve. Older ones would take them for the account's own.
    sees_pending: bool,
    /// One of its person's own devices (signed in through GitHub, no
    /// capabilities): an admin's gets the managed devices' list.
    user_device: bool,
    /// The device said it's asleep (see `DeviceInfo::asleep`).
    asleep: bool,
    /// Its user isn't using it (see `DeviceInfo::away`).
    away: bool,
}

/// How often a re-check GitHub couldn't answer (unreachable) is tried
/// again.
const RETRY_EVERY: Duration = Duration::from_secs(1800);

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
        let mut m = self.0.locked();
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
    /// The address responder's sockets, until `lib::start` serves them.
    pub(crate) punch: Mutex<Vec<std::net::UdpSocket>>,
    /// Live connections by connection ID. A device may hold several (the
    /// app, and a CLI command run meanwhile); the newest one with an
    /// address is where others reach it, as on the relay.
    conns: Mutex<HashMap<u64, Conn>>,
    /// The collaborator list each account was last sent (its JSON): a
    /// change to another account's devices that it does not see is not
    /// sent to it again.
    sent_contacts: Mutex<HashMap<u64, String>>,
    logins: Mutex<HashMap<String, PendingLogin>>,
    next_conn: AtomicU64,
    limiter: RateLimiter,
    /// Set once the relay runs, so removed devices can be cut off at once.
    pub relay: OnceLock<iroh_relay::server::http_server::RelayService>,
    /// Session hashes the relay admitted each device key with (shown on the
    /// admin screen).
    pub(crate) admitted: Mutex<HashMap<String, HashSet<String>>>,
    started_ms: i64,
    /// The pages for people (`/`, `/install`, `/download/...`).
    pub site: crate::site::Site,
    /// Totals for the admin (see `stats.rs`).
    pub stats: crate::stats::Stats,
    /// A newer server release, from the daily check (see `update.rs`).
    pub update_available: Mutex<Option<String>>,
}

impl App {
    pub fn new(cfg: Config, db: Db, provider: Arc<dyn Provider>) -> Arc<App> {
        // The address responder (see `remotesync_net::punch`): bound now,
        // so the ports devices are told are the ones it has.
        let punch: Vec<std::net::UdpSocket> = cfg
            .relay
            .as_ref()
            .map(|r| r.punch_addrs())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| match crate::config::bind_udp(a) {
                Ok(s) => Some(s),
                Err(e) => {
                    log::warn!("address responder on UDP {a}: {e}");
                    None
                }
            })
            .collect();
        let info = ServerInfo {
            punch_ports: punch
                .iter()
                .filter_map(|s| s.local_addr().ok().map(|a| a.port()))
                .collect(),
            protocol: PROTOCOL.current,
            protocol_min_major: PROTOCOL.min_major,
            relay_url: cfg.relay.as_ref().map(|r| r.url.clone()),
            relay_quic_port: cfg
                .relay
                .as_ref()
                .and_then(|r| r.quic_listen)
                .map(|a| a.port()),
            // Filled in when sent (see `server_info`): it changes.
            github_org: None,
            caps_key: Some(remotesync_net::remote::hex(&db.caps_key())),
            caps_handover: db.caps_handover(),
            caps_handovers: db.caps_handovers(),
            version: crate::VERSION.into(),
            commit: crate::COMMIT.into(),
        };
        let stats = crate::stats::Stats::new(
            db.stats_hours().unwrap_or_else(|e| {
                log::warn!("reading statistics: {e:#}");
                vec![]
            }),
            db.stats_earlier().unwrap_or_else(|e| {
                log::warn!("reading statistics: {e:#}");
                Default::default()
            }),
        );
        let site = crate::site::Site::new((!cfg.releases.is_empty()).then(|| cfg.releases.clone()));
        Arc::new(App {
            cfg,
            db,
            provider,
            info,
            conns: Mutex::new(HashMap::new()),
            sent_contacts: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            limiter: RateLimiter::default(),
            relay: OnceLock::new(),
            admitted: Mutex::new(HashMap::new()),
            started_ms: crate::db::now_ms(),
            site,
            stats,
            update_available: Mutex::new(None),
            punch: Mutex::new(punch),
        })
    }

    /// The client's address: the peer's, or Cloudflare's report of it when
    /// the connection comes from cloudflared on this host.
    /// The client's address. IPv4 clients of a dual-stack listener show as
    /// `::ffff:a.b.c.d`; they're taken as the IPv4 address they are.
    pub fn client_ip(peer: SocketAddr) -> IpAddr {
        peer.ip().to_canonical()
    }

    pub fn allow_connect(&self, ip: IpAddr) -> bool {
        self.limiter.allow(ip, self.cfg.limits.connects_per_minute)
    }

    // ───────────────────────────── sign-in ─────────────────────────────

    /// The browser opened the sign-in link: where to send it.
    pub fn login_redirect(&self, state: &str) -> Option<String> {
        let logins = self.logins.locked();
        let l = logins.get(state)?;
        (l.created.elapsed() < LOGIN_TIMEOUT).then(|| {
            self.provider
                .authorize_url(state, &auth::pkce_challenge(&l.verifier))
        })
    }

    /// GitHub sent the browser back. Returns the login signed in as.
    pub async fn login_callback(
        &self,
        state: &str,
        code: &str,
    ) -> std::result::Result<String, LoginError> {
        let pending = self
            .logins
            .locked()
            .remove(state)
            .ok_or(LoginError::Expired)?;
        let res = self
            .provider
            .complete(code, &pending.verifier)
            .await
            .map_err(|e| format!("{e:#}"))
            .and_then(|id| match self.db.is_banned(id.account.id) {
                Ok(false) => Ok(id),
                Ok(true) => {
                    log::info!("sign-in rejected: @{} is banned", id.account.login);
                    Err("Account banned".to_string())
                }
                Err(e) => Err(format!("{e:#}")),
            });
        let msg = match &res {
            Ok(id) => {
                crate::stats::Counters::bump(&self.stats.counters.sign_ins);
                Ok(id.account.login.clone())
            }
            Err(e) => Err(LoginError::Refused(e.clone())),
        };
        if let Ok(id) = &res {
            log::info!("sign-in: @{} ({})", id.account.login, id.account.id);
        }
        // The device may have gone away meanwhile; nothing to do then.
        let _ = pending.done.send(res);
        msg
    }

    // ─────────────────────────── the socket ───────────────────────────

    /// Serves one device's WebSocket; `exported`: the bytes exported from
    /// its TLS connection, for the server's proof (`None` over plain TCP).
    pub async fn serve_socket(
        self: Arc<Self>,
        mut ws: WebSocket,
        ip: IpAddr,
        exported: Option<[u8; remotesync_coord::proto::SERVER_PROOF_LEN]>,
    ) {
        crate::stats::Counters::bump(&self.stats.counters.connections);
        match self.clone().socket(&mut ws, ip, exported).await {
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

    async fn socket(
        self: Arc<Self>,
        ws: &mut WebSocket,
        ip: IpAddr,
        exported: Option<[u8; remotesync_coord::proto::SERVER_PROOF_LEN]>,
    ) -> Result<()> {
        let nonce = random_hex(32)?;
        send(
            ws,
            &ServerMsg::Challenge {
                nonce: nonce.clone(),
                info: self.server_info(),
                server_proof: exported.map(|e| self.db.prove(&e)),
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
            protocol_min_major,
            cert,
            name,
            platform,
            cli,
            host,
            asleep,
            away,
            proof,
            session,
            enroll_key,
            login_with,
        } = hello
        else {
            bail!("expected hello");
        };
        // The device checked this already (it knows the server's window
        // from the challenge); a device that didn't is turned away.
        let device = remotesync_coord::version::Window {
            current: protocol,
            min_major: protocol_min_major,
        };
        if let Err(m) = PROTOCOL.agree(device) {
            bail!(
                "device protocol {protocol} not supported ({m:?}; the server supports {}, major versions from {})",
                PROTOCOL.current,
                PROTOCOL.min_major
            );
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
            Some(tok) => self
                .db
                .session(tok)?
                .filter(|s| s.device == key)
                .map(|s| (tok.clone(), s.account)),
            None => None,
        };
        let (token, account) = match (resumed, enroll_key) {
            (Some(resumed), _) => {
                // Membership is re-checked hourly in the background; a
                // device coming back re-checks its account sooner.
                if !self.provider.orgs().is_empty() {
                    let app = self.clone();
                    let account = resumed.1;
                    tokio::spawn(async move {
                        app.recheck_account(account, Duration::from_secs(3600))
                            .await;
                    });
                }
                resumed
            }
            // An app signs in through GitHub; a key enrolls a managed
            // device only, and stays unused.
            (None, Some(_)) if !cli => {
                send(
                    ws,
                    &ServerMsg::Denied {
                        reason: "An enrollment key enrolls only a managed device. \
                                 The app signs in through GitHub."
                            .into(),
                    },
                )
                .await?;
                return Ok(());
            }
            (None, Some(k)) => match self.enroll(ws, &k, &key, &cert, &name, &platform).await? {
                Some(v) => v,
                None => return Ok(()),
            },
            (None, None) => {
                use remotesync_coord::proto::LoginWith;
                let new = NewDevice {
                    key: &key,
                    cert: &cert,
                    name: &name,
                    platform: &platform,
                };
                let signed = match login_with {
                    None => self.sign_in(ws, &key, &cert, &name, &platform).await?,
                    Some(LoginWith::Code) => self.sign_in_code(ws, &new).await?,
                    Some(LoginWith::Token(t)) => self.sign_in_token(ws, &new, &t).await?,
                };
                match signed {
                    Some(v) => v,
                    None => return Ok(()),
                }
            }
        };
        let Some(acct) = self.db.account(account)? else {
            bail!("account gone");
        };
        self.db.set_cli(&key, cli, host)?;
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
        let user_device = me.user && me.caps.is_none();
        self.db.seen(&key)?;
        send(
            ws,
            &ServerMsg::Welcome {
                account: acct.clone(),
                me,
                info: self.server_info(),
            },
        )
        .await?;
        send(
            ws,
            &ServerMsg::Owners {
                owners: self.db.owners()?,
            },
        )
        .await?;
        send(
            ws,
            &ServerMsg::Orgs {
                orgs: self.db.orgs_of(account)?,
            },
        )
        .await?;
        let (to_decide, mine) = self.db.requests_for(account)?;
        send(ws, &ServerMsg::Requests { to_decide, mine }).await?;
        send(
            ws,
            &ServerMsg::AwayMinutes {
                minutes: self.db.away_minutes(account)?,
            },
        )
        .await?;
        let (until_ms, reason) = self.db.busy(account)?;
        send(ws, &ServerMsg::Busy { until_ms, reason }).await?;
        let (display, github) = self.db.names(account)?;
        send(
            ws,
            &ServerMsg::Name {
                name: display,
                github,
            },
        )
        .await?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        self.conns.locked().insert(
            conn_id,
            Conn {
                key: key.clone(),
                account,
                ip,
                since_ms: crate::db::now_ms(),
                tx,
                addr: None,
                sees_pending: protocol >= remotesync_coord::version::Version::new(1, 2),
                user_device,
                asleep,
                away,
            },
        );
        // Removed, revoked or banned while it connected: `kick` finds only
        // the devices above, and the session went before it looked.
        // A ban counts by itself: the sign-in may have ended after it.
        let banned = self.db.is_banned(account).unwrap_or(true);
        if banned || !matches!(self.db.session(&token), Ok(Some(_))) {
            self.conns.locked().remove(&conn_id);
            let reason = if banned {
                "Account banned"
            } else if self.db.device(&key)?.is_none() {
                "This device was removed from the account."
            } else {
                "The access of this device was revoked. Sign in again."
            };
            send(
                ws,
                &ServerMsg::Denied {
                    reason: reason.into(),
                },
            )
            .await?;
            return Ok(());
        }
        log::info!(
            "online: {name} ({}) of @{}",
            crate::short(&key, 8),
            acct.login
        );
        self.push_devices(account);
        self.push_contacts(account);
        self.push_to_contacts(account);
        self.push_keys(account);

        let res = self
            .clone()
            .connected(ws, &mut rx, &key, account, &token, conn_id)
            .await;

        let was_live = self.conns.locked().remove(&conn_id).is_some();
        if was_live {
            let _ = self.db.seen(&key);
            self.push_devices(account);
            self.push_to_contacts(account);
        }
        res
    }

    /// Signs a device in with an enrollment key (no browser).
    async fn enroll(
        &self,
        ws: &mut WebSocket,
        enroll_key: &str,
        key: &str,
        cert: &str,
        name: &str,
        platform: &str,
    ) -> Result<Option<(String, u64)>> {
        let Some((account, caps)) = self.db.use_key(enroll_key.trim())? else {
            // Don't make guessing fast.
            tokio::time::sleep(Duration::from_secs(2)).await;
            send(
                ws,
                &ServerMsg::Denied {
                    reason: "The enrollment key is not valid (unknown, used or expired).".into(),
                },
            )
            .await?;
            return Ok(None);
        };
        log::info!(
            "enrollment key used for account {account} ({})",
            caps.role.as_str()
        );
        crate::stats::Counters::bump(&self.stats.counters.enrollments);
        let new = NewDevice {
            key,
            cert,
            name,
            platform,
        };
        self.register(ws, account, &new, Some(caps), false).await
    }

    /// Adds the device to the account and starts a session.
    async fn register(
        &self,
        ws: &mut WebSocket,
        account: u64,
        new: &NewDevice<'_>,
        caps: Option<crate::db::KeyGives>,
        pending: bool,
    ) -> Result<Option<(String, u64)>> {
        let key = new.key;
        let max = if Account::is_service(account) {
            self.cfg.limits.devices_per_service
        } else {
            self.cfg.limits.devices_per_account
        };
        match self.db.register_device(account, new, max, caps, pending)? {
            Registered::Ok(d) if d.status == DeviceStatus::Pending => {
                log::info!(
                    "{} waits for approval on account {account}",
                    crate::short(key, 8)
                );
            }
            Registered::Ok(_) => {}
            Registered::OtherAccount => {
                send(
                    ws,
                    &ServerMsg::Denied {
                        reason:
                            "This device is registered to another account. Remove it from that account first."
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
                        reason: "Device limit exceeded. Remove a device first.".into(),
                    },
                )
                .await?;
                return Ok(None);
            }
            Registered::NameTaken => {
                send(
                    ws,
                    &ServerMsg::Denied {
                        reason: "The device name is in use on this account.".into(),
                    },
                )
                .await?;
                return Ok(None);
            }
        }
        let token = random_hex(32)?;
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
        let state = random_hex(24)?;
        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut logins = self.logins.locked();
            logins.retain(|_, l| l.created.elapsed() < LOGIN_TIMEOUT);
            if logins.len() >= self.cfg.limits.pending_logins {
                bail!("Sign-in attempt quota exceeded: try again shortly");
            }
            logins.insert(
                state.clone(),
                PendingLogin {
                    verifier: random_hex(32)?,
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
                            self.logins.locked().remove(&state);
                            return Ok(None);
                        }
                    },
                }
            }
        };
        self.logins.locked().remove(&state);
        let id = match result {
            Ok(Ok(Ok(id))) => id,
            Ok(Ok(Err(reason))) => {
                send(ws, &ServerMsg::Denied { reason }).await?;
                return Ok(None);
            }
            _ => bail!("Sign-in timed out"),
        };
        self.db.upsert_account(&id.account, id.token.as_ref())?;
        self.db.set_memberships(id.account.id, &id.orgs)?;
        self.memberships_changed(id.account.id);
        let new = NewDevice {
            key,
            cert,
            name,
            platform,
        };
        self.register(ws, id.account.id, &new, None, false).await
    }

    /// Signs a device in with a code the user enters on GitHub (GitHub's
    /// device flow), while the device waits.
    async fn sign_in_code(
        &self,
        ws: &mut WebSocket,
        new: &NewDevice<'_>,
    ) -> Result<Option<(String, u64)>> {
        let code = match self.provider.device_start().await {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("{e:#}");
                send(ws, &ServerMsg::Denied { reason }).await?;
                return Ok(None);
            }
        };
        send(
            ws,
            &ServerMsg::LoginCode {
                url: code.verification_uri.clone(),
                code: code.user_code.clone(),
            },
        )
        .await?;
        let deadline = Instant::now() + Duration::from_secs(code.expires_in).min(LOGIN_TIMEOUT);
        let mut interval = Duration::from_secs(code.interval);
        loop {
            // Wait, while noticing if the device hangs up.
            let wait = tokio::time::sleep(interval);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = &mut wait => break,
                    m = recv(ws) => match m {
                        Ok(Some(_)) => continue,
                        _ => return Ok(None),
                    },
                }
            }
            if Instant::now() > deadline {
                let reason = "The code expired. Sign in again.".to_string();
                send(ws, &ServerMsg::Denied { reason }).await?;
                return Ok(None);
            }
            match self.provider.device_poll(&code.device_code).await {
                Ok(auth::DevicePoll::Pending) => {}
                Ok(auth::DevicePoll::SlowDown) => interval += Duration::from_secs(5),
                Ok(auth::DevicePoll::Done(id)) => return self.signed_in(ws, id, new).await,
                Err(e) => {
                    let reason = format!("{e:#}");
                    send(ws, &ServerMsg::Denied { reason }).await?;
                    return Ok(None);
                }
            }
        }
    }

    /// Signs a device in with a GitHub token: whoever GitHub says it's for
    /// (the same rules as the browser sign-in).
    async fn sign_in_token(
        &self,
        ws: &mut WebSocket,
        new: &NewDevice<'_>,
        token: &str,
    ) -> Result<Option<(String, u64)>> {
        match self.provider.with_token(token).await {
            Ok(id) => self.signed_in(ws, id, new).await,
            Err(e) => {
                let reason = format!("{e:#}");
                send(ws, &ServerMsg::Denied { reason }).await?;
                Ok(None)
            }
        }
    }

    /// GitHub said who it is: the account (and its token, for membership
    /// checks), and this device in it.
    async fn signed_in(
        &self,
        ws: &mut WebSocket,
        id: auth::Identity,
        new: &NewDevice<'_>,
    ) -> Result<Option<(String, u64)>> {
        self.db.upsert_account(&id.account, id.token.as_ref())?;
        self.db.set_memberships(id.account.id, &id.orgs)?;
        self.memberships_changed(id.account.id);
        // A code or a token can be phished or leaked: the device waits for
        // one of the account's devices to approve it (unless it's the first).
        self.register(ws, id.account.id, new, None, true).await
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
        // Devices that speak 1.2 get each certificate once.
        let mut certs = self
            .conns
            .locked()
            .get(&conn_id)
            .is_some_and(|c| c.sees_pending)
            .then(Certs::default);
        loop {
            tokio::select! {
                m = recv_within(ws, IDLE) => {
                    let Some(msg) = m? else { return Ok(()) };
                    if window.0.elapsed() > Duration::from_secs(60) {
                        window = (Instant::now(), 0);
                    }
                    window.1 += 1;
                    if window.1 > self.cfg.limits.messages_per_minute {
                        bail!("too many messages");
                    }
                    if matches!(msg, ClientMsg::SignOut) {
                        self.db.delete_session(token)?;
                        log::info!("signed out: {}", crate::short(key, 8));
                        return Ok(());
                    }
                    // Waiting for approval: only about itself.
                    if !matches!(msg, ClientMsg::Rename { .. } | ClientMsg::Presence { .. } | ClientMsg::Sleeping { .. } | ClientMsg::Away { .. } | ClientMsg::Unknown)
                        && !self.is_approved(key)?
                    {
                        let message = "This device requires approval from another user device".into();
                        send(ws, &ServerMsg::Error { message }).await?;
                        continue;
                    }
                    if matches!(msg, ClientMsg::CreateKey { .. }) {
                        match self.create_key(key, account, &msg) {
                            Ok(created) => send(ws, &created).await?,
                            Err(e) => send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?,
                        }
                        continue;
                    }
                    if let ClientMsg::RevokeKey { id } = &msg {
                        // The sponsor any key; a manager its own.
                        let manager = match self.sponsor_device(account, key) {
                            Ok(()) => None,
                            Err(e) => match self.managing_device(account, key) {
                                Ok(_) => Some(key),
                                Err(_) => {
                                    send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?;
                                    continue;
                                }
                            },
                        };
                        self.db.revoke_key(account, id, manager)?;
                        self.push_keys(account);
                        continue;
                    }
                    // Looked up on GitHub when not signed in here yet.
                    if let ClientMsg::Invite { login } = &msg {
                        if let Err(e) = self.invite(key, account, login).await {
                            send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?;
                        }
                        continue;
                    }
                    // Sent to GitHub, perhaps.
                    if let ClientMsg::InviteMember { id, org, invitee } = &msg {
                        let reply = match self.invite_member(key, account, *org, invitee).await {
                            Ok(pending) => ServerMsg::Invited { id: *id, pending, error: None },
                            Err(e) => ServerMsg::Invited { id: *id, pending: false, error: Some(format!("{e:#}")) },
                        };
                        send(ws, &reply).await?;
                        continue;
                    }
                    if let ClientMsg::Decide { request, approve } = &msg {
                        if let Err(e) = self.decide(key, account, *request, *approve).await {
                            send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?;
                        }
                        continue;
                    }
                    if let Err(e) = self.handle(key, account, conn_id, msg) {
                        send(ws, &ServerMsg::Error { message: format!("{e:#}") }).await?;
                    }
                }
                out = rx.recv() => {
                    // `None`: replaced by a newer connection, or removed.
                    let Some(mut out) = out else { return Ok(()) };
                    if let Some(c) = certs.as_mut() {
                        c.strip(&mut out);
                    }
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
            // From a newer device: nothing this server can do with it.
            ClientMsg::Unknown => {}
            ClientMsg::Directory {
                id,
                org,
                query,
                page,
            } => {
                if query.len() > 256 {
                    bail!("search too long");
                }
                let user_device = self
                    .conns
                    .locked()
                    .get(&conn_id)
                    .is_some_and(|c| c.user_device);
                let mut reply = self.directory(account, user_device, org, &query, page);
                if let ServerMsg::Directory { id: reply_id, .. } = &mut reply {
                    *reply_id = id;
                }
                if let Some(c) = self.conns.locked().get(&conn_id) {
                    let _ = c.tx.send(reply);
                }
            }
            ClientMsg::Converse {
                account: other,
                org,
            } => self.converse(key, account, other, org)?,
            ClientMsg::SetRole {
                org,
                account: other,
                role,
            } => {
                self.sponsor_device(account, key)?;
                self.set_role(account, org, other, role)?;
            }
            // Answered with the socket (they ask GitHub), before here.
            ClientMsg::InviteMember { .. } | ClientMsg::Decide { .. } => {
                bail!("invitations are handled on the connection")
            }
            ClientMsg::OrgSettings { org, settings } => {
                let user_device = self
                    .conns
                    .locked()
                    .get(&conn_id)
                    .is_some_and(|c| c.user_device);
                self.set_org_settings(account, user_device, org, &settings)?;
            }
            ClientMsg::Presence { addr } => {
                if addr.key != key {
                    bail!("presence for another key");
                }
                if addr.direct.len() > 32 {
                    bail!("too many addresses");
                }
                if let Some(c) = self.conns.locked().get_mut(&conn_id) {
                    c.addr = Some(addr);
                }
                self.push_devices(account);
                self.push_to_contacts(account);
            }
            ClientMsg::Connect { key: target } => self.introduce(key, account, conn_id, &target)?,
            ClientMsg::Punch { key: target, offer } => {
                let (t, _) = self.may_reach(key, account, &target)?;
                let conns = self.conns.locked();
                // Its server connection is all a punch needs (not an iroh
                // address).
                let theirs = conns
                    .iter()
                    .filter(|(_, c)| c.key == target)
                    .max_by_key(|(id, _)| **id)
                    .map(|(_, c)| c)
                    .ok_or_else(|| anyhow!("{} is offline", t.name))?;
                let _ = theirs.tx.send(ServerMsg::Punch {
                    from: key.to_string(),
                    offer,
                });
            }
            ClientMsg::Rename { key: target, name } => {
                // A device's name is its own: other devices ask it, and
                // it says so here.
                if target != key {
                    bail!("A device name is set only on the device itself: update RemoteSync");
                }
                self.own_device(account, &target)?;
                self.db.rename(&target, &clean_name(&name))?;
                self.push_devices(account);
                self.push_to_contacts(account);
            }
            ClientMsg::Guests { guests } => {
                let contacts: Vec<u64> =
                    self.db.contacts(account)?.0.iter().map(|a| a.id).collect();
                if self.db.set_guests(key, guests, &contacts)? {
                    self.push_to_contacts(account);
                }
            }
            ClientMsg::Sleeping { asleep } => {
                if let Some(c) = self.conns.locked().get_mut(&conn_id) {
                    c.asleep = asleep;
                }
                log::info!(
                    "{}: {}",
                    crate::short(key, 8),
                    if asleep { "asleep" } else { "awake" }
                );
                self.push_devices(account);
                self.push_to_contacts(account);
            }
            ClientMsg::Away { away } => {
                let changed = match self.conns.locked().get_mut(&conn_id) {
                    Some(c) if c.away != away => {
                        c.away = away;
                        true
                    }
                    _ => false,
                };
                if changed {
                    log::debug!(
                        "{}: {}",
                        crate::short(key, 8),
                        if away { "away" } else { "back" }
                    );
                    self.push_devices(account);
                    self.push_to_contacts(account);
                }
            }
            ClientMsg::SetBusy { until_ms, reason } => {
                self.sponsor_device(account, key)?;
                let now = crate::db::now_ms();
                if let Some(t) = until_ms
                    && (t <= now || t > now + remotesync_coord::proto::BUSY_MAX_MS)
                {
                    bail!("Do not disturb is limited to 24 hours");
                }
                let reason = reason
                    .map(|r| {
                        r.trim()
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(remotesync_coord::proto::BUSY_REASON_MAX)
                            .collect::<String>()
                    })
                    .filter(|r| !r.is_empty());
                self.db.set_busy(account, until_ms, reason.clone())?;
                let reason = reason.filter(|_| until_ms.is_some());
                self.send_account(account, &ServerMsg::Busy { until_ms, reason });
                self.push_to_contacts(account);
            }
            ClientMsg::SetName { name } => {
                self.sponsor_device(account, key)?;
                let name = name
                    .map(|n| clean_display_name(&n))
                    .filter(|n| !n.is_empty());
                self.db.set_display_name(account, name)?;
                let (name, github) = self.db.names(account)?;
                self.send_account(account, &ServerMsg::Name { name, github });
                self.push_contacts(account);
                self.push_to_contacts(account);
            }
            ClientMsg::SetAwayMinutes { minutes } => {
                self.sponsor_device(account, key)?;
                if !(1..=remotesync_coord::proto::AWAY_MINUTES_MAX).contains(&minutes) {
                    bail!(
                        "the away time must be between 1 and {} minutes",
                        remotesync_coord::proto::AWAY_MINUTES_MAX
                    );
                }
                self.db.set_away_minutes(account, minutes)?;
                let msg = ServerMsg::AwayMinutes { minutes };
                for c in self.conns.locked().values() {
                    if c.account == account {
                        let _ = c.tx.send(msg.clone());
                    }
                }
            }
            ClientMsg::Approve { key: target } => {
                self.sponsor_device(account, key)?;
                let d = self.own_device(account, &target)?;
                if self.db.approve_device(account, &target)? {
                    log::info!(
                        "{} approved {} ({})",
                        crate::short(key, 8),
                        &target[..8.min(target.len())],
                        d.name
                    );
                    self.push_devices(account);
                    self.push_to_contacts(account);
                }
            }
            ClientMsg::SetCaps { key: target, caps } => {
                let Some((owner, d)) = self.db.device(&target)? else {
                    bail!("No such device");
                };
                let admin = self.db.account(account)?.is_some_and(|a| a.owner)
                    && self
                        .own_device(account, key)
                        .is_ok_and(|d| d.user && d.caps.is_none());
                // Its sponsor (a user device of its account; service
                // accounts have none) or an admin's user device.
                let sponsor = owner == account
                    && !Account::is_service(owner)
                    && self.sponsor_device(account, key).is_ok();
                let id = remotesync_coord::ids::device_id(&d)?;
                if admin || sponsor {
                    self.check_caps(owner, &id, &caps)?;
                } else if owner == account && self.managing_device(account, key).is_ok() {
                    // A manager: its fleet's, and its own Accept
                    // entries for its fleet.
                    if target == key {
                        self.check_own_fleet_entries(key, &d, Account::is_service(owner), &caps)?;
                    } else if d.manager.as_deref() == Some(key) {
                        self.check_fleet_caps(key, Some(&id), &caps)?;
                    } else {
                        bail!("Not a device of this device's fleet");
                    }
                } else {
                    bail!("Changing a device's capabilities requires its sponsor or an Owner");
                }
                match self.db.set_caps(&target, caps)? {
                    Some(owner) => {
                        log::info!(
                            "{} set the capabilities of {}",
                            crate::short(key, 8),
                            crate::short(&target, 8)
                        );
                        self.push_devices(owner);
                        self.push_to_contacts(owner);
                    }
                    None => bail!("Only managed devices have capabilities"),
                }
            }
            ClientMsg::TakeOver { key: target } => {
                self.sponsor_device(account, key)?;
                if !self.db.account(account)?.is_some_and(|a| a.owner) {
                    bail!("Taking over a device requires the Owner role");
                }
                let collaborators: Vec<u64> = self
                    .db
                    .contacts(account)?
                    .0
                    .into_iter()
                    .map(|a| a.id)
                    .collect();
                let managed = self.db.managed_ids(account)?;
                let from = self
                    .db
                    .move_device(&target, account, &collaborators, &managed)?;
                log::info!(
                    "admin {} took over {}",
                    crate::short(key, 8),
                    crate::short(&target, 8)
                );
                // It reconnects, on its new account.
                self.conns.locked().retain(|_, c| c.key != target);
                for a in [from, account] {
                    self.push_devices(a);
                    self.push_to_contacts(a);
                }
            }
            ClientMsg::Remove { key: target } => {
                // Itself, or (from a user device) another of the
                // account's, or (from a manager) one of its fleet.
                let d = self.own_device(account, &target)?;
                if target != key
                    && self.sponsor_device(account, key).is_err()
                    && !(d.manager.as_deref() == Some(key)
                        && self.managing_device(account, key).is_ok())
                {
                    self.sponsor_device(account, key)?;
                }
                self.remove_device(
                    account,
                    &target,
                    "This device was removed from the account.",
                )?;
            }
            // Answered with the socket (it may ask GitHub), before here.
            ClientMsg::Invite { .. } => bail!("invitations are handled on the connection"),
            ClientMsg::Answer {
                account: from,
                accept,
            } => {
                self.sponsor_device(account, key)?;
                if !self.db.answer(account, from, accept)? {
                    bail!("no such invitation");
                }
                self.push_contacts(account);
                self.push_contacts(from);
            }
            // Answered with the socket (they reply on it), before here.
            ClientMsg::CreateKey { .. } | ClientMsg::RevokeKey { .. } => {
                bail!("enrollment keys are handled on the connection")
            }
            ClientMsg::RemoveContact { account: other } => {
                self.sponsor_device(account, key)?;
                self.db.remove_contact(account, other)?;
                self.collaboration_ended(account, other);
            }
            ClientMsg::Block { account: other } => {
                self.sponsor_device(account, key)?;
                self.db.block(account, other)?;
                // They only see the collaboration end, not the block.
                self.collaboration_ended(account, other);
            }
            ClientMsg::Unblock { account: other } => {
                self.sponsor_device(account, key)?;
                self.db.unblock(account, other)?;
                self.push_contacts(account);
            }
        }
        Ok(())
    }

    /// `account` asks `login` to collaborate. Whether or not that person
    /// has signed in here, the answer is the same: an invitation that
    /// waits for them, so that inviting doesn't tell who uses the server.
    async fn invite(&self, key: &str, account: u64, login: &str) -> Result<()> {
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

    fn create_key(&self, me: &str, account: u64, msg: &ClientMsg) -> Result<ServerMsg> {
        use remotesync_coord::keys;
        let ClientMsg::CreateKey {
            id,
            label,
            hours,
            hash,
            role,
            caps,
        } = msg
        else {
            bail!("not a key request");
        };
        let hours = *hours;
        // A user device (the sponsor), or a manager for its
        // fleet (service accounts' too).
        let managing = match self.sponsor_device(account, me) {
            Ok(()) if Account::is_service(account) => {
                bail!("Service account keys are assigned by the server administrator")
            }
            Ok(()) => false,
            Err(_) if self.managing_device(account, me).is_ok() => true,
            Err(_) if Account::is_service(account) => {
                bail!("Service account keys are assigned by the server administrator")
            }
            Err(e) => return Err(e),
        };
        let gives = match caps {
            Some(c) => {
                c.check()?;
                known_only(c)?;
                // A key isn't handed out without capabilities.
                if c.is_empty() {
                    bail!("Capabilities required");
                }
                if managing {
                    self.check_fleet_caps(me, None, c)?;
                    crate::db::KeyGives::fleet(c.clone(), me)
                } else {
                    crate::db::KeyGives::caps(c.clone())
                }
            }
            None if managing => bail!("Capabilities required"),
            None => crate::db::KeyGives::role(*role),
        };
        if !keys::valid_id(id) || !keys::valid_hash(hash) {
            bail!("malformed enrollment key");
        }
        let label = keys::name(label).map_err(|e| anyhow!(e))?;
        if self.db.keys(account)?.len() >= 20 {
            bail!("Enrollment key quota exceeded: revoke unused keys");
        }
        // 0 hours: no expiry (until it's used or revoked).
        let expires = match hours {
            0 => 0,
            h => crate::db::now_ms() + i64::from(h.min(24 * 30)) * 3_600_000,
        };
        self.db
            .create_key(id, account, &label, hash, expires, gives)?;
        log::info!(
            "enrollment key {id} ({label}) created by {}",
            crate::short(me, 8)
        );
        self.push_keys(account);
        Ok(ServerMsg::KeyCreated { id: id.into() })
    }

    fn push_keys(&self, account: u64) {
        if let Ok(keys) = self.db.keys(account) {
            self.send_account(account, &ServerMsg::Keys { keys });
        }
    }

    /// Device `key` is one of the person's own (signed in through GitHub,
    /// no capabilities, approved): only such a device manages the account
    /// (devices, keys, capabilities, collaborators).
    fn sponsor_device(&self, account: u64, key: &str) -> Result<()> {
        let d = self.own_device(account, key)?;
        if !(d.user && d.caps.is_none() && d.status == DeviceStatus::Approved) {
            bail!("This action requires a user device");
        }
        Ok(())
    }

    /// Device `key` is a manager of `account`: a managed device,
    /// approved, whose capabilities include Manage.
    fn managing_device(&self, account: u64, key: &str) -> Result<DeviceInfo> {
        let d = self.own_device(account, key)?;
        let manage = d
            .caps
            .as_ref()
            .and_then(|c| c.peek())
            .is_some_and(|b| b.caps.manage);
        if d.user || !manage || d.status != DeviceStatus::Approved {
            bail!("This action requires a user device or a manager");
        }
        Ok(d)
    }

    /// The device IDs of manager `manager` and its fleet.
    fn fleet_ids(&self, manager: &str) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();
        for k in self
            .db
            .fleet(manager)?
            .iter()
            .map(String::as_str)
            .chain([manager])
        {
            if let Some((_, d)) = self.db.device(k)? {
                ids.insert(remotesync_coord::ids::device_id(&d)?);
            }
        }
        Ok(ids)
    }

    /// Checks capabilities `caps` that manager `manager` gives a
    /// device of its fleet (ID `target`; `None`: a new one, by a key):
    /// entries name only the fleet and the manager, never people;
    /// SSH Out reaches only them; never Manage.
    fn check_fleet_caps(
        &self,
        manager: &str,
        target: Option<&str>,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Desktop, Devices, Who};
        caps.check()?;
        known_only(caps)?;
        if caps.manage {
            bail!("Granting Manage requires the sponsor or an Owner");
        }
        if !caps.ssh_in.is_empty() {
            bail!("Permitting collaborators to connect over SSH requires the sponsor");
        }
        let gives_desktop = match &caps.accept {
            Accept::Any => false,
            Accept::Selection(es) => es.iter().any(|e| e.gets.desktop != Desktop::None),
        };
        if caps.desktop != Desktop::None || gives_desktop {
            bail!("Granting Remote Desktop requires the sponsor or an Owner");
        }
        let ids = self.fleet_ids(manager)?;
        let entries = match &caps.accept {
            Accept::Any => bail!("Accept: Select the fleet's devices"),
            Accept::Selection(es) => es,
        };
        if entries.len() > 100 {
            bail!("Too many entries");
        }
        for e in entries {
            match &e.who {
                Who::Device(id) if Some(id.as_str()) != target && ids.contains(id) => {}
                Who::Device(_) => bail!("Not a device of this fleet"),
                Who::Person(_) => bail!("Granting access to people requires the sponsor"),
            }
        }
        match &caps.ssh_out {
            Devices::None => {}
            Devices::Any => bail!("SSH Out: Select the fleet's devices"),
            Devices::Only(out) if out.iter().all(|id| ids.contains(id)) => {}
            Devices::Only(_) => bail!("SSH Out: Not a device of this fleet"),
        }
        Ok(())
    }

    /// Checks capabilities `caps` that manager `me` (whose record
    /// is `d`) sets for itself: only its Accept entries for devices of its
    /// fleet change; the rest stays as its sponsor set it. On a service
    /// account, Accept Any gives no one (it has no user devices), so it
    /// may become a selection.
    fn check_own_fleet_entries(
        &self,
        me: &str,
        d: &DeviceInfo,
        service: bool,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Caps, Who};
        caps.check()?;
        known_only(caps)?;
        let Some(now) = d.caps.as_ref().and_then(|c| c.peek()).map(|b| b.caps) else {
            bail!("No capabilities to change");
        };
        let mut ids = self.fleet_ids(me)?;
        ids.remove(&remotesync_coord::ids::device_id(d)?);
        let fleet = |e: &remotesync_coord::caps::Entry| matches!(&e.who, Who::Device(id) if ids.contains(id));
        let rest = |c: &Caps| match &c.accept {
            Accept::Any if service => Caps {
                accept: Accept::Selection(Vec::new()),
                ..c.clone()
            },
            Accept::Any => c.clone(),
            Accept::Selection(es) => Caps {
                accept: Accept::Selection(es.iter().filter(|e| !fleet(e)).cloned().collect()),
                ..c.clone()
            },
        };
        if rest(caps) != rest(&now) {
            bail!("Changing this device's capabilities requires its sponsor or an Owner");
        }
        Ok(())
    }

    /// Checks capabilities `caps` for a device of account `owner` with ID
    /// `target`: entries name the owner or its collaborators, and the
    /// owner's other managed devices; SSH In only collaborators.
    fn check_caps(
        &self,
        owner: u64,
        target: &str,
        caps: &remotesync_coord::caps::Caps,
    ) -> Result<()> {
        use remotesync_coord::caps::{Accept, Who};
        caps.check()?;
        known_only(caps)?;
        let collaborators: HashSet<u64> = self
            .db
            .contacts(owner)?
            .0
            .into_iter()
            .map(|a| a.id)
            .collect();
        let managed = self.db.managed_ids(owner)?;
        let entries = match &caps.accept {
            Accept::Any => &[][..],
            Accept::Selection(es) => es,
        };
        if entries.len() > 100 || caps.ssh_in.len() > 100 {
            bail!("Too many entries");
        }
        if caps.tunnel.len() + caps.listen.len() > 64
            || entries
                .iter()
                .any(|e| e.gets.tunnel.len() + e.gets.listen.len() > 64)
        {
            bail!("Too many port ranges");
        }
        for e in entries {
            match &e.who {
                Who::Person(a) if *a == owner || collaborators.contains(a) => {}
                Who::Person(_) => bail!("Not a collaborator"),
                Who::Device(id) if id != target && managed.contains(id) => {}
                Who::Device(_) => bail!("Not one of this account's managed devices"),
            }
        }
        if caps.ssh_in.iter().any(|a| !collaborators.contains(a)) {
            bail!("Not a collaborator");
        }
        Ok(())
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

    /// Whether device `me` (of `account`) may reach `target`: the
    /// target's record, and whether it's the same account's.
    fn may_reach(&self, me: &str, account: u64, target: &str) -> Result<(DeviceInfo, bool)> {
        let (t_account, t) = self
            .db
            .device(target)?
            .ok_or_else(|| anyhow!("no such device"))?;
        let own = t_account == account;
        if own && (t.status != DeviceStatus::Approved || !self.is_approved(me)?) {
            bail!("Not permitted to connect to that device");
        }
        if !own {
            // Contacts: both devices approved, both accounts agreed.
            if !self.db.are_contacts(account, t_account)?
                || t.status != DeviceStatus::Approved
                || !self.is_approved(me)?
            {
                bail!("Not permitted to connect to that device");
            }
        }
        Ok((t, own))
    }

    fn introduce(&self, me: &str, account: u64, conn_id: u64, target: &str) -> Result<()> {
        let (t, own) = self.may_reach(me, account, target)?;
        let conns = self.conns.locked();
        let me_conn = conns
            .get(&conn_id)
            .filter(|c| c.key == me)
            .ok_or_else(|| anyhow!("not connected"))?;
        let mine = me_conn
            .addr
            .clone()
            .ok_or_else(|| anyhow!("publish presence first"))?;
        let theirs = reachable(&conns, target).ok_or_else(|| anyhow!("{} is offline", t.name))?;
        let Some(their_addr) = theirs.addr.clone() else {
            bail!("{} is offline", t.name);
        };
        crate::stats::Counters::bump(&self.stats.counters.introductions);
        let _ = theirs.tx.send(ServerMsg::Introduce { addr: mine, own });
        let _ = me_conn.tx.send(ServerMsg::Introduce {
            addr: their_addr,
            own,
        });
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
        self.conns.locked().retain(|_, c| {
            if c.key == key {
                let _ = c.tx.send(ServerMsg::Denied {
                    reason: reason.into(),
                });
                false
            } else {
                true
            }
        });
        self.admitted.locked().remove(key);
        if let (Some(relay), Ok(k)) = (self.relay.get(), parse_key(key))
            && let Ok(id) = iroh_base::EndpointId::from_bytes(&k)
        {
            relay.clients().disconnect(id, None);
        }
    }

    // ───────────────────────────── admin ─────────────────────────────

    /// Carries out an admin action, asking GitHub where one needs it.
    pub async fn admin_request(&self, req: crate::admin::Request) -> Result<String> {
        match req {
            crate::admin::Request::AddOrg { login } => self.add_org(&login).await,
            crate::admin::Request::OrgToken { login, token } => {
                self.set_org_token(&login, token).await
            }
            crate::admin::Request::CheckOrg { login } => self.check_org(&login).await,
            req => self.admin(req),
        }
    }

    /// Carries out an admin action; returns what was done.
    pub fn admin(&self, req: crate::admin::Request) -> Result<String> {
        use crate::admin::Request;
        const WHY: &str = "Signed out by the server administrator.";
        match req {
            Request::Subscribe => Ok(String::new()),
            // Looked up on GitHub: see `admin_request`.
            Request::AddOrg { .. } => bail!("adding an organization requires the server's runtime"),
            Request::RemoveOrg { login } => self.remove_org(&login),
            Request::OrgToken { .. } | Request::CheckOrg { .. } => {
                bail!("a GitHub request requires the server's runtime")
            }
            Request::OrgRole {
                login,
                account,
                role,
            } => {
                let org = self
                    .db
                    .orgs()?
                    .into_iter()
                    .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
                    .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
                self.set_role(0, org.id, account, role)?;
                let who = self
                    .db
                    .account(account)?
                    .map_or_else(|| account.to_string(), |a| format!("@{}", a.login));
                Ok(match role {
                    Some(r) => format!("{who} is now {r:?} of {}", org.login),
                    None => format!("{who} no longer has a role in {}", org.login),
                })
            }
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
                let login = self.delete_account_now(account, "Account deleted")?;
                log::info!("admin: deleted @{login}");
                Ok(format!("Deleted @{login}"))
            }
            Request::Ban { account } => {
                let login = self
                    .db
                    .account(account)?
                    .ok_or_else(|| anyhow!("no such account"))?
                    .login;
                // First, so that it cannot sign in again in between.
                self.db.ban(account, &login)?;
                self.delete_account_now(account, "Account banned")?;
                log::info!("admin: banned @{login} ({account})");
                Ok(format!(
                    "Banned @{login}. The account's devices are removed, and the account cannot sign in again"
                ))
            }
            Request::SetOwner { account, owner } => {
                let a = self.db.set_owner(account, owner)?;
                log::info!(
                    "admin: @{} {}",
                    a.login,
                    if owner {
                        "made an Owner"
                    } else {
                        "no longer an Owner"
                    }
                );
                self.push_owners();
                self.push_orgs(account);
                self.push_requests(account);
                self.push_to_contacts(account);
                Ok(if owner {
                    format!("@{} is one of the server's Owners", a.login)
                } else {
                    format!("@{} is no longer an Owner", a.login)
                })
            }
            Request::Unban { account } => {
                if !self.db.unban(account)? {
                    bail!("account {account} is not banned");
                }
                log::info!("admin: unbanned {account}");
                Ok(format!("Lifted the ban on account {account}"))
            }
            Request::Backup { keep } => {
                let b = self
                    .db
                    .backup_into(&crate::db::backups_dir(&self.cfg.database), keep)?;
                log::info!("admin: backed up to {}", b.path.display());
                Ok(backup_message(&b))
            }
            Request::RotateCapsKey => {
                let key = self.db.rotate_caps_key()?;
                log::info!("admin: new key for capabilities {}", crate::short(&key, 16));
                Ok(format!(
                    "New Capability Signing Key: {}…, vouched for by the previous key. \
                     Restart the server to use it",
                    crate::short(&key, 16)
                ))
            }
            Request::CreateService { name } => {
                let a = self.db.create_service_account(&name)?;
                log::info!("admin: created service account @{}", a.login);
                Ok(format!(
                    "Created service account @{} (ID {})",
                    a.login, a.id
                ))
            }
            Request::CreateKey {
                account,
                name,
                hours,
                role,
                manage,
            } => {
                let made = issue_key(
                    &self.db,
                    &self.cfg.public_url,
                    account,
                    &name,
                    hours,
                    role,
                    manage,
                )?;
                log::info!("admin: created enrollment key {} ({name})", made.id);
                self.push_keys(account);
                Ok(made.message)
            }
            Request::Keys { account } => list_keys(&self.db, account),
            Request::RevokeKey { account, key } => {
                let message = revoke_key(&self.db, account, &key)?;
                self.push_keys(account);
                Ok(message)
            }
            Request::SetDeviceKind { key, managed } => {
                let (account, name) = self.db.set_device_user(&key, !managed)?;
                // Its authority follows at once (each request reads the
                // record); its account's devices see the change.
                self.push_devices(account);
                let kind = if managed { "managed" } else { "user" };
                log::info!("admin: {name} recorded as a {kind} device");
                Ok(format!("{name} is recorded as a {kind} device"))
            }
            Request::RemoveDevice { key } => {
                let (account, d) = self
                    .db
                    .device(&key)?
                    .ok_or_else(|| anyhow!("no such device"))?;
                self.remove_device(account, &key, "Removed by the server administrator.")?;
                log::info!("admin: removed device {}", d.name);
                Ok(format!("Removed {}", d.name))
            }
        }
    }

    /// Devices with a live connection now.
    pub fn devices_online(&self) -> u32 {
        let c = self.conns.locked();
        c.values().map(|c| &c.key).collect::<HashSet<_>>().len() as u32
    }

    /// Everything the admin screen shows.
    pub fn admin_snapshot(&self) -> Result<crate::admin::Snapshot> {
        use crate::admin::{AccountView, ConnView, DeviceView, Snapshot};
        let conns: Vec<(u64, String, IpAddr, i64, Vec<String>, u64)> = {
            let c = self.conns.locked();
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
        let on_relay: HashSet<String> = self.admitted.locked().keys().cloned().collect();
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
                        kind: self.db.device_kind(&d.key).unwrap_or_default(),
                        connections: conns.iter().filter(|c| c.1 == d.key).count(),
                        on_relay: on_relay.contains(&d.key),
                        key: d.key,
                        name: d.name,
                        platform: d.platform,
                        status: d.status,
                        last_seen_ms: d.last_seen_ms,
                        role: d.role,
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
                owner: a.owner,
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
            version: crate::version_text(),
            public_url: self.cfg.public_url.clone(),
            relay_url: self.info.relay_url.clone(),
            org: crate::auth::org_names(&self.provider.orgs()),
            orgs: {
                let members = self.db.org_members().unwrap_or_default();
                self.provider
                    .orgs()
                    .into_iter()
                    .map(|o| crate::admin::OrgView {
                        members: members.get(&o.id).copied().unwrap_or(0),
                        token: self.db.org_token(o.id).ok().flatten().is_some(),
                        staff: self
                            .db
                            .staff(o.id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|m| {
                                format!(
                                    "@{} ({})",
                                    m.account.login,
                                    if m.admin { "admin" } else { "inviter" }
                                )
                            })
                            .collect(),
                        id: o.id,
                        login: o.login,
                    })
                    .collect()
            },
            started_ms: self.started_ms,
            now_ms: crate::db::now_ms(),
            pending_logins: self.logins.locked().len(),
            relay_clients: on_relay.len(),
            accounts,
            connections,
            log: crate::logbuf::recent(),
            update: self.update_available.locked().clone(),
            bans: self.db.bans()?,
            stats: self.stats.view(
                self.devices_online(),
                crate::stats::system(&self.cfg.database),
            ),
        })
    }

    /// Deletes an account with its devices, keys and contacts, and cuts its
    /// devices off at once. Returns its login.
    fn delete_account_now(&self, account: u64, why: &str) -> Result<String> {
        let a = self
            .db
            .account(account)?
            .ok_or_else(|| anyhow!("no such account"))?;
        let contacts = self.db.contacts(account)?.0;
        let devices = self.db.devices(account)?;
        self.db.delete_account(account)?;
        for d in &devices {
            self.kick(&d.key, why);
        }
        for c in contacts {
            self.push_contacts(c.id);
        }
        Ok(a.login)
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
        for due in self.due_checks(older_than) {
            self.recheck_one(due).await;
        }
    }

    /// Checks, once, the accounts with no membership recorded (verified
    /// before memberships were recorded), so that the directories list them.
    /// Checks every account's memberships now (their devices hear of any
    /// change): how many are members of `org`.
    async fn check_all(&self, org: u64) -> usize {
        let mut found = 0;
        for due in self.due_checks(Duration::ZERO) {
            let id = due.id;
            self.recheck_one(due).await;
            if self
                .db
                .memberships(id)
                .is_ok_and(|m| m.iter().any(|(o, _)| *o == org))
            {
                found += 1;
            }
        }
        found
    }

    /// `org check`: an organization's members found again, now.
    pub async fn check_org(&self, login: &str) -> Result<String> {
        let org = self
            .db
            .orgs()?
            .into_iter()
            .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
            .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
        let before = self.db.members_of(org.id)?.len();
        let found = self.check_all(org.id).await;
        log::info!(
            "admin: checked {}: {found} member(s), {before} before",
            org.login
        );
        Ok(format!(
            "Checked {}: {found} account(s) on this server are its members ({before} before). \
             An account whose membership GitHub did not report is left unchanged: see the log.",
            org.login
        ))
    }

    pub async fn recheck_unrecorded(&self) {
        for due in self.due_checks(Duration::ZERO) {
            if self.db.memberships(due.id).is_ok_and(|m| m.is_empty()) {
                self.recheck_one(due).await;
            }
        }
    }

    /// Re-checks one account, if it wasn't checked within `older_than`.
    pub async fn recheck_account(&self, account: u64, older_than: Duration) {
        if let Some(due) = self
            .due_checks(older_than)
            .into_iter()
            .find(|d| d.id == account)
        {
            self.recheck_one(due).await;
        }
    }

    /// Accounts not confirmed within `older_than`, nor tried within
    /// [`RETRY_EVERY`] (or `older_than`, if shorter: tests check at once).
    fn due_checks(&self, older_than: Duration) -> Vec<crate::db::ToCheck> {
        let now = crate::db::now_ms();
        let cutoff = now - older_than.as_millis() as i64;
        let retry = now - RETRY_EVERY.min(older_than).as_millis() as i64;
        self.db.accounts_to_check(cutoff, retry).unwrap_or_default()
    }

    async fn recheck_one(&self, due: crate::db::ToCheck) {
        let id = due.id;
        let (checks, renewed) = self.provider.recheck(&due.token).await;
        if let Some(t) = &renewed {
            match self.db.set_gh_token(id, t) {
                Ok(()) => log::info!("account {id}: renewed its GitHub token"),
                Err(e) => log::warn!("account {id}: storing its renewed GitHub token: {e:#}"),
            }
        }
        if checks.iter().any(|c| c.membership == Membership::BadToken) {
            // Membership can't be confirmed any more: access ends, but as
            // "sign in again", not as having left. The dead token is dropped
            // (no point asking with it again); a sign-in stores a fresh one.
            log::warn!(
                "account {id}: GitHub rejects its stored token (revoked, or expired and not \
                 renewable); ending its sessions until it signs in again"
            );
            let _ = self.revoke_account(
                id,
                "The GitHub authentication token expired. Sign in again.",
            );
            let _ = self.db.clear_gh_token(id);
            return;
        }
        // Each organization's finding is recorded; one that couldn't be
        // checked stays as it was.
        if let Err(e) = self.db.set_memberships(id, &checks) {
            log::warn!("account {id}: recording its memberships: {e:#}");
        }
        self.memberships_changed(id);
        let member = checks.is_empty() || checks.iter().any(|c| c.membership == Membership::Member);
        let unknown = checks.iter().any(|c| c.membership == Membership::Unknown);
        if member {
            log::info!("account {id}: membership confirmed");
            let _ = self.db.mark_checked(id);
        } else if unknown {
            let _ = self.db.mark_tried(id);
        } else {
            let why: Vec<String> = checks
                .iter()
                .filter_map(|c| match &c.membership {
                    Membership::NotMember(why) => Some(why.clone()),
                    _ => None,
                })
                .collect();
            log::warn!(
                "account {id} is no longer allowed ({}); ending its sessions",
                why.join("; ")
            );
            let _ = self.revoke_account(
                id,
                "This account is no longer a member of an organization on this server.",
            );
            let _ = self.db.mark_checked(id);
        }
    }

    /// The server's description for devices, with its organizations now.
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            github_org: crate::auth::org_names(&self.provider.orgs()),
            ..self.info.clone()
        }
    }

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
    fn remove_org(&self, login: &str) -> Result<String> {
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

    // ───────────────────────────── pushes ─────────────────────────────

    fn with_presence(&self, mut devices: Vec<DeviceInfo>) -> Vec<DeviceInfo> {
        let conns = self.conns.locked();
        for d in &mut devices {
            let newest = conns
                .iter()
                .filter(|(_, c)| c.key == d.key)
                .max_by_key(|(id, _)| **id)
                .map(|(_, c)| c);
            // Asleep: not online, as far as reaching it goes.
            d.asleep = newest.is_some_and(|c| c.asleep);
            d.online = newest.is_some() && !d.asleep;
            d.away = d.online && newest.is_some_and(|c| c.away);
            d.addr = reachable(&conns, &d.key)
                .filter(|_| !d.asleep)
                .and_then(|c| c.addr.clone());
        }
        devices
    }

    /// Every device hears the new list; each account's contacts are sent
    /// again, so the tag shows on collaborators too.
    fn push_owners(&self) {
        let Ok(owners) = self.db.owners() else {
            return;
        };
        let msg = ServerMsg::Owners { owners };
        let accounts: HashSet<u64> = {
            let conns = self.conns.locked();
            for c in conns.values() {
                let _ = c.tx.send(msg.clone());
            }
            conns.values().map(|c| c.account).collect()
        };
        for a in accounts {
            self.push_contacts(a);
        }
        self.push_managed();
    }

    /// The account's memberships changed: its devices hear, and the
    /// conversations it began through an organization it no longer shares
    /// with the other person end.
    fn memberships_changed(&self, account: u64) {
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

    /// `account` begins a conversation with `other`, both members of `org`.
    fn converse(&self, key: &str, account: u64, other: u64, org: u64) -> Result<()> {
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

    /// The invitation requests `account` decides and asked for, to each of
    /// its connections.
    fn push_requests(&self, account: u64) {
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
    async fn invite_member(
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
    async fn decide(&self, key: &str, account: u64, id: u64, approve: bool) -> Result<()> {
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
    fn push_orgs(&self, account: u64) {
        match self.db.orgs_of(account) {
            Ok(orgs) => self.send_account(account, &ServerMsg::Orgs { orgs }),
            Err(e) => log::warn!("account {account}: its organizations: {e:#}"),
        }
    }

    /// Answers a directory search from `account` (see
    /// [`ClientMsg::Directory`]): for its members, or only its owners if so
    /// set; never from a managed device.
    fn directory(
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
    fn set_org_settings(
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

    fn send_account(&self, account: u64, msg: &ServerMsg) {
        for c in self.conns.locked().values() {
            if c.account == account {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    /// The account's devices, to each of its connections: a pending
    /// device sees only itself; an app that doesn't know pending devices
    /// doesn't see them (it would take them for the account's own).
    /// Every managed device, to the owners' user devices.
    fn push_managed(&self) {
        let Ok(list) = self.db.managed() else {
            return;
        };
        let accounts: Vec<Contact> = list
            .into_iter()
            .filter_map(|(a, devices)| {
                Some(Contact {
                    account: self.db.account(a).ok()??,
                    devices: self.with_presence(devices),
                    org: None,
                    admin: false,
                })
            })
            .collect();
        let msg = ServerMsg::Managed { accounts };
        let owners: HashSet<u64> = self
            .db
            .owners()
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.id)
            .collect();
        for c in self.conns.locked().values() {
            if owners.contains(&c.account) && c.user_device {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    fn push_devices(&self, account: u64) {
        let all = match self.db.devices(account) {
            Ok(d) => self.with_presence(d),
            Err(e) => return log::error!("devices: {e:#}"),
        };
        let all: Vec<DeviceInfo> = all
            .into_iter()
            .map(|mut d| {
                if d.status == DeviceStatus::Pending {
                    d.addr = None;
                }
                d
            })
            .collect();
        let approved: Vec<DeviceInfo> = all
            .iter()
            .filter(|d| d.status == DeviceStatus::Approved)
            .cloned()
            .collect();
        for c in self.conns.locked().values() {
            if c.account != account {
                continue;
            }
            let mine = all.iter().find(|d| d.key == c.key);
            let devices = if mine.is_some_and(|d| d.status == DeviceStatus::Pending) {
                mine.into_iter().cloned().collect()
            } else if c.sees_pending {
                all.clone()
            } else {
                approved.clone()
            };
            let _ = c.tx.send(ServerMsg::Devices { devices });
        }
        self.push_managed();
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
    fn collaboration_ended(&self, a: u64, b: u64) {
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

    fn push_contacts(&self, account: u64) {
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
    fn push_to_contacts(&self, account: u64) {
        if let Ok((accepted, _, _)) = self.db.contacts(account) {
            for a in accepted {
                self.send_contacts(a.id, false);
            }
        }
    }

    pub fn online_count(&self) -> usize {
        self.conns.locked().len()
    }

    pub fn account_of_device(&self, key: &str) -> Option<Account> {
        let (a, _) = self.db.device(key).ok()??;
        self.db.account(a).ok()?
    }
}

/// A display name as kept: trimmed, without control characters, at most
/// [`remotesync_coord::proto::NAME_MAX`] characters.
fn clean_display_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(remotesync_coord::proto::NAME_MAX)
        .collect::<String>()
        .trim()
        .to_string()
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

/// The next message, every frame (pings included) arriving within `idle`
/// of the one before: a device that only pings is alive, and one silent
/// for `idle` is not ("idle").
async fn recv_within<S>(ws: &mut S, idle: Duration) -> Result<Option<ClientMsg>>
where
    S: futures_util::Stream<Item = std::result::Result<Message, axum::Error>> + Unpin,
{
    use futures_util::StreamExt;
    loop {
        let Some(msg) = tokio::time::timeout(idle, ws.next())
            .await
            .map_err(|_| anyhow!("idle"))?
        else {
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

/// What `remotesync-server backup` prints.
pub fn backup_message(b: &crate::db::Backup) -> String {
    let mut m = format!("Saved {} ({} records)", b.path.display(), b.records);
    if b.pruned > 0 {
        m += &format!("; deleted {} older backup(s)", b.pruned);
    }
    m
}

/// Refuses capabilities with fields this server does not know (sent by a
/// newer app): it would sign permissions it cannot check.
fn known_only(caps: &remotesync_coord::caps::Caps) -> Result<()> {
    match caps.unknown().first() {
        Some(f) => bail!("This server does not support the capability “{f}”: update the server"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    /// A device that only pings for longer than the idle time stays; one
    /// silent for it is dropped.
    #[tokio::test]
    async fn pings_keep_a_device_connected() {
        let (tx, rx) =
            tokio::sync::mpsc::unbounded_channel::<std::result::Result<Message, axum::Error>>();
        let mut ws = Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|m| (m, rx))
        }));
        tokio::spawn(async move {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = tx.send(Ok(Message::Ping(Vec::new().into())));
            }
            let _ = tx.send(Ok(Message::Text(r#"{"t":"sync_contacts"}"#.into())));
            // then silent, still open
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(tx);
        });
        let started = Instant::now();
        let first = recv_within(&mut ws, Duration::from_millis(150))
            .await
            .unwrap();
        assert!(first.is_some(), "the message after the pings");
        assert!(started.elapsed() >= Duration::from_millis(400));
        let e = recv_within(&mut ws, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert_eq!(e.to_string(), "idle");
    }
}
