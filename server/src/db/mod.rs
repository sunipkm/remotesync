//! The server's state on disk: accounts, devices, sessions, enrollment
//! keys, contacts. One [redb] file (pure Rust, crash-safe transactions),
//! open in one process at a time: the running server. The admin commands
//! go through it (the admin socket) while it runs.
//!
//! Each table maps a text key to a JSON record. Session tokens and
//! enrollment-key secrets are stored only as BLAKE3 hashes. There are few
//! rows (one per account, device, session), so lookups other than by key
//! scan a table.

mod accounts;
mod backup;
mod contacts;
mod devices;
mod keys;
mod orgs;
mod requests;
mod sessions;
mod signing;
mod stats;

use std::path::Path;

use anyhow::{Context, Result, bail};
use redb::{Database, ReadableDatabase, ReadableTable, Table, TableDefinition, WriteTransaction};
use remotesync_coord::caps::{self, Caps};
use remotesync_coord::proto::Role;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use backup::restrict;

pub use accounts::{Ban, ToCheck};
pub use backup::{Backup, backups_dir};
pub use devices::{NewDevice, Registered};
pub use keys::KeyGives;
pub use orgs::{DIRECTORY_PAGE, OrgRoles};
pub use requests::{Decided, REQUEST_DAYS};
pub use sessions::Session;

