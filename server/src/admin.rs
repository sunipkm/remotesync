//! The admin socket: what `remotesync-server tui` attaches to.
//!
//! A Unix socket that only the server's user (and root) can open, beside
//! the server rather than on the network: nothing about it is reachable
//! through the tunnel or the relay. The protocol is JSON lines. A client
//! subscribes and then gets a [`Snapshot`] every second (and right after
//! each action); actions act through the running server, so they take
//! effect at once.
//!
//! The admin can end sessions, remove devices and accounts, and back up
//! the database.

use remotesync_coord::proto::{DeviceStatus, KeyInfo};
use serde::{Deserialize, Serialize};

/// Where the server listens by default (systemd's `RuntimeDirectory`).
pub const DEFAULT_SOCKET: &str = "/run/remotesync/admin.sock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Request {
    /// Snapshots from now on, every second.
    Subscribe,
    /// Ends every session of the account and revokes its enrollment keys;
    /// its devices are disconnected and must sign in again.
    RevokeAccount {
        account: u64,
    },
    /// Deletes the account with its devices, keys and contacts, after
    /// disconnecting them.
    DeleteAccount {
        account: u64,
    },
    /// Records how a device signed in: `managed` (with an enrollment key,
    /// so it does not act as the account's person) or user. For a
    /// device registered before this was recorded.
    SetDeviceKind {
        key: String,
        managed: bool,
    },
    /// Removes one device from its account and disconnects it.
    RemoveDevice {
        key: String,
    },
    /// Copies the database, as it is now, into `backups/` beside it,
    /// keeping the newest `keep` backups if given.
    Backup {
        keep: Option<usize>,
    },
    /// Makes a new key for signing capabilities, vouched for by the old
    /// one; used from the next restart.
    RotateCapsKey,
    /// Makes a service account (machines only, no GitHub).
    CreateService {
        name: String,
    },
    /// Makes an enrollment key for the account; the reply shows it once.
    CreateKey {
        account: u64,
        name: String,
        /// 0: until used or revoked.
        hours: u32,
        role: remotesync_coord::proto::Role,
        /// The device it signs in manages a fleet (Manage).
        #[serde(default)]
        manage: bool,
    },
    /// Deletes the account (as `DeleteAccount`) and refuses it from now on,
    /// by its GitHub ID (renaming doesn't get around it).
    Ban {
        account: u64,
    },
    Unban {
        account: u64,
    },
    /// Tags (or untags) the account as one of the server's owners: shown
    /// next to its name in the apps, and it can't be blocked.
    SetOwner {
        account: u64,
        owner: bool,
    },
    /// The account's live enrollment keys, as text.
    Keys {
        account: u64,
    },
    /// Revokes a key, by fingerprint, ID or name.
    RevokeKey {
        account: u64,
        key: String,
    },
    /// Adds the organization with this GitHub login: its members may sign
    /// in.
    AddOrg {
        login: String,
    },
    /// Removes an organization; accounts left without any membership are
    /// signed out.
    RemoveOrg {
        login: String,
    },
    /// Checks every account's membership of an organization now (as the
    /// periodic check does, without waiting), keeping its token, roles and
    /// settings.
    CheckOrg {
        login: String,
    },
    /// Keeps (or with `None`, forgets) the token of one of an
    /// organization's owners that invites members (checked with GitHub).
    OrgToken {
        login: String,
        token: Option<String>,
    },
    /// Gives an account a role in an organization (by login), or none.
    OrgRole {
        login: String,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
    },
}

/// An organization on the server, for the admin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgView {
    /// GitHub's ID; 0 while not looked up yet.
    pub id: u64,
    pub login: String,
    /// Accounts recorded as its members.
    pub members: usize,
    /// It has a token that invites members.
    #[serde(default)]
    pub token: bool,
    /// Its Admins and Inviters, as `@login` with `(admin)` or `(inviter)`.
    #[serde(default)]
    pub staff: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
