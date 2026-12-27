//! Sign-in: through the browser, with a GitHub code or token, or with an
//! enrollment key; and the session a device gets by it.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use axum::extract::ws::WebSocket;
use remotesync_coord::proto::{Account, DeviceStatus, ServerMsg};
use remotesync_net::Locked;
use tokio::sync::oneshot;

use super::socket::{recv, send};
use super::{App, random_hex};
use crate::auth::{self};
use crate::db::{NewDevice, Registered};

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

pub struct PendingLogin {
    verifier: String,
    created: Instant,
    done: oneshot::Sender<std::result::Result<auth::Identity, String>>,
}

impl App {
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

    /// Signs a device in with an enrollment key (no browser).
    pub(super) async fn enroll(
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
    pub(super) async fn sign_in(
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
    pub(super) async fn sign_in_code(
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
    pub(super) async fn sign_in_token(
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
}
