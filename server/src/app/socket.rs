//! One device's WebSocket: the hello, the greeting, and the connection
//! until it ends.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use axum::extract::ws::{Message, WebSocket};
use remotesync_coord::ids::parse_hex;
use remotesync_coord::proto::{
    Account, Certs, ClientMsg, DeviceInfo, HELLO_CONTEXT, MAX_FRAME, PROTOCOL, ServerMsg,
};
use remotesync_net::remote::hex;
use remotesync_net::{Locked, identity};
use tokio::sync::mpsc;

use super::{App, Conn, clean_name, random_hex};
use crate::db::NewDevice;
use remotesync_coord::version::Version;

/// A connection silent this long is dropped (clients ping every 25 s).
const IDLE: Duration = Duration::from_secs(90);

impl App {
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
        let Some((nonce, hello)) = self.challenge(ws, exported).await? else {
            return Ok(());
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
        check_protocol(protocol, protocol_min_major)?;
        let key = proven_key(&cert, &proof, &nonce)?;
        let key = hex(&key);
        let name = clean_name(&name);
        let platform: String = platform.chars().take(32).collect();

        let new = NewDevice {
            key: &key,
            cert: &cert,
            name: &name,
            platform: &platform,
        };
        let Some((token, account)) = self
            .authenticate(ws, &new, cli, session, enroll_key, login_with)
            .await?
        else {
            return Ok(());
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
        self.welcome(ws, account, acct.clone(), me).await?;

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
        // A ban counts by itself: the sign-in may have ended after it. It is
        // looked up last: a ban is recorded before it ends the session, so
        // a session that a ban ended is not taken for a removal.
        let ended = !matches!(self.db.session(&token), Ok(Some(_)));
        let banned = self.db.is_banned(account).unwrap_or(true);
        if banned || ended {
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

    /// Challenges the device to prove its key; returns the nonce it signs,
    /// and what it answered (`None`: it hung up).
    async fn challenge(
        &self,
        ws: &mut WebSocket,
        exported: Option<[u8; remotesync_coord::proto::SERVER_PROOF_LEN]>,
    ) -> Result<Option<(String, ClientMsg)>> {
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
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("no hello"),
        };
        Ok(Some((nonce, hello)))
    }

    /// The device's session and its account: the one it resumes, or a new
    /// one by an enrollment key or a sign-in. `None` if refused (already
    /// told), or if it hung up.
    async fn authenticate(
        self: &Arc<Self>,
        ws: &mut WebSocket,
        new: &NewDevice<'_>,
        cli: bool,
        session: Option<String>,
        enroll_key: Option<String>,
        login_with: Option<remotesync_coord::proto::LoginWith>,
    ) -> Result<Option<(String, u64)>> {
        // Resume, or sign in through the browser.
        let resumed = match &session {
            Some(tok) => self
                .db
                .session(tok)?
                .filter(|s| s.device == new.key)
                .map(|s| (tok.clone(), s.account)),
            None => None,
        };
        match (resumed, enroll_key) {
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
                Ok(Some(resumed))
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
                Ok(None)
            }
            (None, Some(k)) => {
                self.enroll(ws, &k, new.key, new.cert, new.name, new.platform)
                    .await
            }
            (None, None) => {
                use remotesync_coord::proto::LoginWith;
                match login_with {
                    None => {
                        self.sign_in(ws, new.key, new.cert, new.name, new.platform)
                            .await
                    }
                    Some(LoginWith::Code) => self.sign_in_code(ws, new).await,
                    Some(LoginWith::Token(t)) => self.sign_in_token(ws, new, &t).await,
                }
            }
        }
    }

    /// Tells a device that signed in about its account: the Owners, its
    /// organizations and requests, and its settings.
    async fn welcome(
        &self,
        ws: &mut WebSocket,
        account: u64,
        acct: Account,
        me: DeviceInfo,
    ) -> Result<()> {
        send(
            ws,
            &ServerMsg::Welcome {
                account: acct,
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
        Ok(())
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
}

/// Refuses a device whose protocol this server does not speak.
fn check_protocol(protocol: Version, protocol_min_major: u32) -> Result<()> {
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
    Ok(())
}

/// The device's public key, from its certificate `cert`, once `proof` shows
/// that it holds the private one: its signature of `nonce`.
fn proven_key(cert: &str, proof: &str, nonce: &str) -> Result<[u8; 32]> {
    let cert_der = parse_hex(cert)?;
    let key = identity::cert_public_key(&cert_der)
        .ok_or_else(|| anyhow!("not an Ed25519 certificate"))?;
    let proof = parse_hex(proof)?;
    let proof: [u8; 64] = proof.try_into().map_err(|_| anyhow!("bad proof"))?;
    let mut signed = HELLO_CONTEXT.to_vec();
    signed.extend_from_slice(&parse_hex(nonce)?);
    if !identity::verify(&key, &signed, &proof) {
        bail!("proof of key failed");
    }
    Ok(key)
}

pub(super) async fn send(ws: &mut WebSocket, msg: &ServerMsg) -> Result<()> {
    ws.send(Message::Text(serde_json::to_string(msg)?.into()))
        .await?;
    Ok(())
}

/// The next client message; `None` when the socket closed.
pub(super) async fn recv(ws: &mut WebSocket) -> Result<Option<ClientMsg>> {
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
