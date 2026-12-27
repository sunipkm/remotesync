//! Accounts, their collaborators, and their enrollment keys as listed.

use serde::{Deserialize, Serialize};

use super::device::{DeviceInfo, Role};
use super::{is_default, is_false};

/// An account: a GitHub account (by its numeric ID; logins can be
/// renamed), or a service account the server's administrator made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: u64,
    pub login: String,
    /// The name to show: the display name its user set (protocol 1.7),
    /// else its GitHub profile name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// One of the server's Owners, appointed by its administrator: whom
    /// its users can reach out to, an Admin of every organization, and
    /// never blocked. Named `admin` before protocol 1.6.
    #[serde(default, alias = "admin", skip_serializing_if = "is_false")]
    pub owner: bool,
    /// Busy until then (Unix milliseconds; protocol 1.2): its user asked
    /// not to be disturbed. Unset, or past, when not.
    #[serde(
        rename = "busy_until",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub busy_until_ms: Option<i64>,
    /// Why, if they said (protocol 1.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_reason: Option<String>,
}

/// The longest display name, in characters (protocol 1.7).
pub const NAME_MAX: usize = 64;

/// The longest one can be busy for at a time, and the longest reason.
pub const BUSY_MAX_MS: i64 = 24 * 3600 * 1000;
pub const BUSY_REASON_MAX: usize = 60;

/// Service accounts' IDs start here, far above GitHub's, and still below
/// 2^53 so JavaScript holds them exactly.
pub const SERVICE_BASE: u64 = 1 << 52;

impl Account {
    /// A service account: for machines (instruments, a NAS) that sign in
    /// only with enrollment keys the administrator makes, never GitHub.
    pub fn is_service(id: u64) -> bool {
        id >= SERVICE_BASE
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub account: Account,
    /// Their approved devices.
    pub devices: Vec<DeviceInfo>,
    /// Begun through this organization, without an invitation (protocol
    /// 1.6): it ends when the two no longer share an organization, unless
    /// either invites the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<u64>,
    /// An Admin of an organization both accounts belong to (protocol 1.6):
    /// shown with the Admin badge.
    #[serde(default, skip_serializing_if = "is_false")]
    pub admin: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contacts {
    pub accepted: Vec<Contact>,
    /// Invitations to this account, waiting for an answer.
    pub invites_in: Vec<Account>,
    /// Invitations this account sent.
    pub invites_out: Vec<Account>,
    /// Accounts this one blocked: their invitations are dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<Account>,
}

/// An enrollment key as listed (never the secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInfo {
    pub id: String,
    pub label: String,
    /// When it expires; 0 if it never does.
    pub expires_ms: i64,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "is_default")]
    pub role: Role,
    /// The capabilities it gives (protocol 1.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<crate::caps::Caps>,
    /// The manager (its key) that created it, if one did
    /// (protocol 1.4): the device it enrolls joins that device's fleet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager: Option<String>,
}
