//! The server's state on disk: accounts, devices, sessions, enrollment
//! keys, contacts. One [redb] file (pure Rust, crash-safe transactions),
//! open in one process at a time: the running server. The admin commands
//! go through it (the admin socket) while it runs.
//!
//! Each table maps a text key to a JSON record. Session tokens and
//! enrollment-key secrets are stored only as BLAKE3 hashes. There are few
//! rows (one per account, device, session), so lookups other than by key
//! scan a table.

use std::path::Path;

use anyhow::{Context, Result, bail};
use redb::{Database, ReadableDatabase, ReadableTable, Table, TableDefinition, WriteTransaction};
use remotesync_coord::caps::{self, Caps};
use remotesync_coord::proto::{Account, DeviceInfo, DeviceStatus, KeyInfo, Role, SERVICE_BASE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
/// How long an undecided request waits, and a decided one is listed to
/// the member who asked.
pub const REQUEST_DAYS: i64 = 30;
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

/// An account's roles in one organization.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrgRoles {
    pub member: bool,
    /// A GitHub owner of it, appointed Admin, or an Owner of the server.
    pub admin: bool,
    pub inviter: bool,
    /// A GitHub owner of it: an Admin that can't be removed here.
    pub github_owner: bool,
}

impl OrgRoles {
    /// Decides invitation requests, and invites without vetting.
    pub fn vets(&self) -> bool {
        self.admin || self.inviter
    }
}

/// What came of a decision on a request.
#[derive(Debug, Clone)]
pub struct Decided {
    pub org: u64,
    pub from: u64,
    pub invitee: String,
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

/// Members listed on one page of a directory.
pub const DIRECTORY_PAGE: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MemberRec {
    /// An owner of the organization.
    owner: bool,
    /// When the membership was last found.
    checked_ms: i64,
}

fn membership_key(account: u64, org: u64) -> String {
    format!("{account}:{org}")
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

/// An account due a membership re-check.
pub struct ToCheck {
    pub id: u64,
    pub token: crate::auth::GhToken,
    /// When membership was last confirmed.
    pub checked_ms: i64,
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

/// What an enrollment key gives the device it signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyGives {
    pub role: Role,
    /// Unset for keys made before capabilities: the role alone, as before.
    pub caps: Option<Caps>,
    /// The manager whose fleet the device joins.
    pub manager: Option<String>,
}

impl KeyGives {
    pub fn role(role: Role) -> KeyGives {
        KeyGives {
            role,
            caps: None,
            manager: None,
        }
    }

    pub fn caps(caps: Caps) -> KeyGives {
        KeyGives {
            role: caps.role(),
            caps: Some(caps),
            manager: None,
        }
    }

    /// A key created by manager `manager`, for its fleet.
    pub fn fleet(caps: Caps, manager: &str) -> KeyGives {
        KeyGives {
            manager: Some(manager.to_string()),
            ..KeyGives::caps(caps)
        }
    }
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

/// An account the administrator banned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ban {
    pub id: u64,
    pub login: String,
    pub at_ms: i64,
}

/// Sorts in time order as text.
fn hour_key(hour: i64) -> String {
    format!("{hour:012}")
}

/// A key's expiry: 0 is never.
fn expired(expires_ms: i64, now: i64) -> bool {
    expires_ms != 0 && expires_ms < now
}

fn pair(x: u64, y: u64) -> String {
    let (a, b) = if x < y { (x, y) } else { (y, x) };
    format!("{a}:{b}")
}

fn involves(pair: &str, account: u64) -> Option<u64> {
    let (a, b) = pair.split_once(':')?;
    let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
    if a == account {
        Some(b)
    } else if b == account {
        Some(a)
    } else {
        None
    }
}

fn device_info(signer: &ed25519_dalek::SigningKey, key: &str, d: &DeviceRec) -> DeviceInfo {
    use ed25519_dalek::Signer;
    let role = d.caps.as_ref().map_or(d.role, Caps::role);
    let caps = d.caps.clone().map(|caps| {
        let body = caps::Body {
            device: key.to_string(),
            account: d.account,
            caps,
            issued_ms: d.caps_ms.max(d.created_ms),
        };
        caps::Signed::new(&body, |m| signer.sign(m).to_bytes())
    });
    DeviceInfo {
        key: key.to_string(),
        cert: d.cert.clone(),
        name: d.name.clone(),
        platform: d.platform.clone(),
        cli: d.cli,
        host: d.host,
        asleep: false,
        away: false,
        status: if d.pending {
            DeviceStatus::Pending
        } else {
            DeviceStatus::Approved
        },
        online: false,
        addr: None,
        last_seen_ms: d.last_seen_ms,
        role,
        caps,
        user: d.is_user(),
        manager: d.manager.clone(),
        access: None,
    }
}

/// A user device as a collaborator it does not let in sees it: what chat
/// and file offers need to reach it, and whether its person is there. Not
/// its name, its system or when it was last seen.
fn unnamed(d: DeviceInfo) -> DeviceInfo {
    DeviceInfo {
        key: d.key,
        cert: d.cert,
        name: String::new(),
        platform: String::new(),
        cli: false,
        host: false,
        asleep: false,
        away: d.away,
        status: d.status,
        online: d.online,
        addr: d.addr,
        last_seen_ms: 0,
        role: Default::default(),
        caps: None,
        user: d.user,
        manager: None,
        access: None,
    }
}

fn set_gh(a: &mut AccountRec, gh: &crate::auth::GhToken) {
    a.gh_token = Some(gh.access.clone());
    a.gh_refresh = gh.refresh.clone();
    a.gh_expires_ms = gh.expires_ms;
}

fn account_of(id: u64, a: &AccountRec) -> Account {
    Account {
        id,
        login: a.login.clone(),
        name: a.display_name.clone().or_else(|| a.name.clone()),
        owner: a.owner,
        busy_until_ms: a.busy_until_ms.filter(|t| *t > now_ms()),
        busy_reason: a
            .busy_reason
            .clone()
            .filter(|_| a.busy_until_ms.is_some_and(|t| t > now_ms())),
    }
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

/// A device's session, as the server checks it.
#[derive(Debug, Clone)]
pub struct Session {
    pub device: String,
    pub account: u64,
}

#[allow(clippy::large_enum_variant)]
/// A device signing in.
pub struct NewDevice<'a> {
    /// Its public key (hex).
    pub key: &'a str,
    /// Its certificate (hex DER).
    pub cert: &'a str,
    pub name: &'a str,
    pub platform: &'a str,
}

pub enum Registered {
    /// Device row exists for this account (new or already known).
    Ok(Box<DeviceInfo>),
    /// The device belongs to another account.
    OtherAccount,
    TooManyDevices,
    /// A managed device's name, taken on the account (see
    /// [`Db::name_taken`]).
    NameTaken,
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

    /// The signing key's seed, made the first time.
    fn caps_seed(db: &Database) -> Result<[u8; 32]> {
        let w = db.begin_write()?;
        let seed = {
            let mut t = w.open_table(META)?;
            match get::<String>(&t, CAPS_SEED)?
                .and_then(|h| remotesync_coord::ids::parse_hex(&h).ok())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
            {
                Some(seed) => seed,
                None => {
                    let mut seed = [0u8; 32];
                    getrandom::fill(&mut seed)
                        .map_err(|e| anyhow::anyhow!("no randomness from the OS: {e}"))?;
                    put(&mut t, CAPS_SEED, &remotesync_net::remote::hex(&seed))?;
                    seed
                }
            }
        };
        w.commit()?;
        Ok(seed)
    }

    /// The public key capabilities are signed with.
    pub fn caps_key(&self) -> [u8; 32] {
        self.1.verifying_key().to_bytes()
    }

    /// The previous key's word for the current one, if it was changed.
    pub fn caps_handover(&self) -> Option<caps::Handover> {
        self.2.last().cloned()
    }

    /// Every handover, oldest first (see [`caps::follow`]).
    pub fn caps_handovers(&self) -> Vec<caps::Handover> {
        self.2.clone()
    }

    /// The handovers stored in `t`: the chain, or the single one a server
    /// kept before it kept the chain.
    fn handovers(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
    ) -> Result<Vec<caps::Handover>> {
        Ok(match get::<Vec<caps::Handover>>(t, CAPS_HANDOVERS)? {
            Some(chain) => chain,
            None => get::<caps::Handover>(t, CAPS_HANDOVER)?
                .into_iter()
                .collect(),
        })
    }

    /// Proves to a device that this server holds the key it pinned: the
    /// signature over [`proto::SERVER_PROOF_CONTEXT`] + `exported`, the
    /// bytes exported from that device's TLS connection (hex).
    pub fn prove(&self, exported: &[u8]) -> String {
        use ed25519_dalek::Signer;
        let m = [remotesync_coord::proto::SERVER_PROOF_CONTEXT, exported].concat();
        remotesync_net::remote::hex(&self.1.sign(&m).to_bytes())
    }

    /// Makes a new key for capabilities, vouched for by the one stored
    /// now; the server signs with it once restarted. Its public key (hex).
    pub fn rotate_caps_key(&self) -> Result<String> {
        use ed25519_dalek::Signer;
        self.write(|w| {
            let mut t = w.open_table(META)?;
            let old = get::<String>(&t, CAPS_SEED)?
                .and_then(|h| remotesync_coord::ids::parse_hex(&h).ok())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| anyhow::anyhow!("no key to change"))?;
            let old = ed25519_dalek::SigningKey::from_bytes(&old);
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed)
                .map_err(|e| anyhow::anyhow!("no randomness from the OS: {e}"))?;
            let new = ed25519_dalek::SigningKey::from_bytes(&seed)
                .verifying_key()
                .to_bytes();
            let handover = caps::Handover::new(old.verifying_key().to_bytes(), &new, |m| {
                old.sign(m).to_bytes()
            });
            let mut chain = Db::handovers(&t)?;
            chain.push(handover.clone());
            put(&mut t, CAPS_SEED, &remotesync_net::remote::hex(&seed))?;
            put(&mut t, CAPS_HANDOVER, &handover)?;
            put(&mut t, CAPS_HANDOVERS, &chain)?;
            Ok(remotesync_net::remote::hex(&new))
        })
    }

    fn info(&self, key: &str, d: &DeviceRec) -> DeviceInfo {
        device_info(&self.1, key, d)
    }

