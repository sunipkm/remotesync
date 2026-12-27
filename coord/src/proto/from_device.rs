//! What a device says to the server.

use serde::{Deserialize, Serialize};

use super::device::{Guest, Role};
use super::org::{OrgRole, OrgSettings};
use super::{is_default, is_false};
use crate::PeerAddr;
use crate::version::Version;

/// A way to sign in other than the browser link.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginWith {
    /// GitHub's device flow: a code to enter at a GitHub page, on any
    /// device (`LoginCode`).
    Code,
    /// A GitHub token: the server asks GitHub whose it is.
    Token(String),
}

impl std::fmt::Debug for LoginWith {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoginWith::Code => f.write_str("Code"),
            LoginWith::Token(_) => f.write_str("Token(…)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        /// The newest protocol version the device speaks.
        protocol: Version,
        /// The oldest major it still speaks.
        protocol_min_major: u32,
        /// Hex DER device certificate.
        cert: String,
        name: String,
        platform: String,
        /// A headless device (protocol 1.2; see [`DeviceInfo::cli`](super::DeviceInfo::cli)).
        #[serde(default, skip_serializing_if = "is_false")]
        cli: bool,
        /// A host device (protocol 1.8; see [`DeviceInfo::host`](super::DeviceInfo::host)).
        #[serde(default, skip_serializing_if = "is_false")]
        host: bool,
        /// Asleep as it connects (a dark wake; protocol 1.2).
        #[serde(default, skip_serializing_if = "is_false")]
        asleep: bool,
        /// Away as it connects (protocol 1.2; see [`DeviceInfo::away`](super::DeviceInfo::away)).
        #[serde(default, skip_serializing_if = "is_false")]
        away: bool,
        /// Hex Ed25519 signature over [`HELLO_CONTEXT`](super::HELLO_CONTEXT) + nonce.
        proof: String,
        /// A session token from an earlier sign-in, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// An enrollment key, for signing in without a browser (terminal
        /// clients). Used when there's no valid session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enroll_key: Option<String>,
        /// How to sign in when there's no valid session and no enrollment
        /// key (protocol 1.2; servers before it send `LoginRequired`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login_with: Option<LoginWith>,
    },
    /// Where this device can be reached now (sent again when it changes).
    Presence {
        addr: PeerAddr,
    },
    /// Ask the server to introduce this device and `key` to each other.
    Connect {
        key: String,
    },
    Rename {
        key: String,
        name: String,
    },
    /// Remove a device from the account (this one included).
    Remove {
        key: String,
    },
    /// This device is going to sleep, or woke up (protocol 1.2): see
    /// [`DeviceInfo::asleep`](super::DeviceInfo::asleep).
    Sleeping {
        asleep: bool,
    },
    /// Its user stopped using it for the account's away time, or is back
    /// (protocol 1.2): see [`DeviceInfo::away`](super::DeviceInfo::away).
    Away {
        away: bool,
    },
    /// Sets the account's away time, in minutes (protocol 1.2).
    #[serde(rename = "away_time")]
    SetAwayMinutes {
        minutes: u32,
    },
    /// The account's display name, at most [`NAME_MAX`](super::NAME_MAX) characters, or
    /// none (`None`: its GitHub profile name is shown, or its login);
    /// others see it as [`Account::name`](super::Account::name) (protocol 1.7).
    #[serde(rename = "name")]
    SetName {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Do not disturb until then (Unix milliseconds, at most
    /// [`BUSY_MAX_MS`](super::BUSY_MAX_MS) ahead), or no longer (`None`); others see the
    /// account busy (protocol 1.2).
    #[serde(rename = "busy")]
    SetBusy {
        #[serde(rename = "until", default, skip_serializing_if = "Option::is_none")]
        until_ms: Option<i64>,
        /// Why, optionally (at most [`BUSY_REASON_MAX`](super::BUSY_REASON_MAX) characters).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Approve one of the account's pending devices (protocol 1.2).
    Approve {
        key: String,
    },
    /// Punch a direct path of our own to device `key` (see
    /// `remotesync_net::punch`): this side's half, for the server to hand
    /// over (protocol 1.2). The asker's offer starts it; the answer
    /// repeats its session.
    Punch {
        key: String,
        offer: remotesync_net::punch::Offer,
    },
    /// Invite a GitHub user (by login) to be a contact.
    Invite {
        login: String,
    },
    /// Answer an invitation from account `account`.
    Answer {
        account: u64,
        accept: bool,
    },
    RemoveContact {
        account: u64,
    },
    /// End any collaboration or invitation with `account`, and drop its
    /// invitations from now on.
    Block {
        account: u64,
    },
    Unblock {
        account: u64,
    },
    /// End this device's session.
    SignOut,
    /// Create an enrollment key (see `keys`): lets one device without a
    /// browser sign in to this account, within `hours` (0: until it's used
    /// or revoked). The device made the secret; the server gets only its
    /// hash. `label` is the key's name, unique among the account's keys.
    CreateKey {
        id: String,
        label: String,
        hours: u32,
        hash: String,
        #[serde(default, skip_serializing_if = "is_default")]
        role: Role,
        /// The capabilities of the device it signs in (protocol 1.2; else
        /// `role`'s).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caps: Option<crate::caps::Caps>,
    },
    RevokeKey {
        id: String,
    },
    /// An admin takes managed device `key` over (protocol 1.2): it moves
    /// to the admin's account, which becomes its sponsor.
    TakeOver {
        key: String,
    },
    /// Sets managed device `key`'s capabilities (protocol 1.2): from
    /// a device of its account (its sponsor), or an admin.
    SetCaps {
        key: String,
        caps: crate::caps::Caps,
    },
    /// The collaborators this user device lets in, all of them, each with
    /// what it reaches (protocol 1.5): sent after signing in and whenever
    /// the list changes. The server shows each collaborator the device,
    /// with its name and their part, and only their part.
    Guests {
        guests: Vec<Guest>,
    },
    /// Searches the directory of organization `org` (protocol 1.6): its
    /// members who have signed in to the server whose login or name holds
    /// `query` (any, if empty), page `page` (from 0). Answered with
    /// [`ServerMsg::Directory`](super::ServerMsg::Directory), with the same `id`.
    Directory {
        id: u64,
        org: u64,
        #[serde(default)]
        query: String,
        #[serde(default)]
        page: u32,
    },
    /// Changes the settings of organization `org` (protocol 1.6): from a
    /// user device of one of its owners.
    OrgSettings {
        org: u64,
        settings: OrgSettings,
    },
    /// Begins a conversation with `account`, a member of organization
    /// `org` as this account is, without an invitation (protocol 1.6): they
    /// become collaborators while they share an organization, if its
    /// settings let members message each other directly.
    Converse {
        account: u64,
        org: u64,
    },
    /// Gives `account` a role in organization `org`, or none (protocol
    /// 1.6): from a user device of one of its Admins.
    SetRole {
        org: u64,
        account: u64,
        #[serde(default)]
        role: Option<OrgRole>,
    },
    /// Invites `invitee` (a GitHub login or an email address) to
    /// organization `org` (protocol 1.6). Answered with `invited`.
    InviteMember {
        id: u64,
        org: u64,
        invitee: String,
    },
    /// Approves or declines an invitation request (protocol 1.6): from an
    /// Admin or Inviter of its organization.
    Decide {
        request: u64,
        approve: bool,
    },
    /// A message this side doesn't know (from a newer version): ignored.
    /// Keep it last; new messages go above it.
    #[serde(other)]
    Unknown,
}