/// The database, the key capabilities are signed with (kept in it), and
/// the previous key's word for it, if it was changed.
pub struct Db(Database, ed25519_dalek::SigningKey, Vec<caps::Handover>);

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn hash_token(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

type Def = TableDefinition<'static, &'static str, &'static [u8]>;
/// Account ID (decimal) → [`AccountRec`].
const ACCOUNTS: Def = TableDefinition::new("accounts");
/// Device key (hex) → [`DeviceRec`].
const DEVICES: Def = TableDefinition::new("devices");
/// Session token hash → [`SessionRec`].
const SESSIONS: Def = TableDefinition::new("sessions");
/// Enrollment key ID → [`KeyRec`].
const KEYS: Def = TableDefinition::new("enroll_keys");
/// "<lower account ID>:<higher account ID>" → [`ContactRec`].
const CONTACTS: Def = TableDefinition::new("contacts");
/// Hour (zero-padded hours since 1970) -> `stats::Hour`: totals only.
const STATS: Def = TableDefinition::new("stats_hours");
/// The key in [`STATS`] of the dropped hours' sum.
const STATS_EARLIER: &str = "earlier";
/// "<blocker ID>:<blocked ID>" → [`BlockRec`]: one account blocked another.
const BLOCKS: Def = TableDefinition::new("blocks");
/// Account ID → [`BanRec`]: refused by the server's administrator.
const BANS: Def = TableDefinition::new("bans");
/// The server's own values: [`CAPS_SEED`].
const META: Def = TableDefinition::new("meta");
/// The organizations whose members may sign in, by GitHub ID.
const ORGS: Def = TableDefinition::new("orgs");
/// Who is a member of which, as last found: `account:org`.
const MEMBERSHIPS: Def = TableDefinition::new("memberships");
/// "<org ID>:<account ID>" → [`RoleRec`]: an appointed Admin or Inviter.
const ROLES: Def = TableDefinition::new("org_roles");
/// Request ID → [`RequestRec`]: an invitation waiting for vetting, or
/// decided.
const REQUESTS: Def = TableDefinition::new("invite_requests");
/// The last request ID given, in [`META`].
const LAST_REQUEST: &str = "last_request";

/// Account ID → [`InvitedRec`]: someone invited who hasn't signed in yet.
const INVITED: Def = TableDefinition::new("invited");
/// The seed of the key capabilities are signed with (hex).
const CAPS_SEED: &str = "caps_seed";
/// The previous key's word for the current one (see `caps::Handover`).
const CAPS_HANDOVER: &str = "caps_handover";
/// Every handover, oldest first.
const CAPS_HANDOVERS: &str = "caps_handovers";
const ALL: [Def; 14] = [
    ACCOUNTS,
    DEVICES,
    SESSIONS,
    KEYS,
    CONTACTS,
    STATS,
    BLOCKS,
    BANS,
    META,
    ORGS,
    MEMBERSHIPS,
    INVITED,
    ROLES,
    REQUESTS,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RoleRec {
    role: remotesync_coord::proto::OrgRole,
    /// Who appointed it (0: the server's administrator).
    by: u64,
    at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequestRec {
    org: u64,
    from: u64,
    invitee: String,
    created_ms: i64,
    state: RequestRecState,
    #[serde(default)]
    decided_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum RequestRecState {
    Pending,
    Sent { by: u64 },
    Declined { by: u64 },
    Failed { by: u64, why: String },
    Expired,
}

/// A GitHub account invited before it signed in: its login, as GitHub
/// gave it, shown to the inviter until the account signs in.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InvitedRec {
    login: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrgRec {
    login: String,
    added_ms: i64,
    #[serde(default)]
    settings: remotesync_coord::proto::OrgSettings,
    /// A GitHub token of one of its owners, with Members: write, that
    /// invites members (`rsadmin org token`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MemberRec {
    /// An owner of the organization.
    owner: bool,
    /// When the membership was last found.
    checked_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AccountRec {
    login: String,
    /// The GitHub profile name, from the last sign-in.
    name: Option<String>,
    /// The display name its user set: shown instead of `name`.
    #[serde(default)]
    display_name: Option<String>,
    /// GitHub token (scope `read:org`), kept only with an organisation
    /// configured, for the membership re-check.
    gh_token: Option<String>,
    /// Renews `gh_token` when it expires (GitHub's expiring tokens).
    #[serde(default)]
    gh_refresh: Option<String>,
    /// When `gh_token` expires (Unix ms); `None`: it doesn't.
    #[serde(default)]
    gh_expires_ms: Option<i64>,
    created_ms: i64,
    /// When membership was last confirmed (or the person signed in).
    checked_ms: i64,
    /// When a re-check was last tried, whatever came of it (paces retries
    /// of a token GitHub rejects).
    #[serde(default)]
    tried_ms: i64,
    /// One of the server's Owners (stored as `admin` before).
    #[serde(default, alias = "admin")]
    owner: bool,
    /// Minutes unused before the account's devices count as away (unset:
    /// the default).
    #[serde(default)]
    away_minutes: Option<u32>,
    /// Do not disturb until then (Unix milliseconds).
    #[serde(default)]
    busy_until_ms: Option<i64>,
    #[serde(default)]
    busy_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceRec {
    account: u64,
    cert: String,
    name: String,
    platform: String,
    created_ms: i64,
    last_seen_ms: i64,
    /// From the enrollment key that signed it in.
    #[serde(default)]
    role: Role,
    /// Waits for approval by one of the account's devices (signed in with
    /// a GitHub code or token).
    #[serde(default)]
    pending: bool,
    /// A headless device, as it says each time it connects.
    #[serde(default)]
    cli: bool,
    /// A host device (protocol 1.8), as it says each time it connects.
    #[serde(default)]
    host: bool,
    /// Its capabilities (see `remotesync_coord::caps`): from its
    /// enrollment key, then as its sponsor or an admin sets them. Unset
    /// for devices signed in before capabilities, and user devices: their
    /// role and their own settings decide, as before.
    #[serde(default)]
    caps: Option<Caps>,
    /// When they were last set (Unix ms).
    #[serde(default)]
    caps_ms: i64,
    /// Signed in through GitHub as the account's person (not with an
    /// enrollment key). Unset for devices registered before this was
    /// kept: see [`DeviceRec::is_user`].
    #[serde(default)]
    user: Option<bool>,
    /// The manager (its key) whose fleet it is in: it was enrolled
    /// with a key that device created.
    #[serde(default)]
    manager: Option<String>,
    /// The collaborators a user device lets in, as it states them
    /// (protocol 1.5): shown to each of them, their part only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guests: Vec<remotesync_coord::proto::Guest>,
}

impl DeviceRec {
    /// One of the person's own devices: signed in through GitHub. Before
    /// this was kept: devices with the full role and no capabilities.
    fn is_user(&self) -> bool {
        self.user
            .unwrap_or(self.caps.is_none() && self.role == Role::Both)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRec {
    device: String,
    account: u64,
    created_ms: i64,
    last_used_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyRec {
    account: u64,
    /// Its name, unique among the account's keys.
    label: String,
    /// `keys::hash` of the secret (the secret itself never reaches us).
    hash: String,
    /// 0: never.
    expires_ms: i64,
    created_ms: i64,
    /// What the device it signs in may do (before capabilities).
    #[serde(default)]
    role: Role,
    /// The capabilities it gives.
    #[serde(default)]
    caps: Option<Caps>,
    /// The manager (its key) that created it, if one did.
    #[serde(default)]
    manager: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContactRec {
    inviter: u64,
    accepted: bool,
    created_ms: i64,
    /// Begun as members of this organization, without an invitation (the
    /// first message): it ends when they no longer share an organization.
    /// `None` once either side invited the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockRec {
    at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BanRec {
    /// Its login when banned (the ban holds by ID, through renames).
    login: String,
    at_ms: i64,
}

/// A key's expiry: 0 is never.
fn expired(expires_ms: i64, now: i64) -> bool {
    expires_ms != 0 && expires_ms < now
}

// ── table helpers (inside one transaction) ──

type T<'t> = Table<'t, &'static str, &'static [u8]>;

fn get<R: DeserializeOwned>(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Option<R>> {
    match t.get(key)? {
        Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
        None => Ok(None),
    }
}

fn put<R: Serialize>(t: &mut T<'_>, key: &str, rec: &R) -> Result<()> {
    t.insert(key, serde_json::to_vec(rec)?.as_slice())?;
    Ok(())
}

fn all<R: DeserializeOwned>(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Vec<(String, R)>> {
    let mut out = Vec::new();
    for row in t.iter()? {
        let (k, v) = row?;
        out.push((k.value().to_string(), serde_json::from_slice(v.value())?));
    }
    Ok(out)
}

/// Removes the rows whose record matches.
fn remove_where<R: DeserializeOwned>(t: &mut T<'_>, f: impl Fn(&str, &R) -> bool) -> Result<usize> {
    let doomed: Vec<String> = all::<R>(t)?
        .into_iter()
        .filter(|(k, r)| f(k, r))
        .map(|(k, _)| k)
        .collect();
    for k in &doomed {
        t.remove(k.as_str())?;
    }
    Ok(doomed.len())
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let db = match Database::create(path) {
            Ok(db) => db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => bail!(
                "{} is in use by the running server (stop the server, or use the administration TUI)",
                path.display()
            ),
            Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
        };
        restrict(path);
        Db::init(db)
    }

    pub fn memory() -> Result<Db> {
        Db::init(Database::builder().create_with_backend(redb::backends::InMemoryBackend::new())?)
    }

    fn init(db: Database) -> Result<Db> {
        // Every table exists from the start, so reads never miss one.
        let w = db.begin_write()?;
        for def in ALL {
            w.open_table(def)?;
        }
        w.commit()?;
        let seed = Db::caps_seed(&db)?;
        let handovers = Db::handovers(&db.begin_read()?.open_table(META)?)?;
        Ok(Db(
            db,
            ed25519_dalek::SigningKey::from_bytes(&seed),
            handovers,
        ))
    }

    /// Runs `f` in one write transaction and commits it.
    fn write<R>(&self, f: impl FnOnce(&WriteTransaction) -> Result<R>) -> Result<R> {
        let w = self.0.begin_write()?;
        let r = f(&w)?;
        w.commit()?;
        Ok(r)
    }

    fn read<R: DeserializeOwned>(&self, def: Def, key: &str) -> Result<Option<R>> {
        get(&self.0.begin_read()?.open_table(def)?, key)
    }

    fn read_all<R: DeserializeOwned>(&self, def: Def) -> Result<Vec<(String, R)>> {
        all(&self.0.begin_read()?.open_table(def)?)
    }
}

#[cfg(test)]
mod tests;
