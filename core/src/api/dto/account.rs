//! The account: its devices, collaborators and enrollment keys, as the server
//! lists them.

use remotesync_coord::ids;
use serde::Serialize;

use super::{MemberDto, OrgDto, RequestDto, RequestsDto};
use crate::Locked;
use crate::account::State;
use crate::config::Config;
use crate::identity::short_id;
use crate::node::Node;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    /// "signedOut" | "connecting" | "signIn" | "online" | "offline" | "unverified" | "denied"
    pub status: &'static str,
    /// The sign-in URL, or why it's offline / denied.
    pub detail: Option<String>,
    pub server: Option<String>,
    /// What the server said about itself when this device last connected:
    /// its release, commit and protocol (version and commit are empty
    /// from servers older than protocol 1.1).
    pub server_build: Option<ServerBuildDto>,
    pub login: Option<String>,
    /// The name others see: the display name set, else the GitHub profile
    /// name (none: the login is shown).
    pub name: Option<String>,
    /// The display name as set, and the GitHub profile name; `names`: the
    /// server keeps display names (protocol 1.7).
    pub display_name: Option<String>,
    pub github_name: Option<String>,
    pub names: bool,
    /// The account's ID: the person in `people` that is "My devices".
    pub id: Option<String>,
    pub org: Option<String>,
    pub devices: Vec<AccountDeviceDto>,
    pub contacts: Vec<AccountContactDto>,
    pub invites_in: Vec<AccountRefDto>,
    pub invites_out: Vec<AccountRefDto>,
    /// Accounts this one blocked.
    pub blocked: Vec<AccountRefDto>,
    /// The accounts tagged as the server's owners (this one may be among
    /// them).
    pub owners: Vec<AccountRefDto>,
    /// The organizations this account belongs to (from servers with
    /// protocol 1.6).
    pub orgs: Vec<OrgDto>,
    /// Invitation requests: to decide, and asked for.
    pub requests: RequestsDto,
    /// Minutes unused before devices count as away (the account's; none
    /// from servers that don't keep it).
    pub away_minutes: Option<u32>,
    /// Do not disturb (others see the account busy): until when (Unix
    /// milliseconds) and why; and whether the server keeps it at all.
    pub busy_until_ms: Option<i64>,
    pub busy_reason: Option<String>,
    pub dnd: bool,
    pub keys: Vec<KeyDto>,
    /// To an owner: every managed device on the server, with its sponsor
    /// and whole capabilities (empty otherwise).
    pub managed: Vec<ManagedDto>,
    /// An enrollment key just created here: shown once, for ten minutes.
    pub new_key: Option<NewKeyDto>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeviceDto {
    pub key: String,
    pub short_id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub asleep: bool,
    pub last_seen_ms: i64,
    pub is_me: bool,
    /// Waits for approval (signed in with a GitHub code or token).
    pub pending: bool,
    /// "both" | "sender" | "receiver"
    pub role: &'static str,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountContactDto {
    pub account_id: u64,
    pub login: String,
    /// Their display name, or GitHub profile name.
    pub name: Option<String>,
    pub devices: usize,
    pub online: usize,
    /// The organization the collaboration began through, without an
    /// invitation: it ends when the two no longer share one.
    pub org: Option<String>,
    /// An Admin of an organization both belong to.
    pub admin: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefDto {
    pub account_id: u64,
    pub login: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct KeyDto {
    pub id: String,
    /// The ID as people see it (`1F2E-3D4C`).
    pub fingerprint: String,
    pub label: String,
    /// 0: never.
    pub expires_ms: i64,
    pub created_ms: i64,
    /// "both" | "sender" | "receiver"
    pub role: &'static str,
    /// The capabilities it gives; none for keys made with a role only.
    pub caps: Option<remotesync_coord::caps::Caps>,
}

/// A managed device, as an admin sees it.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ManagedDto {
    /// Its key on its account (to set its capabilities, or take it over).
    pub key: String,
    pub short_id: String,
    pub name: String,
    /// Its sponsor: the account it's on.
    pub sponsor: String,
    pub sponsor_id: u64,
    pub online: bool,
    /// Checked against the server's key; none if they don't check.
    pub caps: Option<remotesync_coord::caps::Caps>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NewKeyDto {
    pub key: String,
    pub fingerprint: String,
    pub name: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServerBuildDto {
    pub version: String,
    pub commit: String,
    pub protocol: String,
}

/// A Do not disturb that hasn't ended.
fn busy_now(b: &Option<(i64, Option<String>)>) -> Option<&(i64, Option<String>)> {
    b.as_ref().filter(|b| b.0 > crate::chat::now_ms())
}

/// Person `id`'s Do not disturb: this account's own, or a contact's (as
/// the server lists it), if it hasn't ended.
pub(super) fn person_busy(node: &Node, id: &str) -> Option<(i64, Option<String>)> {
    let st = node.account.locked();
    let now = crate::chat::now_ms();
    if st.account.as_ref().is_some_and(|a| a.id.to_string() == id) {
        return busy_now(&st.busy).cloned();
    }
    let a = st
        .contacts
        .accepted
        .iter()
        .find(|c| c.account.id.to_string() == id)?;
    let until = a.account.busy_until_ms.filter(|t| *t > now)?;
    Some((until, a.account.busy_reason.clone()))
}

/// The name to show for person `id` (an account ID): this account's, or a
/// collaborator's, as the server gave it.
pub(super) fn person_name(node: &Node, id: &str) -> Option<String> {
    let st = node.account.locked();
    if let Some(a) = st.account.as_ref()
        && a.id.to_string() == id
    {
        return a.name.clone();
    }
    st.contacts
        .accepted
        .iter()
        .find(|c| c.account.id.to_string() == id)
        .and_then(|c| c.account.name.clone())
}

pub fn account(node: &Node) -> AccountDto {
    use crate::account::Status;

    // Signed in earlier: known even while the server is unreachable.
    let saved = node.config.locked().account.clone();
    // For checking managed devices' capabilities (taken before the account
    // lock: never the config's while holding it).
    let cfg = node.config.locked().clone();
    let mut st = node.account.locked();
    let new_key = st.shown_key().map(|k| NewKeyDto {
        key: k.key.clone(),
        fingerprint: remotesync_coord::keys::fingerprint(&k.id),
        name: k.name.clone(),
    });
    let (status, detail) = match &st.status {
        Status::SignedOut => ("signedOut", None),
        Status::Connecting => ("connecting", None),
        Status::SignIn(u) => ("signIn", Some(u.clone())),
        Status::Online => ("online", None),
        Status::Offline(e) => ("offline", Some(e.clone())),
        Status::Unverified(e) => ("unverified", Some(e.clone())),
        Status::Denied(r) => ("denied", Some(r.clone())),
    };
    let me = st.me.as_ref().map(|m| m.key.clone()).unwrap_or_default();
    let r = |a: &remotesync_coord::proto::Account| AccountRefDto {
        account_id: a.id,
        login: a.login.clone(),
    };
    AccountDto {
        status,
        detail,
        server: st
            .server
            .clone()
            .or(saved.as_ref().map(|a| a.server.clone())),
        server_build: st.info.as_ref().map(|i| ServerBuildDto {
            version: i.version.clone(),
            commit: i.commit.clone(),
            protocol: i.protocol.to_string(),
        }),
        login: st
            .account
            .as_ref()
            .map(|a| a.login.clone())
            .or(saved.as_ref().and_then(|a| a.login.clone())),
        name: st.account.as_ref().and_then(|a| a.name.clone()),
        display_name: st.names.as_ref().and_then(|n| n.0.clone()),
        github_name: st.names.as_ref().and_then(|n| n.1.clone()),
        names: st.names.is_some(),
        id: st
            .account
            .as_ref()
            .map(|a| a.id)
            .or(saved.as_ref().and_then(|a| a.id))
            .map(|id| id.to_string()),
        org: st.info.as_ref().and_then(|i| i.github_org.clone()),
        devices: devices(&st, &me),
        contacts: contacts(&st),
        invites_in: st.contacts.invites_in.iter().map(r).collect(),
        invites_out: st.contacts.invites_out.iter().map(r).collect(),
        blocked: st.contacts.blocked.iter().map(r).collect(),
        owners: st.owners.iter().map(r).collect(),
        orgs: orgs(&st),
        requests: RequestsDto {
            to_decide: st
                .to_decide
                .iter()
                .map(|r| RequestDto::new(r, &st.orgs))
                .collect(),
            mine: st
                .my_requests
                .iter()
                .map(|r| RequestDto::new(r, &st.orgs))
                .collect(),
        },
        away_minutes: st.away_minutes,
        busy_until_ms: busy_now(&st.busy).map(|b| b.0),
        busy_reason: busy_now(&st.busy).and_then(|b| b.1.clone()),
        dnd: st.busy_kept,
        managed: managed(&st, &cfg),
        keys: keys(&st),
        new_key,
    }
}

/// The account's devices; `me` is this one's key.
pub(super) fn devices(st: &State, me: &str) -> Vec<AccountDeviceDto> {
    st.devices
        .iter()
        .map(|d| AccountDeviceDto {
            key: d.key.clone(),
            short_id: short_id(&ids::device_id(d).unwrap_or_default()),
            name: d.name.clone(),
            platform: d.platform.clone(),
            online: d.online,
            asleep: d.asleep,
            last_seen_ms: d.last_seen_ms,
            is_me: d.key == me,
            pending: d.status == remotesync_coord::proto::DeviceStatus::Pending,
            role: d.role.as_str(),
        })
        .collect()
}

/// The account's collaborators.
fn contacts(st: &State) -> Vec<AccountContactDto> {
    st.contacts
        .accepted
        .iter()
        .map(|c| AccountContactDto {
            account_id: c.account.id,
            login: c.account.login.clone(),
            name: c.account.name.clone(),
            devices: c.devices.len(),
            online: c.devices.iter().filter(|d| d.online).count(),
            admin: c.admin,
            org: c.org.map(|id| {
                st.orgs
                    .iter()
                    .find(|o| o.id == id)
                    .map_or_else(|| "an organization".into(), |o| o.login.clone())
            }),
        })
        .collect()
}

/// The organizations the account belongs to.
pub(super) fn orgs(st: &State) -> Vec<OrgDto> {
    st.orgs
        .iter()
        .map(|o| OrgDto {
            id: o.id,
            login: o.login.clone(),
            admin: o.admin,
            inviter: o.inviter,
            invites: o.invites,
            settings: (&o.settings).into(),
            staff: o.staff.iter().map(MemberDto::from).collect(),
        })
        .collect()
}

/// The managed devices the account sees, with their capabilities, checked.
fn managed(st: &State, cfg: &Config) -> Vec<ManagedDto> {
    st.managed
        .iter()
        .flat_map(|c| c.devices.iter().map(move |d| (c, d)))
        .map(|(c, d)| ManagedDto {
            key: d.key.clone(),
            short_id: ids::device_id(d).map(|i| short_id(&i)).unwrap_or_default(),
            name: d.name.clone(),
            sponsor: c.account.login.clone(),
            sponsor_id: c.account.id,
            online: d.online,
            caps: d.caps.as_ref().and_then(|s| cfg.verify_caps(s, &d.key)),
        })
        .collect()
}

/// The account's enrollment keys.
fn keys(st: &State) -> Vec<KeyDto> {
    st.keys
        .iter()
        .map(|k| KeyDto {
            id: k.id.clone(),
            fingerprint: remotesync_coord::keys::fingerprint(&k.id),
            label: k.label.clone(),
            expires_ms: k.expires_ms,
            created_ms: k.created_ms,
            role: k.role.as_str(),
            caps: k.caps.clone(),
        })
        .collect()
}