    /// Device `d` as collaborator `person` sees it: a device with
    /// capabilities only if it has something for them, signed again with
    /// only their part (no one else's entries). `None`: not shown to them.
    /// A user device is shown whole only if it lets them in, with what it
    /// gives them; otherwise only what chat and offers need to reach it.
    pub fn for_person(&self, mut d: DeviceInfo, person: u64) -> Option<DeviceInfo> {
        use ed25519_dalek::Signer;
        let Some(signed) = &d.caps else {
            let access = self
                .read::<DeviceRec>(DEVICES, &d.key)
                .ok()
                .flatten()
                .and_then(|r| r.guests.into_iter().find(|g| g.account == person))
                .map(|g| g.access);
            return Some(match access {
                Some(access) => DeviceInfo {
                    access: Some(access),
                    ..d
                },
                None => unnamed(d),
            });
        };
        let body = signed.peek()?;
        if !body.caps.mentions(person) {
            return None;
        }
        let ids: Vec<String> = self
            .devices(person)
            .unwrap_or_default()
            .iter()
            .filter_map(|d| remotesync_coord::ids::device_id(d).ok())
            .collect();
        let theirs = caps::Body {
            caps: body.caps.for_person(person, &ids),
            ..body
        };
        d.caps = Some(caps::Signed::new(&theirs, |m| self.1.sign(m).to_bytes()));
        Some(d)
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

    /// Records a sign-in: the account, and its new GitHub token if any (else
    /// the stored one stays).
    pub fn upsert_account(&self, a: &Account, gh: Option<&crate::auth::GhToken>) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = a.id.to_string();
            let now = now_ms();
            let mut rec = match get::<AccountRec>(&t, &key)? {
                Some(old) => AccountRec {
                    login: a.login.clone(),
                    name: a.name.clone(),
                    checked_ms: now,
                    ..old
                },
                None => AccountRec {
                    login: a.login.clone(),
                    name: a.name.clone(),
                    display_name: None,
                    gh_token: None,
                    gh_refresh: None,
                    gh_expires_ms: None,
                    created_ms: now,
                    checked_ms: now,
                    tried_ms: 0,
                    owner: false,
                    away_minutes: None,
                    busy_until_ms: None,
                    busy_reason: None,
                },
            };
            if let Some(gh) = gh {
                set_gh(&mut rec, gh);
            }
            put(&mut t, &key, &rec)?;
            drop(t);
            w.open_table(INVITED)?.remove(key.as_str())?;
            Ok(())
        })
    }

    /// An account's GitHub token, while it is valid (for looking users up
    /// on its behalf).
    pub fn gh_access(&self, id: u64) -> Result<Option<String>> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .filter(|a| a.gh_expires_ms.is_none_or(|e| e > now_ms() + 60_000))
            .and_then(|a| a.gh_token))
    }

    /// Stores a renewed GitHub token for an account.
    pub fn set_gh_token(&self, id: u64, gh: &crate::auth::GhToken) -> Result<()> {
        self.update_account(id, |a| set_gh(a, gh))
    }

    /// Forgets an account's GitHub token (GitHub rejects it): not re-checked
    /// until it signs in again.
    pub fn clear_gh_token(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| {
            a.gh_token = None;
            a.gh_refresh = None;
            a.gh_expires_ms = None;
        })
    }

    /// Notes that a re-check was tried now.
    pub fn mark_tried(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| a.tried_ms = now_ms())
    }

    /// Sets when membership was last confirmed (for tests: an old check).
    #[doc(hidden)]
    pub fn set_checked_ms(&self, id: u64, ms: i64) -> Result<()> {
        self.update_account(id, |a| a.checked_ms = ms)
    }

    fn update_account(&self, id: u64, f: impl FnOnce(&mut AccountRec)) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = id.to_string();
            if let Some(mut a) = get::<AccountRec>(&t, &key)? {
                f(&mut a);
                put(&mut t, &key, &a)?;
            }
            Ok(())
        })
    }

    /// The account's away time, in minutes.
    pub fn away_minutes(&self, id: u64) -> Result<u32> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .and_then(|a| a.away_minutes)
            .unwrap_or(remotesync_coord::proto::AWAY_MINUTES))
    }

    /// The account's Do not disturb (its end, ahead, and reason).
    pub fn busy(&self, id: u64) -> Result<(Option<i64>, Option<String>)> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .filter(|a| a.busy_until_ms.is_some_and(|t| t > now_ms()))
            .map(|a| (a.busy_until_ms, a.busy_reason))
            .unwrap_or_default())
    }

    pub fn set_busy(&self, id: u64, until: Option<i64>, reason: Option<String>) -> Result<()> {
        self.update_account(id, |a| {
            a.busy_until_ms = until;
            a.busy_reason = reason.filter(|_| until.is_some());
        })
    }

    /// Sets the account's display name, or clears it (`None`).
    pub fn set_display_name(&self, id: u64, name: Option<String>) -> Result<()> {
        self.update_account(id, |a| a.display_name = name)
    }

    /// The account's display name as set, and its GitHub profile name.
    pub fn names(&self, id: u64) -> Result<(Option<String>, Option<String>)> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .map(|a| (a.display_name, a.name))
            .unwrap_or_default())
    }

    pub fn set_away_minutes(&self, id: u64, minutes: u32) -> Result<()> {
        self.update_account(id, |a| a.away_minutes = Some(minutes))
    }

    pub fn account(&self, id: u64) -> Result<Option<Account>> {
        Ok(self
            .read::<AccountRec>(ACCOUNTS, &id.to_string())?
            .map(|a| account_of(id, &a)))
    }

    /// The account with this login, or this ID. A GitHub login and a
    /// service account's name can be the same: then only the ID will do.
    pub fn account_by_login(&self, login: &str) -> Result<Option<Account>> {
        let all = self.read_all::<AccountRec>(ACCOUNTS)?;
        if let Some((k, a)) = all.iter().find(|(k, _)| k.as_str() == login) {
            return Ok(k.parse().ok().map(|id| account_of(id, a)));
        }
        let mut found = all
            .iter()
            .filter(|(_, a)| a.login.eq_ignore_ascii_case(login))
            .filter_map(|(k, a)| Some(account_of(k.parse().ok()?, a)));
        let first = found.next();
        if found.next().is_some() {
            bail!("more than one account is named @{login}; give its ID instead");
        }
        Ok(first)
    }

    /// Makes a service account: no GitHub, its devices sign in only with
    /// enrollment keys the administrator creates. `name` is its login.
    pub fn create_service_account(&self, name: &str) -> Result<Account> {
        let name = name.trim().trim_start_matches('@');
        if !(3..=39).contains(&name.len())
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            bail!("a service account's name must be 3 to 39 letters, digits, '-', '_' or '.'");
        }
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let all = all::<AccountRec>(&t)?;
            if all.iter().any(|(_, a)| a.login.eq_ignore_ascii_case(name)) {
                bail!("an account named @{name} already exists");
            }
            let id = all
                .iter()
                .filter_map(|(k, _)| k.parse::<u64>().ok())
                .filter(|&id| Account::is_service(id))
                .max()
                .map_or(SERVICE_BASE, |m| m + 1);
            let now = now_ms();
            put(
                &mut t,
                &id.to_string(),
                &AccountRec {
                    login: name.into(),
                    name: None,
                    display_name: None,
                    gh_token: None,
                    gh_refresh: None,
                    gh_expires_ms: None,
                    created_ms: now,
                    checked_ms: now,
                    tried_ms: 0,
                    owner: false,
                    away_minutes: None,
                    busy_until_ms: None,
                    busy_reason: None,
                },
            )?;
            Ok(Account {
                id,
                login: name.into(),
                ..Default::default()
            })
        })
    }

    pub fn accounts(&self) -> Result<Vec<(Account, usize)>> {
        let devices = self.read_all::<DeviceRec>(DEVICES)?;
        let mut out: Vec<(Account, usize)> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter_map(|(k, a)| {
                let id: u64 = k.parse().ok()?;
                let n = devices.iter().filter(|(_, d)| d.account == id).count();
                Some((account_of(id, &a), n))
            })
            .collect();
        out.sort_by(|x, y| x.0.login.cmp(&y.0.login));
        Ok(out)
    }

    /// Accounts whose stored GitHub token should be re-checked.
    /// Those last confirmed before `older_than_ms`, and not tried since
    /// `tried_before_ms`.
    pub fn accounts_to_check(
        &self,
        older_than_ms: i64,
        tried_before_ms: i64,
    ) -> Result<Vec<ToCheck>> {
        Ok(self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter(|(_, a)| a.checked_ms < older_than_ms && a.tried_ms < tried_before_ms)
            .filter_map(|(k, a)| {
                Some(ToCheck {
                    id: k.parse().ok()?,
                    token: crate::auth::GhToken {
                        access: a.gh_token?,
                        refresh: a.gh_refresh,
                        expires_ms: a.gh_expires_ms,
                    },
                    checked_ms: a.checked_ms,
                })
            })
            .collect())
    }

    pub fn mark_checked(&self, id: u64) -> Result<()> {
        self.update_account(id, |a| {
            a.checked_ms = now_ms();
            a.tried_ms = a.checked_ms;
        })
    }

    /// Deletes an account with its devices, sessions, keys and contacts.
    pub fn delete_account(&self, id: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(ACCOUNTS)?.remove(id.to_string().as_str())?;
            remove_where::<DeviceRec>(&mut w.open_table(DEVICES)?, |_, d| d.account == id)?;
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.account == id)?;
            remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |_, k| k.account == id)?;
            remove_where::<ContactRec>(&mut w.open_table(CONTACTS)?, |k, _| {
                involves(k, id).is_some()
            })?;
            remove_where::<BlockRec>(&mut w.open_table(BLOCKS)?, |k, _| involves(k, id).is_some())?;
            w.open_table(INVITED)?.remove(id.to_string().as_str())?;
            let suffix = format!(":{id}");
            remove_where::<RoleRec>(&mut w.open_table(ROLES)?, |k, _| k.ends_with(&suffix))?;
            remove_where::<RequestRec>(&mut w.open_table(REQUESTS)?, |_, r| r.from == id)?;
            let prefix = format!("{id}:");
            remove_where::<MemberRec>(&mut w.open_table(MEMBERSHIPS)?, |k, _| {
                k.starts_with(&prefix)
            })?;
            Ok(())
        })
    }

    /// The organizations on this server.
    pub fn orgs(&self) -> Result<Vec<crate::auth::Org>> {
        Ok(self
            .read_all::<OrgRec>(ORGS)?
            .into_iter()
            .filter_map(|(k, o)| {
                Some(crate::auth::Org {
                    id: k.parse().ok()?,
                    login: o.login,
                })
            })
            .collect())
    }

    /// Adds an organization (or renames it, if its ID is there already).
    pub fn add_org(&self, org: &crate::auth::Org) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = org.id.to_string();
            let old = get::<OrgRec>(&t, &key)?;
            put(
                &mut t,
                &key,
                &OrgRec {
                    login: org.login.clone(),
                    added_ms: old.as_ref().map_or_else(now_ms, |o| o.added_ms),
                    settings: old.as_ref().map(|o| o.settings.clone()).unwrap_or_default(),
                    token: old.and_then(|o| o.token),
                },
            )
        })
    }

    /// Removes an organization and its memberships. Returns the accounts that
    /// were its members.
    pub fn remove_org(&self, id: u64) -> Result<Vec<u64>> {
        let members: Vec<u64> = self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| {
                let (account, org) = k.split_once(':')?;
                (org.parse::<u64>().ok()? == id).then(|| account.parse().ok())?
            })
            .collect();
        self.write(|w| {
            w.open_table(ORGS)?.remove(id.to_string().as_str())?;
            let suffix = format!(":{id}");
            remove_where::<MemberRec>(&mut w.open_table(MEMBERSHIPS)?, |k, _| {
                k.ends_with(&suffix)
            })?;
            let prefix = format!("{id}:");
            remove_where::<RoleRec>(&mut w.open_table(ROLES)?, |k, _| k.starts_with(&prefix))?;
            remove_where::<RequestRec>(&mut w.open_table(REQUESTS)?, |_, r| r.org == id)?;
            Ok(())
        })?;
        Ok(members)
    }

    /// Records what checking an account's memberships found: a membership is
    /// kept or added where found, and removed where GitHub says it ended; one
    /// that couldn't be checked stays as it was.
    pub fn set_memberships(&self, account: u64, checks: &[crate::auth::OrgCheck]) -> Result<()> {
        use crate::auth::Membership;
        self.write(|w| {
            let mut t = w.open_table(MEMBERSHIPS)?;
            for c in checks.iter().filter(|c| c.org != 0) {
                let key = membership_key(account, c.org);
                match &c.membership {
                    Membership::Member => put(
                        &mut t,
                        &key,
                        &MemberRec {
                            owner: c.owner,
                            checked_ms: now_ms(),
                        },
                    )?,
                    Membership::NotMember(_) => {
                        t.remove(key.as_str())?;
                    }
                    Membership::BadToken | Membership::Unknown => {}
                }
            }
            Ok(())
        })
    }

    /// An account's memberships: each organization's ID, and whether it is
    /// an owner there.
    pub fn memberships(&self, account: u64) -> Result<Vec<(u64, bool)>> {
        let prefix = format!("{account}:");
        Ok(self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, m)| Some((k.strip_prefix(&prefix)?.parse().ok()?, m.owner)))
            .collect())
    }

    /// Changes an organization's settings.
    pub fn set_org_settings(
        &self,
        id: u64,
        settings: &remotesync_coord::proto::OrgSettings,
    ) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = id.to_string();
            let Some(mut o) = get::<OrgRec>(&t, &key)? else {
                bail!("no such organization");
            };
            o.settings = settings.clone();
            put(&mut t, &key, &o)
        })
    }

    /// The organizations the account belongs to, with its role and their
    /// settings, by login.
    pub fn orgs_of(&self, account: u64) -> Result<Vec<remotesync_coord::proto::Org>> {
        let orgs: HashMap<String, OrgRec> = self.read_all::<OrgRec>(ORGS)?.into_iter().collect();
        let mut out = Vec::new();
        for (id, _) in self.memberships(account)? {
            let Some(o) = orgs.get(&id.to_string()) else {
                continue;
            };
            let r = self.org_roles(id, account)?;
            out.push(remotesync_coord::proto::Org {
                id,
                login: o.login.clone(),
                admin: r.admin,
                inviter: r.inviter,
                invites: o.token.is_some(),
                settings: o.settings.clone(),
                staff: if r.admin { self.staff(id)? } else { Vec::new() },
            });
        }
        out.sort_by_key(|o| o.login.to_lowercase());
        Ok(out)
    }

    /// An account's roles in organization `org`.
    pub fn org_roles(&self, org: u64, account: u64) -> Result<OrgRoles> {
        let membership = self.read::<MemberRec>(MEMBERSHIPS, &format!("{account}:{org}"))?;
        let role = self
            .read::<RoleRec>(ROLES, &format!("{org}:{account}"))?
            .map(|r| r.role);
        let owner = self
            .read::<AccountRec>(ACCOUNTS, &account.to_string())?
            .is_some_and(|a| a.owner);
        let github_owner = membership.as_ref().is_some_and(|m| m.owner);
        use remotesync_coord::proto::OrgRole;
        Ok(OrgRoles {
            member: membership.is_some(),
            admin: github_owner || owner || role == Some(OrgRole::Admin),
            inviter: role == Some(OrgRole::Inviter),
            github_owner,
        })
    }

    /// An organization's members who are Admins or Inviters, by login.
    pub fn staff(&self, org: u64) -> Result<Vec<remotesync_coord::proto::Member>> {
        let mut out = Vec::new();
        for id in self.members_of(org)? {
            let r = self.org_roles(org, id)?;
            if !r.vets() {
                continue;
            }
            if let Some(a) = self.account(id)? {
                out.push(remotesync_coord::proto::Member {
                    account: a,
                    admin: r.admin,
                    inviter: r.inviter,
                });
            }
        }
        out.sort_by_key(|m| m.account.login.to_lowercase());
        Ok(out)
    }

    /// Gives `account`, a member of `org`, a role there, or none; `by`
    /// appoints it (0: the server's administrator).
    pub fn set_role(
        &self,
        org: u64,
        account: u64,
        role: Option<remotesync_coord::proto::OrgRole>,
        by: u64,
    ) -> Result<()> {
        let r = self.org_roles(org, account)?;
        if !r.member {
            bail!("not a member of this organization");
        }
        if r.github_owner && role != Some(remotesync_coord::proto::OrgRole::Admin) {
            bail!("an owner of the organization on GitHub is always one of its Admins");
        }
        let key = format!("{org}:{account}");
        self.write(|w| {
            let mut t = w.open_table(ROLES)?;
            match role {
                Some(role) => put(
                    &mut t,
                    &key,
                    &RoleRec {
                        role,
                        by,
                        at_ms: now_ms(),
                    },
                ),
                None => {
                    t.remove(key.as_str())?;
                    Ok(())
                }
            }
        })
    }

    /// Who decides `org`'s invitation requests: its Admins and Inviters
    /// among its members, or the server's Owners when there are none.
    pub fn approvers(&self, org: u64) -> Result<Vec<u64>> {
        let staff: Vec<u64> = self.staff(org)?.into_iter().map(|m| m.account.id).collect();
        if !staff.is_empty() {
            return Ok(staff);
        }
        Ok(self.owners()?.into_iter().map(|a| a.id).collect())
    }

    /// Keeps (or with `None`, forgets) the token that invites members to
    /// `org`.
    pub fn set_org_token(&self, org: u64, token: Option<String>) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(ORGS)?;
            let key = org.to_string();
            let Some(mut o) = get::<OrgRec>(&t, &key)? else {
                bail!("no such organization");
            };
            o.token = token;
            put(&mut t, &key, &o)
        })
    }

    /// `org`'s login and invitation token, if it has one.
    pub fn org_token(&self, org: u64) -> Result<Option<(String, String)>> {
        Ok(self
            .read::<OrgRec>(ORGS, &org.to_string())?
            .and_then(|o| Some((o.login, o.token?))))
    }

    /// Records a member's request to invite `invitee` to `org`.
    pub fn add_request(&self, org: u64, from: u64, invitee: &str) -> Result<u64> {
        self.write(|w| {
            let mut requests = w.open_table(REQUESTS)?;
            let waiting = all::<RequestRec>(&requests)?.into_iter().any(|(_, r)| {
                r.org == org
                    && r.state == RequestRecState::Pending
                    && r.invitee.eq_ignore_ascii_case(invitee)
            });
            if waiting {
                bail!("{invitee} is already waiting for approval");
            }
            let mut meta = w.open_table(META)?;
            let id = get::<u64>(&meta, LAST_REQUEST)?.unwrap_or(0) + 1;
            put(&mut meta, LAST_REQUEST, &id)?;
            put(
                &mut requests,
                &id.to_string(),
                &RequestRec {
                    org,
                    from,
                    invitee: invitee.to_string(),
                    created_ms: now_ms(),
                    state: RequestRecState::Pending,
                    decided_ms: 0,
                },
            )?;
            Ok(id)
        })
    }

    /// `by` approves or declines request `id`. The first decision holds:
    /// a request decided already is refused, naming who decided it.
    pub fn decide(&self, id: u64, by: u64, approve: bool) -> Result<Decided> {
        let mut decided_by = None;
        let out = self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let key = id.to_string();
            let Some(mut r) = get::<RequestRec>(&t, &key)? else {
                bail!("no such request");
            };
            match &r.state {
                RequestRecState::Pending => {}
                RequestRecState::Sent { by } | RequestRecState::Failed { by, .. } => {
                    decided_by = Some((true, *by));
                    return Ok(None);
                }
                RequestRecState::Declined { by } => {
                    decided_by = Some((false, *by));
                    return Ok(None);
                }
                RequestRecState::Expired => bail!("the request expired"),
            }
            r.state = if approve {
                RequestRecState::Sent { by }
            } else {
                RequestRecState::Declined { by }
            };
            r.decided_ms = now_ms();
            put(&mut t, &key, &r)?;
            Ok(Some(Decided {
                org: r.org,
                from: r.from,
                invitee: r.invitee,
            }))
        })?;
        match (out, decided_by) {
            (Some(d), _) => Ok(d),
            (None, Some((approved, who))) => {
                let login = self
                    .account(who)?
                    .map_or_else(|| "someone".to_string(), |a| format!("@{}", a.login));
                bail!(
                    "Already {} by {login}",
                    if approved { "approved" } else { "declined" }
                )
            }
            (None, None) => bail!("no such request"),
        }
    }

    /// The organization of request `id`.
    pub fn request_org(&self, id: u64) -> Result<Option<u64>> {
        Ok(self
            .read::<RequestRec>(REQUESTS, &id.to_string())?
            .map(|r| r.org))
    }

    /// An approved request that GitHub refused.
    pub fn request_failed(&self, id: u64, why: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let key = id.to_string();
            if let Some(mut r) = get::<RequestRec>(&t, &key)?
                && let RequestRecState::Sent { by } = r.state
            {
                r.state = RequestRecState::Failed {
                    by,
                    why: why.to_string(),
                };
                put(&mut t, &key, &r)?;
            }
            Ok(())
        })
    }

    /// Expires requests undecided for [`REQUEST_DAYS`], and forgets those
    /// decided longer ago. Returns the expired ones' organizations and the
    /// members who asked.
    pub fn expire_requests(&self) -> Result<Vec<(u64, u64)>> {
        let cutoff = now_ms() - REQUEST_DAYS * 86_400_000;
        self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let mut expired = Vec::new();
            for (k, mut r) in all::<RequestRec>(&t)? {
                if r.state == RequestRecState::Pending && r.created_ms < cutoff {
                    r.state = RequestRecState::Expired;
                    r.decided_ms = now_ms();
                    put(&mut t, &k, &r)?;
                    expired.push((r.org, r.from));
                } else if r.state != RequestRecState::Pending && r.decided_ms < cutoff {
                    t.remove(k.as_str())?;
                }
            }
            Ok(expired)
        })
    }

    /// The requests `account` may decide (pending), and those it asked for.
    pub fn requests_for(
        &self,
        account: u64,
    ) -> Result<(
        Vec<remotesync_coord::proto::InviteRequest>,
        Vec<remotesync_coord::proto::InviteRequest>,
    )> {
        let mut to_decide = Vec::new();
        let mut mine = Vec::new();
        let mut approvers: HashMap<u64, Vec<u64>> = HashMap::new();
        for (k, r) in self.read_all::<RequestRec>(REQUESTS)? {
            let Ok(id) = k.parse::<u64>() else { continue };
            if r.from == account {
                mine.push(self.request_view(id, &r)?);
            }
            if r.state == RequestRecState::Pending && r.from != account {
                let list = match approvers.get(&r.org) {
                    Some(l) => l.clone(),
                    None => {
                        let l = self.approvers(r.org)?;
                        approvers.insert(r.org, l.clone());
                        l
                    }
                };
                if list.contains(&account) {
                    to_decide.push(self.request_view(id, &r)?);
                }
            }
        }
        to_decide.sort_by_key(|r| r.created_ms);
        mine.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
        Ok((to_decide, mine))
    }

    /// The accounts concerned by `org`'s requests: its approvers, and the
    /// members who asked.
    pub fn request_audience(&self, org: u64) -> Result<Vec<u64>> {
        let mut out = self.approvers(org)?;
        for (_, r) in self.read_all::<RequestRec>(REQUESTS)? {
            if r.org == org && !out.contains(&r.from) {
                out.push(r.from);
            }
        }
        Ok(out)
    }

    fn request_view(
        &self,
        id: u64,
        r: &RequestRec,
    ) -> Result<remotesync_coord::proto::InviteRequest> {
        use remotesync_coord::proto::RequestState;
        let who = |id: u64| -> Result<Account> {
            Ok(self.account(id)?.unwrap_or_else(|| Account {
                id,
                login: "a removed account".into(),
                ..Default::default()
            }))
        };
        Ok(remotesync_coord::proto::InviteRequest {
            id,
            org: r.org,
            from: who(r.from)?,
            invitee: r.invitee.clone(),
            created_ms: r.created_ms,
            state: match &r.state {
                RequestRecState::Pending => RequestState::Pending,
                RequestRecState::Sent { by } => RequestState::Sent { by: who(*by)? },
                RequestRecState::Declined { by } => RequestState::Declined { by: who(*by)? },
                RequestRecState::Failed { by, why } => RequestState::Failed {
                    by: who(*by)?,
                    why: why.clone(),
                },
                RequestRecState::Expired => RequestState::Expired,
            },
        })
    }

    /// The accounts recorded as members of organization `org`.
    pub fn members_of(&self, org: u64) -> Result<Vec<u64>> {
        let suffix = format!(":{org}");
        Ok(self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| k.strip_suffix(&suffix)?.parse().ok())
            .collect())
    }

    /// Page `page` of organization `org`'s directory: its members (service
    /// accounts aside) whose login or name holds `query`, by login; and
    /// whether more follow.
    pub fn directory(
        &self,
        org: u64,
        query: &str,
        page: u32,
    ) -> Result<(Vec<remotesync_coord::proto::Member>, bool)> {
        let suffix = format!(":{org}");
        let query = query.trim().to_lowercase();
        let members: std::collections::HashSet<u64> = self
            .read_all::<MemberRec>(MEMBERSHIPS)?
            .into_iter()
            .filter_map(|(k, _)| k.strip_suffix(&suffix)?.parse().ok())
            .collect();
        let mut found: Vec<remotesync_coord::proto::Member> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter_map(|(k, a)| {
                let id: u64 = k.parse().ok()?;
                if !members.contains(&id) || Account::is_service(id) {
                    return None;
                }
                let matches = query.is_empty()
                    || a.login.to_lowercase().contains(&query)
                    || a.name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&query));
                matches.then(|| remotesync_coord::proto::Member {
                    account: account_of(id, &a),
                    admin: false,
                    inviter: false,
                })
            })
            .collect();
        found.sort_by_key(|m| m.account.login.to_lowercase());
        for m in &mut found {
            let r = self.org_roles(org, m.account.id)?;
            m.admin = r.admin;
            m.inviter = r.inviter;
        }
        let skip = (page as usize).saturating_mul(DIRECTORY_PAGE);
        let more = found.len() > skip.saturating_add(DIRECTORY_PAGE);
        Ok((
            found.into_iter().skip(skip).take(DIRECTORY_PAGE).collect(),
            more,
        ))
    }

    /// How many accounts are members of each organization, by its ID.
    pub fn org_members(&self) -> Result<HashMap<u64, usize>> {
        let mut out = HashMap::new();
        for (k, _) in self.read_all::<MemberRec>(MEMBERSHIPS)? {
            if let Some(org) = k.split_once(':').and_then(|(_, o)| o.parse::<u64>().ok()) {
                *out.entry(org).or_insert(0) += 1;
            }
        }
        Ok(out)
    }

    // ── owners ──

    /// Makes an account one of the server's Owners, or no longer. That
    /// lifts every block against it: Owners can't be blocked.
    pub fn set_owner(&self, id: u64, owner: bool) -> Result<Account> {
        // Owners are people to reach out to; a service account is machines.
        if owner && Account::is_service(id) {
            bail!("a service account cannot be an Owner");
        }
        self.write(|w| {
            let mut t = w.open_table(ACCOUNTS)?;
            let key = id.to_string();
            let Some(mut rec) = get::<AccountRec>(&t, &key)? else {
                bail!("no such account");
            };
            rec.owner = owner;
            put(&mut t, &key, &rec)?;
            if owner {
                let suffix = format!(":{id}");
                remove_where::<BlockRec>(&mut w.open_table(BLOCKS)?, |k, _| k.ends_with(&suffix))?;
            }
            Ok(account_of(id, &rec))
        })
    }

    /// The server's Owners, by login.
    pub fn owners(&self) -> Result<Vec<Account>> {
        let mut list: Vec<Account> = self
            .read_all::<AccountRec>(ACCOUNTS)?
            .into_iter()
            .filter(|(_, a)| a.owner)
            .filter_map(|(k, a)| Some(account_of(k.parse().ok()?, &a)))
            .collect();
        list.sort_by(|x, y| x.login.cmp(&y.login));
        Ok(list)
    }

    // ── bans ──

    /// Records a ban (the caller deletes the account itself).
    pub fn ban(&self, id: u64, login: &str) -> Result<()> {
        self.write(|w| {
            put(
                &mut w.open_table(BANS)?,
                &id.to_string(),
                &BanRec {
                    login: login.into(),
                    at_ms: now_ms(),
                },
            )
        })
    }

    /// Lifts a ban; false if there wasn't one.
    pub fn unban(&self, id: u64) -> Result<bool> {
        self.write(|w| {
            Ok(w.open_table(BANS)?
                .remove(id.to_string().as_str())?
                .is_some())
        })
    }

    pub fn is_banned(&self, id: u64) -> Result<bool> {
        Ok(self.read::<BanRec>(BANS, &id.to_string())?.is_some())
    }

    /// Banned accounts, newest first.
    pub fn bans(&self) -> Result<Vec<Ban>> {
        let mut list: Vec<Ban> = self
            .read_all::<BanRec>(BANS)?
            .into_iter()
            .filter_map(|(k, b)| {
                Some(Ban {
                    id: k.parse().ok()?,
                    login: b.login,
                    at_ms: b.at_ms,
                })
            })
            .collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.at_ms));
        Ok(list)
    }

    /// Whether `name` is taken on `account` for device `key`: another
    /// device there has the same name (compared as host labels), and one
    /// of the two is a managed device (signed in with a key). A managed
    /// device's name is unique on its account; its sponsor's collaborators
    /// write it `name@sponsor`.
    fn name_taken(
        devices: &[(String, DeviceRec)],
        account: u64,
        key: &str,
        name: &str,
        managed: bool,
    ) -> bool {
        let alias = remotesync_coord::names::alias(name);
        devices.iter().any(|(k, d)| {
            k != key
                && d.account == account
                && (managed || !d.is_user())
                && remotesync_coord::names::alias(&d.name) == alias
        })
    }

    /// Registers a device with an account: signing in is enough to join it.
    pub fn register_device(
        &self,
        account: u64,
        new: &NewDevice<'_>,
        max_devices: usize,
        gives: Option<KeyGives>,
        pending: bool,
    ) -> Result<Registered> {
        let key = new.key;
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            if let Some(mut d) = get::<DeviceRec>(&t, key)? {
                if d.account != account {
                    return Ok(Registered::OtherAccount);
                }
                // Signed in again: with a key, what the key gives now (a
                // key without capabilities never takes them away); through
                // GitHub, the person's own device.
                match gives {
                    Some(g) => {
                        let caps = g.caps.or_else(|| d.caps.clone());
                        let role = caps.as_ref().map_or(g.role, Caps::role);
                        if (role, &caps, d.user, &g.manager)
                            != (d.role, &d.caps, Some(false), &d.manager)
                        {
                            d.role = role;
                            d.caps_ms = now_ms();
                            d.caps = caps;
                            d.user = Some(false);
                            d.manager = g.manager;
                            put(&mut t, key, &d)?;
                        }
                    }
                    None if d.user != Some(true) => {
                        d.user = Some(true);
                        put(&mut t, key, &d)?;
                    }
                    None => {}
                }
                return Ok(Registered::Ok(Box::new(self.info(key, &d))));
            }
            let all = all::<DeviceRec>(&t)?;
            let count = all.iter().filter(|(_, d)| d.account == account).count();
            if count >= max_devices {
                return Ok(Registered::TooManyDevices);
            }
            if Db::name_taken(&all, account, key, new.name, gives.is_some()) {
                return Ok(Registered::NameTaken);
            }
            // The account's first device has no one to approve it.
            let pending = pending && all.iter().any(|(_, d)| d.account == account && !d.pending);
            let d = DeviceRec {
                account,
                cert: new.cert.into(),
                name: new.name.into(),
                platform: new.platform.into(),
                created_ms: now_ms(),
                last_seen_ms: 0,
                role: gives.as_ref().map_or(Role::Both, |g| g.role),
                pending,
                cli: false,
                host: false,
                caps_ms: now_ms(),
                user: Some(gives.is_none()),
                manager: gives.as_ref().and_then(|g| g.manager.clone()),
                guests: Vec::new(),
                caps: gives.and_then(|g| g.caps),
            };
            put(&mut t, key, &d)?;
            Ok(Registered::Ok(Box::new(self.info(key, &d))))
        })
    }

    /// How a device signed in, for the server's administrator: "user"
    /// (through GitHub, as the account's person) or "managed" (with an
    /// enrollment key), with "(assumed)" for a device registered before
    /// this was recorded, whose kind is inferred (see `DeviceRec::is_user`).
    pub fn device_kind(&self, key: &str) -> Result<String> {
        let Some(d) = self.read::<DeviceRec>(DEVICES, key)? else {
            bail!("no such device");
        };
        Ok(match d.user {
            Some(true) => "user".into(),
            Some(false) => "managed".into(),
            None if d.is_user() => "user (assumed)".into(),
            None => "managed (assumed)".into(),
        })
    }

    /// Records how a device signed in (`user`: as the account's person),
    /// as the server's administrator states it: for a device registered
    /// before this was recorded, whose inferred kind may be wrong. Its
    /// account and name.
    pub fn set_device_user(&self, key: &str, user: bool) -> Result<(u64, String)> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                bail!("no such device");
            };
            d.user = Some(user);
            put(&mut t, key, &d)?;
            Ok((d.account, d.name))
        })
    }

    /// Records whether device `key` is a headless one, and a host device
    /// (as it says); whether that changed.
    pub fn set_cli(&self, key: &str, cli: bool, host: bool) -> Result<bool> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            match get::<DeviceRec>(&t, key)? {
                Some(mut d) if d.cli != cli || d.host != host => {
                    d.cli = cli;
                    d.host = host;
                    put(&mut t, key, &d)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    /// Every managed device (with capabilities), by account.
    pub fn managed(&self) -> Result<Vec<(u64, Vec<DeviceInfo>)>> {
        let mut by: std::collections::BTreeMap<u64, Vec<DeviceInfo>> = Default::default();
        for (k, d) in self.read_all::<DeviceRec>(DEVICES)? {
            if d.caps.is_some() {
                by.entry(d.account).or_default().push(self.info(&k, &d));
            }
        }
        Ok(by.into_iter().collect())
    }

    /// Moves managed device `key` to account `to` (an admin taking it
    /// over), with its sessions; its capabilities keep only what's valid
    /// there: `to` and its collaborators (`collaborators`), and `to`'s own
    /// managed devices (`managed`, IDs). The account it was on.
    pub fn move_device(
        &self,
        key: &str,
        to: u64,
        collaborators: &[u64],
        managed: &[String],
    ) -> Result<u64> {
        use remotesync_coord::caps::{Accept, Who};
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                bail!("No such device");
            };
            let Some(c) = d.caps.as_mut() else {
                bail!("Only managed devices may be taken over");
            };
            let from = d.account;
            if from == to {
                bail!("The device is already on this account");
            }
            let devices = all::<DeviceRec>(&t)?;
            if Db::name_taken(&devices, to, key, &d.name, true) {
                bail!("The device name is in use on this account");
            }
            if let Accept::Selection(es) = &mut c.accept {
                es.retain(|e| match &e.who {
                    Who::Person(a) => *a == to || collaborators.contains(a),
                    Who::Device(id) => managed.contains(id),
                });
            }
            c.ssh_in.retain(|a| collaborators.contains(a));
            d.account = to;
            d.caps_ms = now_ms();
            // It leaves its fleet; a fleet it managed stays behind.
            d.manager = None;
            put(&mut t, key, &d)?;
            Db::release_fleet(&mut t, key)?;
            let mut s = w.open_table(SESSIONS)?;
            for (h, mut r) in all::<SessionRec>(&s)? {
                if r.device == key {
                    r.account = to;
                    put(&mut s, &h, &r)?;
                }
            }
            Ok(from)
        })
    }

    /// Takes `person` out of the capabilities of `owner`'s devices (Accept
    /// entries, SSH In): the collaboration ended. Whether any changed.
    pub fn prune_person(&self, owner: u64, person: u64) -> Result<bool> {
        use remotesync_coord::caps::{Accept, Who};
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let mut changed = false;
            for (key, mut d) in all::<DeviceRec>(&t)? {
                if d.account == owner && d.guests.iter().any(|g| g.account == person) {
                    d.guests.retain(|g| g.account != person);
                    put(&mut t, &key, &d)?;
                    changed = true;
                }
                let Some(c) = d.caps.as_mut().filter(|_| d.account == owner) else {
                    continue;
                };
                let before = c.clone();
                c.ssh_in.retain(|a| *a != person);
                if let Accept::Selection(es) = &mut c.accept {
                    es.retain(|e| e.who != Who::Person(person));
                }
                if *c != before {
                    d.caps_ms = now_ms();
                    put(&mut t, &key, &d)?;
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    /// Records the collaborators user device `key` lets in (protocol 1.5),
    /// keeping only `contacts` (its account's collaborators): whether the
    /// list changed. A managed device has capabilities for this instead.
    pub fn set_guests(
        &self,
        key: &str,
        mut guests: Vec<remotesync_coord::proto::Guest>,
        contacts: &[u64],
    ) -> Result<bool> {
        use remotesync_coord::proto::{GUEST_PORTS_MAX, GUESTS_MAX};
        if guests.len() > GUESTS_MAX
            || guests
                .iter()
                .any(|g| g.access.ports.len() > GUEST_PORTS_MAX)
        {
            bail!("too many collaborators or ports");
        }
        guests.retain(|g| {
            contacts.contains(&g.account) && (g.access.ssh || !g.access.ports.is_empty())
        });
        guests.sort_by_key(|g| g.account);
        guests.dedup_by_key(|g| g.account);
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(false);
            };
            if !d.is_user() {
                bail!("the capabilities of a managed device determine whom it admits");
            }
            if d.guests == guests {
                return Ok(false);
            }
            d.guests = guests;
            put(&mut t, key, &d)?;
            Ok(true)
        })
    }

    /// The IDs of `account`'s managed devices (signed in with a key).
    pub fn managed_ids(&self, account: u64) -> Result<Vec<String>> {
        Ok(self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.account == account && !d.is_user())
            .filter_map(|(k, d)| remotesync_coord::ids::device_id(&self.info(&k, &d)).ok())
            .collect())
    }

    /// Sets device `key`'s capabilities: the account it's on, if it has
    /// capabilities to set (a managed device).
    pub fn set_caps(&self, key: &str, caps: Caps) -> Result<Option<u64>> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(None);
            };
            // Managed devices only, and headless devices signed in with a
            // key before capabilities (they get some now).
            if d.caps.is_none() && !d.cli {
                return Ok(None);
            }
            d.role = caps.role();
            d.caps = Some(caps);
            d.caps_ms = now_ms();
            put(&mut t, key, &d)?;
            Ok(Some(d.account))
        })
    }

    /// Approves `account`'s pending device `key`: whether it was one.
    pub fn approve_device(&self, account: u64, key: &str) -> Result<bool> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            match get::<DeviceRec>(&t, key)? {
                Some(mut d) if d.account == account && d.pending => {
                    d.pending = false;
                    put(&mut t, key, &d)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    pub fn device(&self, key: &str) -> Result<Option<(u64, DeviceInfo)>> {
        Ok(self
            .read::<DeviceRec>(DEVICES, key)?
            .map(|d| (d.account, self.info(key, &d))))
    }

    pub fn devices(&self, account: u64) -> Result<Vec<DeviceInfo>> {
        let mut list: Vec<(String, DeviceRec)> = self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.account == account)
            .collect();
        list.sort_by_key(|(_, d)| d.created_ms);
        Ok(list.iter().map(|(k, d)| self.info(k, d)).collect())
    }

    fn update_device(&self, key: &str, f: impl FnOnce(&mut DeviceRec)) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            if let Some(mut d) = get::<DeviceRec>(&t, key)? {
                f(&mut d);
                put(&mut t, key, &d)?;
            }
            Ok(())
        })
    }

    /// Renames device `key`; refused if a managed device's name would be
    /// taken twice on its account (see [`Db::name_taken`]).
    pub fn rename(&self, key: &str, name: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let Some(mut d) = get::<DeviceRec>(&t, key)? else {
                return Ok(());
            };
            let all = all::<DeviceRec>(&t)?;
            if Db::name_taken(&all, d.account, key, name, !d.is_user()) {
                bail!("The device name is in use on this account");
            }
            d.name = name.into();
            put(&mut t, key, &d)
        })
    }

    pub fn seen(&self, key: &str) -> Result<()> {
        self.update_device(key, |d| d.last_seen_ms = now_ms())
    }

    /// The keys of the devices in manager `manager`'s fleet.
    pub fn fleet(&self, manager: &str) -> Result<Vec<String>> {
        Ok(self
            .read_all::<DeviceRec>(DEVICES)?
            .into_iter()
            .filter(|(_, d)| d.manager.as_deref() == Some(manager))
            .map(|(k, _)| k)
            .collect())
    }

    /// The devices of `manager`'s fleet stay, under their sponsor alone.
    fn release_fleet(t: &mut T<'_>, manager: &str) -> Result<()> {
        for (k, mut d) in all::<DeviceRec>(t)? {
            if d.manager.as_deref() == Some(manager) {
                d.manager = None;
                put(t, &k, &d)?;
            }
        }
        Ok(())
    }

    /// Removes a device and its sessions; a fleet it managed stays.
    pub fn remove_device(&self, key: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            t.remove(key)?;
            Db::release_fleet(&mut t, key)?;
            drop(t);
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.device == key)?;
            Ok(())
        })
    }

    pub fn create_session(&self, token: &str, device: &str, account: u64) -> Result<()> {
        self.write(|w| {
            let now = now_ms();
            put(
                &mut w.open_table(SESSIONS)?,
                &hash_token(token),
                &SessionRec {
                    device: device.into(),
                    account,
                    created_ms: now,
                    last_used_ms: now,
                },
            )
        })
    }

    /// The session for `token`, touching it.
    pub fn session(&self, token: &str) -> Result<Option<Session>> {
        let hash = hash_token(token);
        self.write(|w| {
            let mut t = w.open_table(SESSIONS)?;
            let Some(mut s) = get::<SessionRec>(&t, &hash)? else {
                return Ok(None);
            };
            s.last_used_ms = now_ms();
            put(&mut t, &hash, &s)?;
            Ok(Some(Session {
                device: s.device,
                account: s.account,
            }))
        })
    }

    /// Whether `device` may use the relay: `token` is a live session of
    /// that same device.
    /// A signed-in, approved device (a pending one may not use the relay).
    pub fn relay_allowed(&self, device: &str, token: &str) -> Result<bool> {
        Ok(self
            .read::<SessionRec>(SESSIONS, &hash_token(token))?
            .is_some_and(|s| s.device == device)
            && self
                .read::<DeviceRec>(DEVICES, device)?
                .is_some_and(|d| !d.pending))
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        self.write(|w| {
            w.open_table(SESSIONS)?.remove(hash_token(token).as_str())?;
            Ok(())
        })
    }

    pub fn delete_sessions_of_account(&self, account: u64) -> Result<()> {
        self.write(|w| {
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.account == account)?;
            Ok(())
        })
    }

    // ── enrollment keys ──

    /// Stores a key the account's device made (its secret's hash). Refused
    /// if the ID is in use or the account has a live key of that name.
    pub fn create_key(
        &self,
        id: &str,
        account: u64,
        label: &str,
        hash: &str,
        expires_ms: i64,
        gives: KeyGives,
    ) -> Result<()> {
        let now = now_ms();
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            remove_where::<KeyRec>(&mut t, |_, k| expired(k.expires_ms, now))?;
            if get::<KeyRec>(&t, id)?.is_some() {
                bail!("that key ID is in use; try again");
            }
            let mine = all::<KeyRec>(&t)?
                .into_iter()
                .filter(|(_, k)| k.account == account)
                .map(|(_, k)| k.label)
                .collect::<Vec<_>>();
            if remotesync_coord::keys::name_taken(label, mine.iter().map(String::as_str)) {
                bail!("you already have a key named “{label}”");
            }
            put(
                &mut t,
                id,
                &KeyRec {
                    account,
                    label: label.into(),
                    hash: hash.into(),
                    expires_ms,
                    created_ms: now,
                    role: gives.role,
                    caps: gives.caps,
                    manager: gives.manager,
                },
            )
        })
    }

    /// The account's live keys (expired ones are dropped; used ones are
    /// gone already).
    pub fn keys(&self, account: u64) -> Result<Vec<KeyInfo>> {
        let now = now_ms();
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            remove_where::<KeyRec>(&mut t, |_, k| expired(k.expires_ms, now))?;
            let mut list: Vec<(String, KeyRec)> = all::<KeyRec>(&t)?
                .into_iter()
                .filter(|(_, k)| k.account == account)
                .collect();
            list.sort_by_key(|(_, k)| k.created_ms);
            Ok(list
                .into_iter()
                .map(|(id, k)| KeyInfo {
                    id,
                    label: k.label,
                    expires_ms: k.expires_ms,
                    created_ms: k.created_ms,
                    role: k.role,
                    caps: k.caps,
                    manager: k.manager,
                })
                .collect())
        })
    }

    /// Spends the key `rsk_<id>_<secret>`: it signs in this one device,
    /// and is gone. Returns its account and what it gives.
    pub fn use_key(&self, key: &str) -> Result<Option<(u64, KeyGives)>> {
        let Some((id, secret)) = remotesync_coord::keys::parse(key) else {
            return Ok(None);
        };
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            let Some(k) = get::<KeyRec>(&t, id)? else {
                return Ok(None);
            };
            if expired(k.expires_ms, now_ms()) || k.hash != remotesync_coord::keys::hash(secret) {
                return Ok(None);
            }
            t.remove(id)?;
            Ok(Some((
                k.account,
                KeyGives {
                    role: k.role,
                    caps: k.caps,
                    manager: k.manager,
                },
            )))
        })
    }

    /// Revokes `account`'s key `id`; with `manager`, only a key that
    /// manager created.
    pub fn revoke_key(&self, account: u64, id: &str, manager: Option<&str>) -> Result<bool> {
        self.write(|w| {
            Ok(remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |k, r| {
                k == id
                    && r.account == account
                    && manager.is_none_or(|m| r.manager.as_deref() == Some(m))
            })? > 0)
        })
    }

    pub fn delete_keys_of_account(&self, account: u64) -> Result<()> {
        self.write(|w| {
            remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |_, k| k.account == account)?;
            Ok(())
        })
    }

    // ── statistics ──

    pub fn put_stats_hour(&self, h: &crate::stats::Hour) -> Result<()> {
        self.write(|w| put(&mut w.open_table(STATS)?, &hour_key(h.hour), h))
    }

    /// The kept hours, oldest first.
    pub fn stats_hours(&self) -> Result<Vec<crate::stats::Hour>> {
        Ok(self
            .read_all(STATS)?
            .into_iter()
            .filter(|(k, _)| k != STATS_EARLIER)
            .map(|(_, h)| h)
            .collect())
    }

    /// The hours no longer kept, added up (for the cumulative totals).
    pub fn stats_earlier(&self) -> Result<crate::stats::Hour> {
        Ok(self.read(STATS, STATS_EARLIER)?.unwrap_or_default())
    }

    /// Drops the hours before `hour`, adding them to the earlier total.
    pub fn drop_stats_before(&self, hour: i64) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(STATS)?;
            let mut earlier: crate::stats::Hour = get(&t, STATS_EARLIER)?.unwrap_or_default();
            let old: Vec<(String, crate::stats::Hour)> = all::<crate::stats::Hour>(&t)?
                .into_iter()
                .filter(|(k, h)| k != STATS_EARLIER && h.hour < hour)
                .collect();
            if old.is_empty() {
                return Ok(());
            }
            for (k, h) in &old {
                earlier.add(h);
                t.remove(k.as_str())?;
            }
            earlier.hour = 0;
            put(&mut t, STATS_EARLIER, &earlier)
        })
    }

    // ── contacts ──

    /// Invites `to` from `from`. If `to` had already invited `from`, the
    /// contact is accepted.
    /// `from` asks `to` to collaborate. If `to` blocked `from`, nothing
    /// happens (and `from` isn't told). Asking someone `from` blocked
    /// unblocks them.
    /// `from` invites a GitHub account that hasn't signed in yet: the
    /// invitation waits for it, listed under `login` until then.
    pub fn invite_unsigned(&self, from: u64, to: u64, login: &str) -> Result<()> {
        if self.account(to)?.is_some() {
            return self.invite(from, to);
        }
        self.write(|w| {
            put(
                &mut w.open_table(INVITED)?,
                &to.to_string(),
                &InvitedRec {
                    login: login.to_string(),
                },
            )
        })?;
        self.invite(from, to)
    }

    pub fn invite(&self, from: u64, to: u64) -> Result<()> {
        if from == to {
            bail!("that is your account");
        }
        let key = pair(from, to);
        self.write(|w| {
            let mut blocks = w.open_table(BLOCKS)?;
            if get::<BlockRec>(&blocks, &format!("{to}:{from}"))?.is_some() {
                return Ok(());
            }
            blocks.remove(format!("{from}:{to}").as_str())?;
            drop(blocks);
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                None => put(
                    &mut t,
                    &key,
                    &ContactRec {
                        inviter: from,
                        accepted: false,
                        created_ms: now_ms(),
                        org: None,
                    },
                ),
                Some(mut c) if !c.accepted && c.inviter != from => {
                    c.accepted = true;
                    put(&mut t, &key, &c)
                }
                // Begun through an organization: now it outlasts it.
                Some(mut c) if c.org.is_some() => {
                    c.org = None;
                    put(&mut t, &key, &c)
                }
                Some(_) => Ok(()),
            }
        })
    }

    /// `from` writes to `to`, a member of `org` too, without an
    /// invitation: they become collaborators, for as long as they share an
    /// organization. Nothing happens if `to` blocked `from` (`false`; `from`
    /// isn't told). Writing to someone `from` blocked unblocks them.
    pub fn converse(&self, from: u64, to: u64, org: u64) -> Result<bool> {
        if from == to {
            bail!("that is your account");
        }
        let key = pair(from, to);
        self.write(|w| {
            let mut blocks = w.open_table(BLOCKS)?;
            if get::<BlockRec>(&blocks, &format!("{to}:{from}"))?.is_some() {
                return Ok(false);
            }
            blocks.remove(format!("{from}:{to}").as_str())?;
            drop(blocks);
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                None => put(
                    &mut t,
                    &key,
                    &ContactRec {
                        inviter: from,
                        accepted: true,
                        created_ms: now_ms(),
                        org: Some(org),
                    },
                )?,
                // An invitation either way: accepted, and kept as one.
                Some(mut c) if !c.accepted => {
                    c.accepted = true;
                    put(&mut t, &key, &c)?;
                }
                Some(_) => {}
            }
            Ok(true)
        })
    }

    /// Ends `account`'s conversations begun through an organization with
    /// those it no longer shares one with; the others it shares one with
    /// are kept under that one. Returns whom it no longer collaborates with.
    pub fn prune_org_contacts(&self, account: u64) -> Result<Vec<u64>> {
        let members: Vec<(String, MemberRec)> = self.read_all::<MemberRec>(MEMBERSHIPS)?;
        let orgs_of = |a: u64| -> std::collections::HashSet<u64> {
            let prefix = format!("{a}:");
            members
                .iter()
                .filter_map(|(k, _)| k.strip_prefix(&prefix)?.parse().ok())
                .collect()
        };
        let mine = orgs_of(account);
        let mut ended = Vec::new();
        self.write(|w| {
            let mut t = w.open_table(CONTACTS)?;
            for (k, mut c) in all::<ContactRec>(&t)? {
                let (Some(org), Some(other)) = (c.org, involves(&k, account)) else {
                    continue;
                };
                let theirs = orgs_of(other);
                if mine.contains(&org) && theirs.contains(&org) {
                    continue;
                }
                match mine.intersection(&theirs).min() {
                    Some(&shared) => {
                        c.org = Some(shared);
                        put(&mut t, &k, &c)?;
                    }
                    None => {
                        t.remove(k.as_str())?;
                        ended.push(other);
                    }
                }
            }
            Ok(())
        })?;
        Ok(ended)
    }

    /// `account` answers an invitation from `from`.
    pub fn answer(&self, account: u64, from: u64, accept: bool) -> Result<bool> {
        let key = pair(account, from);
        self.write(|w| {
            let mut t = w.open_table(CONTACTS)?;
            match get::<ContactRec>(&t, &key)? {
                Some(mut c) if c.inviter == from && !c.accepted => {
                    if accept {
                        c.accepted = true;
                        put(&mut t, &key, &c)?;
                    } else {
                        t.remove(key.as_str())?;
                    }
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    /// `blocker` blocks `blocked`: their collaboration (or invitation, either
    /// way) ends, and `blocked`'s invitations are dropped from now on.
    pub fn block(&self, blocker: u64, blocked: u64) -> Result<()> {
        if blocker == blocked {
            bail!("that is your account");
        }
        self.write(|w| {
            if get::<AccountRec>(&w.open_table(ACCOUNTS)?, &blocked.to_string())?
                .is_some_and(|a| a.owner)
            {
                bail!("the server's Owners cannot be blocked");
            }
            w.open_table(CONTACTS)?
                .remove(pair(blocker, blocked).as_str())?;
            put(
                &mut w.open_table(BLOCKS)?,
                &format!("{blocker}:{blocked}"),
                &BlockRec { at_ms: now_ms() },
            )
        })
    }

    pub fn unblock(&self, blocker: u64, blocked: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(BLOCKS)?
                .remove(format!("{blocker}:{blocked}").as_str())?;
            Ok(())
        })
    }

    /// The accounts `account` blocked, by login.
    pub fn blocked(&self, account: u64) -> Result<Vec<Account>> {
        let r = self.0.begin_read()?;
        let accounts = r.open_table(ACCOUNTS)?;
        let mut out = Vec::new();
        for (k, _) in all::<BlockRec>(&r.open_table(BLOCKS)?)? {
            let Some((by, other)) = k.split_once(':') else {
                continue;
            };
            if by != account.to_string() {
                continue;
            }
            let Ok(other) = other.parse::<u64>() else {
                continue;
            };
            if let Some(a) = get::<AccountRec>(&accounts, &other.to_string())? {
                out.push(account_of(other, &a));
            }
        }
        out.sort_by(|x, y| x.login.cmp(&y.login));
        Ok(out)
    }

    pub fn remove_contact(&self, x: u64, y: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(CONTACTS)?.remove(pair(x, y).as_str())?;
            Ok(())
        })
    }

    pub fn are_contacts(&self, x: u64, y: u64) -> Result<bool> {
        Ok(self
            .read::<ContactRec>(CONTACTS, &pair(x, y))?
            .is_some_and(|c| c.accepted))
    }

    /// The collaborators of `account` begun through an organization, with
    /// that organization.
    pub fn contact_orgs(&self, account: u64) -> Result<HashMap<u64, u64>> {
        Ok(self
            .read_all::<ContactRec>(CONTACTS)?
            .into_iter()
            .filter_map(|(k, c)| Some((involves(&k, account)?, c.org?)))
            .collect())
    }

    /// (accepted, invites to `account`, invites from `account`).
    pub fn contacts(&self, account: u64) -> Result<(Vec<Account>, Vec<Account>, Vec<Account>)> {
        let r = self.0.begin_read()?;
        let accounts = r.open_table(ACCOUNTS)?;
        let invited = r.open_table(INVITED)?;
        let mut rows: Vec<(Account, ContactRec)> = Vec::new();
        for (k, c) in all::<ContactRec>(&r.open_table(CONTACTS)?)? {
            let Some(other) = involves(&k, account) else {
                continue;
            };
            if let Some(a) = get::<AccountRec>(&accounts, &other.to_string())? {
                rows.push((account_of(other, &a), c));
            } else if c.inviter == account
                && let Some(i) = get::<InvitedRec>(&invited, &other.to_string())?
            {
                // Invited before signing in: listed as any invitation.
                rows.push((
                    Account {
                        id: other,
                        login: i.login,
                        ..Default::default()
                    },
                    c,
                ));
            }
        }
        rows.sort_by(|x, y| x.0.login.cmp(&y.0.login));
        let (mut acc, mut inc, mut out) = (vec![], vec![], vec![]);
        for (a, c) in rows {
            if c.accepted {
                acc.push(a);
            } else if c.inviter == account {
                out.push(a);
            } else {
                inc.push(a);
            }
        }
        Ok((acc, inc, out))
    }
}