// Each is serialized and sent at once; a box would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Snapshot(Snapshot),
    /// The outcome of an action.
    Done {
        ok: bool,
        message: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: String,
    pub public_url: String,
    pub relay_url: Option<String>,
    /// The organizations, as text.
    pub org: Option<String>,
    #[serde(default)]
    pub orgs: Vec<OrgView>,
    pub started_ms: i64,
    pub now_ms: i64,
    /// Sign-ins waiting for the browser.
    pub pending_logins: usize,
    /// Devices the relay admitted (with a live session).
    pub relay_clients: usize,
    pub accounts: Vec<AccountView>,
    /// Live connections to the API, newest first.
    pub connections: Vec<ConnView>,
    /// The latest lines of the server's log, oldest first.
    pub log: Vec<LogLine>,
    /// Totals and the machine's state (see `stats.rs`).
    #[serde(default)]
    pub stats: crate::stats::View,
    /// A newer server release (`sudo remotesync-server update`).
    #[serde(default)]
    pub update: Option<String>,
    /// Banned accounts, newest first.
    #[serde(default)]
    pub bans: Vec<crate::db::Ban>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountView {
    pub id: u64,
    pub login: String,
    pub name: Option<String>,
    /// Tagged as one of the server's owners.
    #[serde(default)]
    pub owner: bool,
    pub devices: Vec<DeviceView>,
    /// Live enrollment keys.
    pub keys: Vec<KeyInfo>,
    /// Logins of accepted contacts.
    pub contacts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceView {
    pub key: String,
    pub name: String,
    pub platform: String,
    pub status: DeviceStatus,
    pub last_seen_ms: i64,
    /// Live API connections (the app, and a CLI command meanwhile).
    pub connections: usize,
    /// Admitted to the relay.
    pub on_relay: bool,
    /// What it may do with files (from its enrollment key).
    #[serde(default)]
    pub role: remotesync_coord::proto::Role,
    /// How it signed in: "user", "managed", or either with
    /// "(assumed)" when that was not recorded (see `Db::device_kind`).
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnView {
    pub account: u64,
    pub login: String,
    pub key: String,
    pub name: String,
    /// The client's address (Cloudflare's report of it behind the tunnel).
    pub ip: String,
    pub since_ms: i64,
    /// Addresses it published for direct connections (empty for a CLI
    /// command, which doesn't accept connections).
    pub direct: Vec<String>,
    pub on_relay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub ms: i64,
    pub level: String,
    pub text: String,
}

pub fn encode<T: Serialize>(m: &T) -> anyhow::Result<Vec<u8>> {
    let mut v = serde_json::to_vec(m)?;
    v.push(b'\n');
    Ok(v)
}

#[cfg(unix)]
pub use server::{ask, listen};

#[cfg(unix)]
mod server {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};

    use super::{Request, Response, Snapshot, encode};
    use crate::app::App;

    const SNAPSHOT_EVERY: Duration = Duration::from_secs(1);
    /// A client that doesn't read what it's sent for this long is dropped.
    const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
    const MAX_REQUEST: usize = 4096;

    /// Listens on `path` (owner-only) and serves admin clients until the
    /// server stops.
    pub async fn listen(app: &Arc<App>, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent()
            && !dir.exists()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if path.exists() {
            if UnixStream::connect(path).await.is_ok() {
                bail!(
                    "{} is in use; another server may be running",
                    path.display()
                );
            }
            // Left by a server that died.
            std::fs::remove_file(path)?;
        }
        let listener =
            UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        log::info!("admin socket on {}", path.display());
        let app = Arc::downgrade(app);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let Some(app) = app.upgrade() else { return };
                tokio::spawn(async move {
                    if let Err(e) = serve(app, stream).await {
                        log::debug!("admin client: {e:#}");
                    }
                });
            }
        });
        Ok(())
    }

    /// For the admin commands: the running server's snapshot, and the
    /// outcome of `req` if given. `Ok(None)` when no server is listening
    /// on `path` (then they use the database directly).
    pub async fn ask(
        path: &Path,
        req: Option<Request>,
    ) -> Result<Option<(Snapshot, Option<String>)>> {
        let stream = match UnixStream::connect(path).await {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "opening {} (run the command as the service's user: sudo -u remotesync …)",
                        path.display()
                    )
                });
            }
        };
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut next = async || -> Result<Response> {
            let line = tokio::time::timeout(WRITE_TIMEOUT, lines.next_line())
                .await
                .context("the server did not answer")??
                .context("the server closed the connection")?;
            Ok(serde_json::from_str(&line)?)
        };
        write.write_all(&encode(&Request::Subscribe)?).await?;
        let snap = loop {
            if let Response::Snapshot(s) = next().await? {
                break s;
            }
        };
        let Some(req) = req else {
            return Ok(Some((snap, None)));
        };
        write.write_all(&encode(&req)?).await?;
        loop {
            if let Response::Done { ok, message } = next().await? {
                if !ok {
                    bail!("{message}");
                }
                return Ok(Some((snap, Some(message))));
            }
        }
    }

    async fn serve(app: Arc<App>, stream: UnixStream) -> Result<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut subscribed = false;
        let mut tick = tokio::time::interval(SNAPSHOT_EVERY);
        loop {
            let mut out = Vec::new();
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line? else { return Ok(()) };
                    if line.len() > MAX_REQUEST {
                        bail!("request too long");
                    }
                    let req: Request = serde_json::from_str(&line)?;
                    if req == Request::Subscribe {
                        subscribed = true;
                    } else {
                        let (ok, message) = match app.admin_request(req).await {
                            Ok(m) => (true, m),
                            Err(e) => (false, format!("{e:#}")),
                        };
                        out.push(Response::Done { ok, message });
                    }
                    if subscribed {
                        out.push(Response::Snapshot(app.admin_snapshot()?));
                    }
                }
                _ = tick.tick(), if subscribed => {
                    out.push(Response::Snapshot(app.admin_snapshot()?));
                }
            }
            for r in out {
                tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&encode(&r)?))
                    .await
                    .context("client too slow")??;
            }
        }
    }
}
