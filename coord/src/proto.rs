//! Messages between a device and the coordination server, over one
//! WebSocket (`/v1/ws`), as JSON text frames.
//!
//! The server speaks first with a [`ServerMsg::Challenge`]. The device
//! answers [`ClientMsg::Hello`], proving it holds its key by signing the
//! challenge, and either resumes a session or starts a GitHub sign-in whose
//! result arrives on the same socket. Everything after that is
//! asynchronous in both directions.

use serde::{Deserialize, Serialize};

use crate::PeerAddr;
pub use crate::version::{Mismatch, Version, Window};

/// The device-to-server protocol this build speaks, independent of the
/// app's and the server's release versions (see [`crate::version`] and
/// docs/PROTOCOL.md): the newest version, and the oldest major still spoken.
pub const PROTOCOL: Window = Window {
    current: Version::new(1, 8),
    min_major: 1,
};
/// The away time an account starts with, in minutes, and the longest.
pub const AWAY_MINUTES: u32 = 5;
pub const AWAY_MINUTES_MAX: u32 = 240;
/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 256 << 10;

/// What a device signs to prove it holds its key: this prefix, then the
/// server's nonce.
pub const HELLO_CONTEXT: &[u8] = b"remotesync-coord-hello-v1\0";

/// What the server signs with its capability signing key to prove it is
/// the server a device pinned (protocol 1.3): this prefix, then
/// [`SERVER_PROOF_LEN`] bytes exported from the TLS connection with
/// [`SERVER_PROOF_LABEL`] (RFC 8446, section 7.5), so a proof holds for
/// one connection only.
pub const SERVER_PROOF_CONTEXT: &[u8] = b"remotesync-coord-server-v1\0";
/// The TLS exporter label for [`SERVER_PROOF_CONTEXT`].
pub const SERVER_PROOF_LABEL: &[u8] = b"EXPORTER-remotesync-server-identity";
/// How many bytes are exported for the proof.
pub const SERVER_PROOF_LEN: usize = 32;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceStatus {
    /// Signed in with a GitHub code or token (protocol 1.2): waits until
    /// one of the account's approved devices approves it. Not one of the
    /// account's devices until then. Devices that signed in through the
    /// browser or with an enrollment key are approved at once.
    Pending,
    Approved,
}

/// What a device may do with files, fixed by the enrollment key that
/// signed it in. Each device keeps to its own role, and its peers hold
/// it to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sends and receives (every device signed in through a browser).
    #[default]
    Both,
    /// Only sends: offers and pushes files; takes none in, and its
    /// shares can't be written to. An instrument.
    Sender,
    /// Only receives: takes files in; offers none, and its shares can't
    /// be browsed or read. A data store.
    Receiver,
}

impl Role {
    /// It may give files out (offer, push, serve its shares).
    pub fn sends(self) -> bool {
        self != Role::Receiver
    }

    /// It may take files in (accept offers and pushes).
    pub fn receives(self) -> bool {
        self != Role::Sender
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Both => "both",
            Role::Sender => "sender",
            Role::Receiver => "receiver",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "both" => Ok(Role::Both),
            "sender" | "send" => Ok(Role::Sender),
            "receiver" | "receive" => Ok(Role::Receiver),
            other => Err(format!("no role “{other}” (sender, receiver or both)")),
        }
    }
}

/// A device as the server lists it. Every device signed in to an account
/// belongs to it; [`crate::ids::device_id`] checks its ID against its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Ed25519 public key (hex): the iroh endpoint ID.
    pub key: String,
    /// The device certificate (hex DER). Its BLAKE3 is the device ID.
    /// Sent once per connection to devices that speak 1.2: empty when the
    /// connection already had it (see [`Certs`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cert: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    /// A headless device (`remotesync-cli`), not an app (protocol
    /// 1.2): what other devices may do there by default differs (see
    /// `tunnel.rs`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cli: bool,
    /// A host device (protocol 1.8): a managed device whose screen others
    /// view and control through remote desktop, with no app on it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host: bool,
    /// Asleep (protocol 1.2): connected to the server now and then (macOS's
    /// dark wakes), but not reachable. `online` is false then.
    #[serde(default, skip_serializing_if = "is_false")]
    pub asleep: bool,
    /// Online, but its user hasn't used it for the account's away time
    /// (protocol 1.2). Never set for devices that don't say (older apps,
    /// headless devices).
    #[serde(default, skip_serializing_if = "is_false")]
    pub away: bool,
    pub status: DeviceStatus,
    #[serde(default, skip_serializing_if = "is_false")]
    pub online: bool,
    /// Where it can be reached, while online.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<PeerAddr>,
    /// Milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_seen_ms: i64,
    #[serde(default, skip_serializing_if = "is_default")]
    pub role: Role,
    /// A managed device's capabilities, signed by the server
    /// (protocol 1.2; see [`crate::caps`]). `role` is derived from them.
    /// A device that has them is a managed device (an instrument).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<crate::caps::Signed>,
    /// Signed in as its account's person, through GitHub (protocol 1.2):
    /// one of their own devices, which can be a sponsor. Never one signed
    /// in with an enrollment key. Set by the server, not by the device.
    #[serde(default, skip_serializing_if = "is_false")]
    pub user: bool,
    /// The manager (its key) whose fleet this device is in: it
    /// was enrolled with a key that device created (protocol 1.4; see
    /// [`crate::caps::Caps::manage`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager: Option<String>,
    /// What this user device lets the collaborator who receives the list
    /// do there, as the device states it (protocol 1.5; see
    /// [`ClientMsg::Guests`]). Set only in [`Contacts`], for that
    /// collaborator's part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
}