/// Keeps the database (session hashes, GitHub tokens) away from other
/// local users.
/// Where backups go: `backups/` beside the database.
pub fn backups_dir(database: &Path) -> std::path::PathBuf {
    database.parent().unwrap_or(Path::new(".")).join("backups")
}

/// A finished backup.
#[derive(Debug)]
pub struct Backup {
    pub path: std::path::PathBuf,
    pub records: usize,
    /// Older backups deleted to keep the count.
    pub pruned: usize,
}

impl Db {
    /// Copies the database, as it is at this moment, into a new file
    /// `dir/server-<UTC time>.redb` while the server keeps running: one read
    /// transaction sees a consistent snapshot. The copy is written beside
    /// its final name and renamed into place once committed, so a backup
    /// file is always whole. With `keep`, only the newest `keep` backups
    /// stay. Restore one by putting it in the database's place (server
    /// stopped).
    pub fn backup_into(&self, dir: &Path, keep: Option<usize>) -> Result<Backup> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        restrict_dir(dir);
        let stamp = utc_stamp(now_ms());
        let mut n = 0;
        let (name, path) = loop {
            let name = match n {
                0 => format!("server-{stamp}.redb"),
                n => format!("server-{stamp}-{n}.redb"),
            };
            let path = dir.join(&name);
            if !path.exists() {
                break (name, path);
            }
            n += 1;
        };
        let part = dir.join(format!(".{name}.part"));
        let _ = std::fs::remove_file(&part);
        let records = (|| -> Result<usize> {
            let snap = self.0.begin_read()?;
            let out = Database::create(&part)?;
            restrict(&part);
            let w = out.begin_write()?;
            let mut records = 0;
            for def in ALL {
                let src = snap.open_table(def)?;
                let mut dst = w.open_table(def)?;
                for row in src.iter()? {
                    let (k, v) = row?;
                    dst.insert(k.value(), v.value())?;
                    records += 1;
                }
            }
            w.commit()?;
            Ok(records)
        })();
        let records = match records {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e.context(format!("writing {}", part.display())));
            }
        };
        std::fs::rename(&part, &path)?;
        let mut pruned = 0;
        if let Some(keep) = keep {
            let mut old: Vec<_> = std::fs::read_dir(dir)?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("server-") && n.ends_with(".redb"))
                .collect();
            // The names sort by time.
            old.sort();
            let excess = old.len().saturating_sub(keep.max(1));
            for n in &old[..excess] {
                if std::fs::remove_file(dir.join(n)).is_ok() {
                    pruned += 1;
                }
            }
        }
        Ok(Backup {
            path,
            records,
            pruned,
        })
    }
}

