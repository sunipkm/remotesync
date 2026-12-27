//! Organizations: their settings, roles, members and invitations.

use serde::{Deserialize, Serialize};

use super::account::Account;
use super::is_false;

/// An organization on the server that this account belongs to (protocol
/// 1.6), by GitHub's ID for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Org {
    pub id: u64,
    pub login: String,
    /// This account is one of its Admins: a GitHub owner of it, appointed,
    /// or an Owner of the server. Admins change its settings and roles.
    #[serde(default, skip_serializing_if = "is_false")]
    pub admin: bool,
    /// This account is one of its Inviters: its invitations need no vetting.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inviter: bool,
    /// The server can invite members to it (it holds a token for it).
    #[serde(default, skip_serializing_if = "is_false")]
    pub invites: bool,
    #[serde(default)]
    pub settings: OrgSettings,
    /// To an Admin: its Admins and Inviters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staff: Vec<Member>,
}

/// A role in one organization (see [`Org`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrgRole {
    Admin,
    Inviter,
}

/// An invitation a member asked for, in an organization that vets them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteRequest {
    pub id: u64,
    pub org: u64,
    /// The member who asked.
    pub from: Account,
    /// A GitHub login, or an email address.
    pub invitee: String,
    pub created_ms: i64,
    pub state: RequestState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "s", rename_all = "snake_case")]
pub enum RequestState {
    Pending,
    /// Approved, and sent to GitHub.
    Sent {
        by: Account,
    },
    Declined {
        by: Account,
    },
    /// Approved, but GitHub refused it.
    Failed {
        by: Account,
        why: String,
    },
    /// Not decided within 30 days.
    Expired,
}

/// An organization's settings (protocol 1.6), changed by its owners and
/// enforced by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgSettings {
    /// Members message each other without an invitation.
    #[serde(default = "yes")]
    pub direct_messages: bool,
    /// A group of all the members.
    #[serde(default, skip_serializing_if = "is_false")]
    pub everyone_group: bool,
    /// Only Admins create groups (else any member).
    #[serde(default, skip_serializing_if = "is_false")]
    pub groups_by_admins: bool,
    /// Only Admins see the directory (else any member).
    #[serde(default, skip_serializing_if = "is_false")]
    pub directory_for_admins: bool,
    /// A member's invitation waits for an Admin's or Inviter's approval
    /// (else it is sent at once).
    #[serde(default = "yes")]
    pub vetted: bool,
}

impl Default for OrgSettings {
    fn default() -> Self {
        OrgSettings {
            direct_messages: true,
            everyone_group: false,
            groups_by_admins: false,
            directory_for_admins: false,
            vetted: true,
        }
    }
}

fn yes() -> bool {
    true
}

/// A member of an organization, as its directory lists them (protocol 1.6):
/// the account, never its devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub account: Account,
    /// One of the organization's Admins.
    #[serde(default, skip_serializing_if = "is_false")]
    pub admin: bool,
    /// One of its Inviters.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inviter: bool,
}