/// What a user device lets one collaborator reach there (protocol 1.5).
/// The device keeps and enforces it; the server only shows it to that
/// collaborator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    /// Its SSH server.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ssh: bool,
    /// Other ports, as text (`5432, 8000-8100`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ports: String,
}

/// One collaborator a user device lets in (protocol 1.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guest {
    pub account: u64,
    #[serde(flatten)]
    pub access: Access,
}

/// The most collaborators a device states in [`ClientMsg::Guests`], and
/// the longest text of ports for one.
pub const GUESTS_MAX: usize = 256;
pub const GUEST_PORTS_MAX: usize = 1024;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// The newest protocol version the server speaks.
    pub protocol: Version,
    /// The oldest major it still speaks.
    pub protocol_min_major: u32,
    /// The relay devices should attach to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// UDP port of the relay's QUIC address discovery, if it runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_quic_port: Option<u16>,
    /// UDP ports of the server's address responder, for punching paths of
    /// our own (see `remotesync_net::punch`; protocol 1.2): two, so a
    /// device can tell whether its router changes ports per destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub punch_ports: Vec<u16>,
    /// Sign-in is limited to members of this GitHub organisation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_org: Option<String>,
    /// The key the server signs capabilities with (hex Ed25519; protocol
    /// 1.2; see [`crate::caps`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps_key: Option<String>,
    /// The previous key vouching for `caps_key`, after the server's
    /// administrator changed it (protocol 1.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps_handover: Option<crate::caps::Handover>,
    /// Every handover, oldest first, so a device that missed several
    /// changes follows them all (protocol 1.3; see
    /// [`crate::caps::follow`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps_handovers: Vec<crate::caps::Handover>,
    /// The server's release version (since 1.1; empty from older servers).
    #[serde(default)]
    pub version: String,
    /// The commit the server was built from (since 1.1).
    #[serde(default)]
    pub commit: String,
}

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
        /// A headless device (protocol 1.2; see [`DeviceInfo::cli`]).
        #[serde(default, skip_serializing_if = "is_false")]
        cli: bool,
        /// A host device (protocol 1.8; see [`DeviceInfo::host`]).
        #[serde(default, skip_serializing_if = "is_false")]
        host: bool,
        /// Asleep as it connects (a dark wake; protocol 1.2).
        #[serde(default, skip_serializing_if = "is_false")]
        asleep: bool,
        /// Away as it connects (protocol 1.2; see [`DeviceInfo::away`]).
        #[serde(default, skip_serializing_if = "is_false")]
        away: bool,
        /// Hex Ed25519 signature over [`HELLO_CONTEXT`] + nonce.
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
    /// [`DeviceInfo::asleep`].
    Sleeping {
        asleep: bool,
    },
    /// Its user stopped using it for the account's away time, or is back
    /// (protocol 1.2): see [`DeviceInfo::away`].
    Away {
        away: bool,
    },
    /// Sets the account's away time, in minutes (protocol 1.2).
    #[serde(rename = "away_time")]
    SetAwayMinutes {
        minutes: u32,
    },
    /// The account's display name, at most [`NAME_MAX`] characters, or
    /// none (`None`: its GitHub profile name is shown, or its login);
    /// others see it as [`Account::name`] (protocol 1.7).
    #[serde(rename = "name")]
    SetName {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Do not disturb until then (Unix milliseconds, at most
    /// [`BUSY_MAX_MS`] ahead), or no longer (`None`); others see the
    /// account busy (protocol 1.2).
    #[serde(rename = "busy")]
    SetBusy {
        #[serde(rename = "until", default, skip_serializing_if = "Option::is_none")]
        until_ms: Option<i64>,
        /// Why, optionally (at most [`BUSY_REASON_MAX`] characters).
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
    /// [`ServerMsg::Directory`], with the same `id`.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMsg {
    /// Hex 32-byte nonce for the device to sign.
    Challenge {
        nonce: String,
        info: ServerInfo,
        /// Hex Ed25519 signature by `info.caps_key` over
        /// [`SERVER_PROOF_CONTEXT`] + the connection's exported bytes
        /// (protocol 1.3; only over TLS).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_proof: Option<String>,
    },
    /// No valid session: the user should open `url` to sign in with GitHub.
    LoginRequired {
        url: String,
    },
    /// The device asked for a code (`LoginWith::Code`): the user enters
    /// `code` at `url` (GitHub's page), on any device.
    LoginCode {
        url: String,
        code: String,
    },
    /// Sign-in finished: keep `session` for next time.
    LoggedIn {
        session: String,
    },
    /// Signed in: who this is. The session token also admits the device
    /// to the relay.
    Welcome {
        account: Account,
        me: DeviceInfo,
        info: ServerInfo,
    },
    /// The account's devices (all of them, this one included).
    Devices {
        devices: Vec<DeviceInfo>,
    },
    Contacts {
        contacts: Contacts,
    },
    /// Connect to this device now (the other side got the same message).
    Introduce {
        addr: PeerAddr,
        /// Same account (`true`) or a contact's device.
        own: bool,
    },
    /// Device `from`'s half of a punch (see [`ClientMsg::Punch`]).
    Punch {
        from: String,
        offer: remotesync_net::punch::Offer,
    },
    /// The account's enrollment keys.
    Keys {
        keys: Vec<KeyInfo>,
    },
    /// A new enrollment key. `key` is shown once and can't be recovered.
    /// The key `id` was stored (the creating device has the key itself).
    KeyCreated {
        id: String,
    },
    /// The account's away time, in minutes (protocol 1.2): after
    /// `Welcome`, and whenever it changes.
    #[serde(rename = "away_time")]
    AwayMinutes {
        minutes: u32,
    },
    /// The account's display name as set (see [`ClientMsg::SetName`]), and
    /// its GitHub profile name: after `Welcome`, and whenever it changes
    /// (protocol 1.7).
    Name {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        github: Option<String>,
    },
    /// The account's Do not disturb (see [`ClientMsg::SetBusy`]): after
    /// `Welcome`, and whenever it changes (protocol 1.2).
    Busy {
        #[serde(rename = "until", default, skip_serializing_if = "Option::is_none")]
        until_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The accounts tagged as the server's owners (after `Welcome`, and
    /// whenever that changes).
    #[serde(alias = "admins")]
    Owners {
        #[serde(alias = "admins")]
        owners: Vec<Account>,
    },
    /// The organizations this account belongs to, with their settings
    /// (protocol 1.6): after `Welcome`, and whenever they change.
    Orgs {
        orgs: Vec<Org>,
    },
    /// A page of an organization's directory, answering
    /// [`ClientMsg::Directory`] with the same `id` (protocol 1.6): its
    /// members, by login, and whether more follow; or why not.
    Directory {
        id: u64,
        #[serde(default)]
        members: Vec<Member>,
        #[serde(default, skip_serializing_if = "is_false")]
        more: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `invite_member` (protocol 1.6): sent to GitHub, or
    /// (`pending`) waiting for vetting, or refused (`error`).
    Invited {
        id: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        pending: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Invitation requests (protocol 1.6): those this account may decide
    /// (pending only), and those it asked for (the last 30 days). After
    /// `Welcome`, and whenever they change.
    Requests {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to_decide: Vec<InviteRequest>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mine: Vec<InviteRequest>,
    },
    /// To an admin's user devices: every managed device on the server
    /// (with capabilities), by account, its capabilities whole (protocol
    /// 1.2). After `Welcome`, and whenever they change.
    Managed {
        accounts: Vec<Contact>,
    },
    /// Sign-in refused or session ended; don't retry until the user acts.
    Denied {
        reason: String,
    },
    /// A request failed.
    Error {
        message: String,
    },
    /// A message this side doesn't know (from a newer version): ignored.
    /// Keep it last; new messages go above it.
    #[serde(other)]
    Unknown,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl ServerMsg {
    /// The devices this message lists.
    fn devices_mut(&mut self) -> Vec<&mut DeviceInfo> {
        match self {
            ServerMsg::Welcome { me, .. } => vec![me],
            ServerMsg::Devices { devices } => devices.iter_mut().collect(),
            ServerMsg::Contacts { contacts } => contacts
                .accepted
                .iter_mut()
                .flat_map(|c| c.devices.iter_mut())
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Device certificates on one connection (protocol 1.2): the server sends
/// each one once and leaves it out of later lists; the device fills it
/// back in from the ones it was sent. Keyed by device key.
#[derive(Debug, Default)]
pub struct Certs(std::collections::HashMap<String, String>);

impl Certs {
    /// Server side: leaves out the certificates this connection already has.
    pub fn strip(&mut self, msg: &mut ServerMsg) {
        for d in msg.devices_mut() {
            if self.0.get(&d.key) == Some(&d.cert) {
                d.cert.clear();
            } else {
                self.0.insert(d.key.clone(), d.cert.clone());
            }
        }
    }

    /// Device side: puts the left-out certificates back.
    pub fn fill(&mut self, msg: &mut ServerMsg) {
        for d in msg.devices_mut() {
            if d.cert.is_empty() {
                if let Some(c) = self.0.get(&d.key) {
                    d.cert = c.clone();
                }
            } else {
                self.0.insert(d.key.clone(), d.cert.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(key: &str, cert: &str) -> DeviceInfo {
        DeviceInfo {
            key: key.into(),
            cert: cert.into(),
            name: "a".into(),
            platform: String::new(),
            cli: false,
            host: false,
            asleep: false,
            away: false,
            status: DeviceStatus::Approved,
            online: false,
            addr: None,
            last_seen_ms: 0,
            role: Role::Both,
            caps: None,
            user: false,
            manager: None,
            access: None,
        }
    }

    /// Fields at their default are left out, and read back the same.
    #[test]
    fn defaults_are_left_out() {
        let d = device("k", "c");
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(
            json,
            r#"{"key":"k","cert":"c","name":"a","status":"approved"}"#
        );
        assert_eq!(serde_json::from_str::<DeviceInfo>(&json).unwrap(), d);
    }

    /// Each certificate crosses a connection once, and comes back whole.
    #[test]
    fn certificates_are_sent_once() {
        let list = |certs: &[(&str, &str)]| ServerMsg::Devices {
            devices: certs.iter().map(|(k, c)| device(k, c)).collect(),
        };
        let (mut server, mut device) = (Certs::default(), Certs::default());
        let mut round = |sent: ServerMsg| {
            let mut m = sent.clone();
            server.strip(&mut m);
            let wire = serde_json::to_string(&m).unwrap();
            let mut got: ServerMsg = serde_json::from_str(&wire).unwrap();
            device.fill(&mut got);
            assert_eq!(got, sent);
            wire
        };
        assert!(round(list(&[("a", "ca")])).contains("ca"));
        let wire = round(list(&[("a", "ca"), ("b", "cb")]));
        assert!(!wire.contains("ca") && wire.contains("cb"), "{wire}");
        // A changed certificate is sent again.
        assert!(round(list(&[("a", "ca2")])).contains("ca2"));
    }

    /// A minor version adds message kinds and optional fields: an older
    /// side must still read what it knows, and skip the rest.
    #[test]
    fn newer_messages_and_fields_are_tolerated() {
        let m: ServerMsg = serde_json::from_str(r#"{"t":"something_new","x":1}"#).unwrap();
        assert_eq!(m, ServerMsg::Unknown);
        let m: ClientMsg = serde_json::from_str(r#"{"t":"something_new"}"#).unwrap();
        assert_eq!(m, ClientMsg::Unknown);
        let m: ServerMsg =
            serde_json::from_str(r#"{"t":"key_created","id":"0a0b0c0d","added_later":true}"#)
                .unwrap();
        assert_eq!(
            m,
            ServerMsg::KeyCreated {
                id: "0a0b0c0d".into()
            }
        );
        let info: ServerInfo =
            serde_json::from_str(r#"{"protocol":"1.5","protocol_min_major":1,"relay_url":null}"#)
                .unwrap();
        assert_eq!(info.protocol, Version::new(1, 5));
        assert_eq!(
            PROTOCOL.agree(Window {
                current: info.protocol,
                min_major: 1
            }),
            Ok(Version::new(1, 5))
        );
    }
}