/// `YYYYMMDD-HHMMSS` in UTC.
fn utc_stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn restrict_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev<'a>(key: &'a str, name: &'a str) -> NewDevice<'a> {
        NewDevice {
            key,
            cert: "c",
            name,
            platform: "",
        }
    }

    fn acct(id: u64, login: &str) -> Account {
        Account {
            id,
            login: login.into(),
            ..Default::default()
        }
    }

    /// A display name set is shown instead of the GitHub name, and stays
    /// when the person signs in again; cleared, the GitHub name returns.
    #[test]
    fn a_display_name_outlasts_sign_in() {
        let db = Db::memory().unwrap();
        let gh = Account {
            name: Some("Ann Lee".into()),
            ..acct(1, "ann")
        };
        db.upsert_account(&gh, None).unwrap();
        assert_eq!(
            db.account(1).unwrap().unwrap().name.as_deref(),
            Some("Ann Lee")
        );
        db.set_display_name(1, Some("Ann".into())).unwrap();
        db.upsert_account(&gh, None).unwrap();
        assert_eq!(db.account(1).unwrap().unwrap().name.as_deref(), Some("Ann"));
        assert_eq!(
            db.names(1).unwrap(),
            (Some("Ann".into()), Some("Ann Lee".into()))
        );
        db.set_display_name(1, None).unwrap();
        assert_eq!(
            db.account(1).unwrap().unwrap().name.as_deref(),
            Some("Ann Lee")
        );
    }

    #[test]
    fn devices_join_on_sign_in_and_keys_bound_to_one_account() {
        let db = Db::memory().unwrap();
        db.upsert_account(&acct(1, "ann"), None).unwrap();
        db.upsert_account(&acct(2, "bob"), None).unwrap();
        let Registered::Ok(d) = db
            .register_device(1, &dev("k1", "a"), 4, None, false)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(d.status, DeviceStatus::Approved);
        let Registered::Ok(d) = db
            .register_device(1, &dev("k2", "b"), 4, None, false)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(d.status, DeviceStatus::Approved);
        assert!(matches!(
            db.register_device(2, &dev("k1", "x"), 4, None, false)
                .unwrap(),
            Registered::OtherAccount
        ));
        assert!(matches!(
            db.register_device(1, &dev("k3", "x"), 2, None, false)
                .unwrap(),
            Registered::TooManyDevices
        ));
        db.create_session("tok", "k2", 1).unwrap();
        assert!(db.relay_allowed("k2", "tok").unwrap());
        assert!(!db.relay_allowed("k1", "tok").unwrap());
        assert!(!db.relay_allowed("k2", "other").unwrap());
        db.remove_device("k2").unwrap();
        assert!(db.session("tok").unwrap().is_none());
    }

    /// A device registered before how it signed in was recorded is assumed
    /// a user device (an early key gave the same role and no capabilities); the
    /// administrator can record it as managed, which takes the account's
    /// authority away from it.
    #[test]
    fn a_device_of_unrecorded_kind_can_be_recorded_as_managed() {
        let db = Db::memory().unwrap();
        db.upsert_account(&acct(1, "ann"), None).unwrap();
        db.register_device(1, &dev("k1", "probe"), 4, None, false)
            .unwrap();
        assert_eq!(db.device_kind("k1").unwrap(), "user");
        // As a record written before `user` existed.
        db.write(|w| {
            let mut t = w.open_table(DEVICES)?;
            let mut d = get::<DeviceRec>(&t, "k1")?.unwrap();
            d.user = None;
            put(&mut t, "k1", &d)
        })
        .unwrap();
        assert_eq!(db.device_kind("k1").unwrap(), "user (assumed)");
        assert!(db.device("k1").unwrap().unwrap().1.user);

        assert_eq!(
            db.set_device_user("k1", false).unwrap(),
            (1, "probe".to_string())
        );
        assert_eq!(db.device_kind("k1").unwrap(), "managed");
        assert!(!db.device("k1").unwrap().unwrap().1.user);
        assert!(db.set_device_user("nope", false).is_err());
    }

    #[test]
    fn service_accounts_and_roles() {
        let db = Db::memory().unwrap();
        db.upsert_account(&acct(7, "lab"), None).unwrap();
        let s = db.create_service_account("nasd").unwrap();
        assert!(Account::is_service(s.id) && s.id == SERVICE_BASE);
        assert!(db.create_service_account("x").is_err(), "too short");
        assert!(db.create_service_account("NASD").is_err(), "name taken");
        assert!(db.create_service_account("bad name").is_err());
        let t = db.create_service_account("inst").unwrap();
        assert_eq!(t.id, SERVICE_BASE + 1);
        assert_eq!(db.account_by_login("nasd").unwrap().unwrap().id, s.id);
        assert_eq!(
            db.account_by_login(&s.id.to_string())
                .unwrap()
                .unwrap()
                .login,
            "nasd"
        );
        // No GitHub token: never re-checked against the organisation.
        assert!(db.accounts_to_check(i64::MAX, i64::MAX).unwrap().is_empty());
        // A GitHub user can share the name; then only the ID finds either.
        db.upsert_account(&acct(9, "inst"), None).unwrap();
        assert!(db.account_by_login("inst").is_err());
        assert_eq!(db.account_by_login("9").unwrap().unwrap().id, 9);

        // The key's role goes to the device, also when it signs in again.
        let r = |key: &str, role| match db
            .register_device(s.id, &dev(key, key), 10, role, false)
            .unwrap()
        {
            Registered::Ok(d) => d.role,
            _ => panic!("not registered"),
        };
        assert_eq!(r("i1", Some(KeyGives::role(Role::Sender))), Role::Sender);
        assert_eq!(r("i1", None), Role::Sender, "a browser sign-in keeps it");
        assert_eq!(r("i1", Some(KeyGives::role(Role::Both))), Role::Both);
        assert_eq!(r("i2", None), Role::Both);
    }

    #[test]
    fn capabilities_are_signed_and_set() {
        let db = Db::memory().unwrap();
        let caps = Caps {
            receive: true,
            ssh_in: vec![9],
            tunnel: vec![(8080, 8080)],
            ..Caps::default()
        };
        db.register_device(
            1,
            &dev("c1", "sink"),
            4,
            Some(KeyGives::caps(caps.clone())),
            false,
        )
        .unwrap();
        db.register_device(1, &dev("a1", "laptop"), 4, None, false)
            .unwrap();
        let listed = |key: &str| db.device(key).unwrap().unwrap().1;
        // The key's capabilities, signed: they check against the server's
        // key, and the role follows them.
        let d = listed("c1");
        assert_eq!(d.role, Role::Receiver);
        let body = d.caps.unwrap().open(&db.caps_key()).unwrap();
        assert_eq!((body.device.as_str(), &body.caps), ("c1", &caps));
        // The app's device has none, and none can be set.
        assert!(listed("a1").caps.is_none());
        assert_eq!(db.set_caps("a1", caps.clone()).unwrap(), None);
        // Set: signed again, newer.
        let more = Caps { send: true, ..caps };
        assert_eq!(db.set_caps("c1", more.clone()).unwrap(), Some(1));
        let d = listed("c1");
        assert_eq!(d.role, Role::Both);
        let again = d.caps.unwrap().open(&db.caps_key()).unwrap();
        assert_eq!(again.caps, more);
        assert!(again.issued_ms >= body.issued_ms);
    }

    #[test]
    fn a_new_capabilities_key_is_vouched_for_by_the_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let old = {
            let db = Db::open(&path).unwrap();
            assert!(db.caps_handover().is_none());
            let old = db.caps_key();
            db.rotate_caps_key().unwrap();
            // Signs with the old one until restarted.
            assert_eq!(db.caps_key(), old);
            old
        };
        let db = Db::open(&path).unwrap();
        let new = db.caps_key();
        assert_ne!(new, old);
        assert!(db.caps_handover().unwrap().vouches(&old, &new));
    }

    #[test]
    fn managed_device_names_are_unique_on_their_account() {
        let db = Db::memory().unwrap();
        let key = || Some(KeyGives::caps(Caps::preset(Role::Receiver)));
        let ok = |r: Registered| matches!(r, Registered::Ok(_));
        assert!(ok(db
            .register_device(1, &dev("m1", "lab-nas"), 10, key(), false)
            .unwrap()));
        // Another managed device, or one of the person's own: not that
        // name (compared as host labels).
        assert!(matches!(
            db.register_device(1, &dev("m2", "Lab NAS"), 10, key(), false)
                .unwrap(),
            Registered::NameTaken
        ));
        assert!(matches!(
            db.register_device(1, &dev("u1", "lab-nas"), 10, None, false)
                .unwrap(),
            Registered::NameTaken
        ));
        // The person's own devices may share one; another account may too.
        assert!(ok(db
            .register_device(1, &dev("u2", "laptop"), 10, None, false)
            .unwrap()));
        assert!(ok(db
            .register_device(1, &dev("u3", "laptop"), 10, None, false)
            .unwrap()));
        assert!(ok(db
            .register_device(2, &dev("o1", "lab-nas"), 10, key(), false)
            .unwrap()));
        // Renaming onto it: refused; elsewhere: fine.
        assert!(db.rename("u2", "LAB-nas").is_err());
        assert!(db.rename("u2", "desk").is_ok());
        assert!(db.rename("m1", "lab-nas").is_ok(), "its own name");
    }

    #[test]
    fn collaborators_see_only_what_is_theirs() {
        use remotesync_coord::caps::{Accept, Entry, Gets, Who};
        let db = Db::memory().unwrap();
        let entry = |who| {
            Entry::new(
                who,
                Gets {
                    receive: true,
                    ..Gets::default()
                },
            )
        };
        let caps = Caps {
            receive: true,
            accept: Accept::Selection(vec![entry(Who::Person(2)), entry(Who::Person(3))]),
            ssh_in: vec![4],
            ..Caps::default()
        };
        db.register_device(1, &dev("c1", "sink"), 4, Some(KeyGives::caps(caps)), false)
            .unwrap();
        let d = db.device("c1").unwrap().unwrap().1;
        // Person 2: shown, with their entry only, signed for them.
        let theirs = db.for_person(d.clone(), 2).unwrap();
        let body = theirs.caps.unwrap().open(&db.caps_key()).unwrap();
        assert_eq!(body.account, 1);
        assert_eq!(
            body.caps.accept,
            Accept::Selection(vec![entry(Who::Person(2))])
        );
        assert!(body.caps.ssh_in.is_empty());
        // Person 4 (SSH only): shown. Person 5: not at all.
        assert!(db.for_person(d.clone(), 4).is_some());
        assert!(db.for_person(d, 5).is_none());
    }

    #[test]
    fn blocks_drop_requests_and_bans_hold_by_id() {
        let db = Db::memory().unwrap();
        for (i, l) in [(1, "ann"), (2, "bob")] {
            db.upsert_account(&acct(i, l), None).unwrap();
        }
        db.invite(1, 2).unwrap();
        db.answer(2, 1, true).unwrap();
        // Blocking ends the collaboration; their requests go nowhere.
        db.block(2, 1).unwrap();
        assert!(!db.are_contacts(1, 2).unwrap());
        assert_eq!(db.blocked(2).unwrap()[0].login, "ann");
        db.invite(1, 2).unwrap();
        assert!(db.contacts(2).unwrap().1.is_empty(), "no request shows up");
        // Asking someone you blocked unblocks them.
        db.invite(2, 1).unwrap();
        assert!(db.blocked(2).unwrap().is_empty());
        assert_eq!(db.contacts(1).unwrap().1.len(), 1);
        db.block(2, 1).unwrap();
        db.unblock(2, 1).unwrap();
        assert!(db.blocked(2).unwrap().is_empty());
        // Deleting an account takes its blocks along.
        db.block(2, 1).unwrap();
        db.delete_account(2).unwrap();
        assert!(db.blocked(2).unwrap().is_empty());

        db.ban(1, "ann").unwrap();
        assert!(db.is_banned(1).unwrap() && !db.is_banned(2).unwrap());
        assert_eq!(db.bans().unwrap()[0].id, 1);
        assert!(db.unban(1).unwrap());
        assert!(!db.unban(1).unwrap(), "already lifted");
    }

    #[test]
    fn admin_tags_show_and_cant_be_blocked() {
        let db = Db::memory().unwrap();
        for (i, l) in [(1, "ann"), (2, "bob")] {
            db.upsert_account(&acct(i, l), None).unwrap();
        }
        db.block(2, 1).unwrap();
        // Tagging lifts blocks against the admin, and refuses new ones.
        assert!(db.set_owner(1, true).unwrap().owner);
        assert!(db.blocked(2).unwrap().is_empty());
        let e = db.block(2, 1).unwrap_err().to_string();
        assert!(e.contains("cannot be blocked"), "{e}");
        assert_eq!(db.owners().unwrap()[0].login, "ann");
        assert!(db.account(1).unwrap().unwrap().owner);
        // Signing in again keeps the tag.
        db.upsert_account(&acct(1, "ann"), None).unwrap();
        assert!(db.account(1).unwrap().unwrap().owner);
        db.set_owner(1, false).unwrap();
        assert!(db.owners().unwrap().is_empty());
        db.block(2, 1).unwrap();
        assert!(db.set_owner(9, true).is_err(), "no such account");
        let svc = db.create_service_account("nasd").unwrap();
        let e = db.set_owner(svc.id, true).unwrap_err().to_string();
        assert!(e.contains("service account"), "{e}");
        assert!(db.set_owner(svc.id, false).is_ok(), "untagging is harmless");
    }

    #[test]
    fn conversations_through_an_organization_last_while_it_is_shared() {
        use crate::auth::{Membership, OrgCheck};
        let db = Db::memory().unwrap();
        for (i, l) in [(1, "ann"), (2, "bob"), (3, "cy"), (4, "dee")] {
            db.upsert_account(&acct(i, l), None).unwrap();
        }
        let member = |org| OrgCheck {
            org,
            membership: Membership::Member,
            owner: false,
        };
        let gone = |org| OrgCheck {
            org,
            membership: Membership::NotMember("left".into()),
            owner: false,
        };
        for a in 1..=4 {
            db.set_memberships(a, &[member(10), member(20)]).unwrap();
        }
        assert!(db.converse(1, 2, 10).unwrap());
        assert!(db.converse(1, 3, 10).unwrap());
        assert!(db.are_contacts(1, 2).unwrap() && db.are_contacts(1, 3).unwrap());
        // Dee blocked Ann: nothing happens.
        db.block(4, 1).unwrap();
        assert!(!db.converse(1, 4, 10).unwrap());
        assert!(!db.are_contacts(1, 4).unwrap());
        // Cy invites Ann too: the collaboration outlasts the organization.
        db.invite(3, 1).unwrap();
        // Ann leaves 10: still sharing 20 with both.
        db.set_memberships(1, &[gone(10), member(20)]).unwrap();
        assert!(db.prune_org_contacts(1).unwrap().is_empty());
        assert!(db.are_contacts(1, 2).unwrap());
        // And 20: Bob's conversation ends, Cy's stays.
        db.set_memberships(1, &[gone(10), gone(20)]).unwrap();
        assert_eq!(db.prune_org_contacts(1).unwrap(), [2]);
        assert!(!db.are_contacts(1, 2).unwrap());
        assert!(db.are_contacts(1, 3).unwrap());
    }

    #[test]
    fn contacts_need_both_sides() {
        let db = Db::memory().unwrap();
        for (i, l) in [(1, "ann"), (2, "bob"), (3, "cy")] {
            db.upsert_account(&acct(i, l), None).unwrap();
        }
        db.invite(1, 2).unwrap();
        assert!(!db.are_contacts(1, 2).unwrap());
        // Only the invitee can accept.
        assert!(!db.answer(1, 2, true).unwrap());
        assert!(db.answer(2, 1, true).unwrap());
        assert!(db.are_contacts(2, 1).unwrap());
        // Crossing invitations accept each other.
        db.invite(1, 3).unwrap();
        db.invite(3, 1).unwrap();
        assert!(db.are_contacts(1, 3).unwrap());
        let (acc, inc, out) = db.contacts(1).unwrap();
        assert_eq!(acc.len(), 2);
        assert!(inc.is_empty() && out.is_empty());
        db.remove_contact(3, 1).unwrap();
        assert!(!db.are_contacts(1, 3).unwrap());
    }

    #[test]
    fn accounts_keys_and_deleting_cascades() {
        let db = Db::memory().unwrap();
        use crate::auth::GhToken;
        let expiring = GhToken {
            access: "gho_1".into(),
            refresh: Some("ghr_1".into()),
            expires_ms: Some(123),
        };
        db.upsert_account(&acct(1, "Ann"), Some(&expiring)).unwrap();
        db.upsert_account(&acct(2, "bob"), None).unwrap();
        // Logins match regardless of case; a token isn't lost on update.
        assert_eq!(db.account_by_login("ann").unwrap().unwrap().id, 1);
        db.upsert_account(&acct(1, "Ann"), None).unwrap();
        let due = |db: &Db| {
            db.accounts_to_check(i64::MAX, i64::MAX)
                .unwrap()
                .into_iter()
                .map(|d| (d.id, d.token))
                .collect::<Vec<_>>()
        };
        assert_eq!(due(&db), [(1, expiring.clone())]);
        // A renewal replaces all of it; a lasting token has no refresh.
        db.set_gh_token(1, &GhToken::lasting("gho_2")).unwrap();
        assert_eq!(due(&db), [(1, GhToken::lasting("gho_2"))]);
        // Tried just now: not due again until the retry time.
        db.mark_tried(1).unwrap();
        assert!(
            db.accounts_to_check(i64::MAX, now_ms() - 1000)
                .unwrap()
                .is_empty()
        );
        assert_eq!(due(&db).len(), 1);
        db.register_device(1, &dev("k1", "a"), 4, None, false)
            .unwrap();
        db.create_session("tok", "k1", 1).unwrap();
        let h = remotesync_coord::keys::hash;
        db.create_key(
            "1d1d1d1d",
            1,
            "lab-nas01",
            &h("sec"),
            now_ms() + 60_000,
            KeyGives::role(Role::Sender),
        )
        .unwrap();
        assert_eq!(db.use_key("rsk_1d1d1d1d_wrong").unwrap(), None);
        assert_eq!(
            db.use_key("rsk_1d1d1d1d_sec").unwrap(),
            Some((1, KeyGives::role(Role::Sender)))
        );
        // One device: the key is spent.
        assert_eq!(db.use_key("rsk_1d1d1d1d_sec").unwrap(), None, "single use");
        assert!(db.keys(1).unwrap().is_empty());
        // Names are unique per account, ignoring case; IDs are unique.
        db.create_key(
            "2d2d2d2d",
            1,
            "Lab-Box",
            &h("s2"),
            0,
            KeyGives::role(Role::Both),
        )
        .unwrap();
        assert!(
            db.create_key(
                "3d3d3d3d",
                1,
                "lab-box",
                &h("s3"),
                0,
                KeyGives::role(Role::Both)
            )
            .is_err()
        );
        assert!(
            db.create_key(
                "2d2d2d2d",
                1,
                "other-box",
                &h("s3"),
                0,
                KeyGives::role(Role::Both)
            )
            .is_err()
        );
        db.create_key(
            "4d4d4d4d",
            2,
            "lab-box",
            &h("s4"),
            0,
            KeyGives::role(Role::Both),
        )
        .expect("another account may use the name");
        // No expiry (0): listed, good once.
        assert!(
            db.keys(1)
                .unwrap()
                .iter()
                .any(|k| k.id == "2d2d2d2d" && k.expires_ms == 0)
        );
        assert_eq!(
            db.use_key("rsk_2d2d2d2d_s2").unwrap(),
            Some((1, KeyGives::role(Role::Both)))
        );
        // An expired key is refused and dropped; its name is free again.
        db.create_key(
            "5d5d5d5d",
            1,
            "old-box",
            &h("s5"),
            now_ms() - 1,
            KeyGives::role(Role::Both),
        )
        .unwrap();
        assert_eq!(db.use_key("rsk_5d5d5d5d_s5").unwrap(), None);
        assert!(!db.keys(1).unwrap().iter().any(|k| k.id == "5d5d5d5d"));
        db.create_key(
            "6d6d6d6d",
            1,
            "old-box",
            &h("s6"),
            0,
            KeyGives::role(Role::Both),
        )
        .unwrap();
        db.invite(1, 2).unwrap();
        assert_eq!(db.accounts().unwrap()[0].1, 1, "Ann has one device");
        db.delete_account(1).unwrap();
        assert!(db.account(1).unwrap().is_none());
        assert!(db.device("k1").unwrap().is_none());
        assert!(db.session("tok").unwrap().is_none());
        assert!(db.contacts(2).unwrap().1.is_empty());
    }

    #[test]
    fn one_process_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let db = Db::open(&path).unwrap();
        db.upsert_account(&acct(1, "ann"), None).unwrap();
        let err = Db::open(&path).err().expect("second open refused");
        assert!(format!("{err:#}").contains("in use"), "{err:#}");
        drop(db);
        assert!(
            Db::open(&path).unwrap().account(1).unwrap().is_some(),
            "kept"
        );
    }

    #[test]
    fn dropped_stats_hours_add_up_into_earlier() {
        use crate::stats::Hour;
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("server.db")).unwrap();
        for (hour, n) in [(10, 1), (11, 2), (12, 4)] {
            let h = Hour {
                hour,
                connections: n,
                peak_devices: n as u32,
                ..Default::default()
            };
            db.put_stats_hour(&h).unwrap();
        }
        db.drop_stats_before(12).unwrap();
        db.drop_stats_before(12).unwrap();
        let kept = db.stats_hours().unwrap();
        assert_eq!(kept.iter().map(|h| h.hour).collect::<Vec<_>>(), [12]);
        let e = db.stats_earlier().unwrap();
        assert_eq!((e.connections, e.peak_devices), (3, 2));
    }

    #[test]
    fn backup_is_a_consistent_openable_copy_and_prunes() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(1_797_098_400_000), "20261212-180000");
        assert_eq!(utc_stamp(951_782_400_000), "20000229-000000");

        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("server.db")).unwrap();
        let a = Account {
            id: 7,
            login: "ann".into(),
            ..Default::default()
        };
        db.upsert_account(&a, Some(&crate::auth::GhToken::lasting("ghtoken")))
            .unwrap();
        let backups = backups_dir(&dir.path().join("server.db"));
        let b = db.backup_into(&backups, Some(2)).unwrap();
        // The account, and the key capabilities are signed with.
        assert_eq!(b.records, 2);
        assert!(b.path.starts_with(&backups));
        // A later change isn't in the backup; the backup opens as a database.
        db.delete_account(7).unwrap();
        let copy = Db::open(&b.path).unwrap();
        assert_eq!(copy.account(7).unwrap().unwrap().login, "ann");
        drop(copy);
        // Older backups beyond `keep` go; stray files stay.
        for n in [
            "server-20000101-000000.redb",
            "server-20010101-000000.redb",
            "notes.txt",
        ] {
            std::fs::write(backups.join(n), b"x").unwrap();
        }
        let b2 = Db::open(&dir.path().join("other.db"))
            .unwrap()
            .backup_into(&backups, Some(2))
            .unwrap();
        assert_eq!(b2.pruned, 2);
        let mut left: Vec<_> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 3, "{left:?}");
        assert_eq!(left[0], "notes.txt");
    }
}
