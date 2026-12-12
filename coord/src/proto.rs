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

pub const PROTOCOL: u32 = 1;
/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 256 << 10;

/// What a device signs to prove it holds its key: this prefix, then the
/// server's nonce.
pub const HELLO_CONTEXT: &[u8] = b"remotesync-coord-hello-v1\0";

/// A GitHub account (by its numeric ID; logins can be renamed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: u64,
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceStatus {
    /// Only from older servers (devices used to wait for approval);
    /// current ones list every signed-in device as approved.
    Pending,
    Approved,
}

/// A device as the server lists it. Every device signed in to an account
/// belongs to it; [`crate::ids::device_id`] checks its ID against its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Ed25519 public key (hex): the iroh endpoint ID.
    pub key: String,
    /// The device certificate (hex DER). Its BLAKE3 is the device ID.
    pub cert: String,
    pub name: String,
    #[serde(default)]
    pub platform: String,
    pub status: DeviceStatus,
    #[serde(default)]
    pub online: bool,
    /// Where it can be reached, while online.
    #[serde(default)]
    pub addr: Option<PeerAddr>,
    /// Milliseconds since the epoch.
    #[serde(default)]
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub account: Account,
    /// Their approved devices.
    pub devices: Vec<DeviceInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contacts {
    pub accepted: Vec<Contact>,
    /// Invitations to this account, waiting for an answer.
    pub invites_in: Vec<Account>,
    /// Invitations this account sent.
    pub invites_out: Vec<Account>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol: u32,
    /// The relay devices should attach to.
    pub relay_url: Option<String>,
    /// UDP port of the relay's QUIC address discovery, if it runs one.
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    /// Sign-in is limited to members of this GitHub organisation.
    #[serde(default)]
    pub github_org: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        protocol: u32,
        /// Hex DER device certificate.
        cert: String,
        name: String,
        platform: String,
        /// Hex Ed25519 signature over [`HELLO_CONTEXT`] + nonce.
        proof: String,
        /// A session token from an earlier sign-in, if any.
        #[serde(default)]
        session: Option<String>,
        /// An enrollment key, for signing in without a browser (terminal
        /// clients). Used when there's no valid session.
        #[serde(default)]
        enroll_key: Option<String>,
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
    },
    RevokeKey {
        id: String,
    },
}

/// An enrollment key as listed (never the secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInfo {
    pub id: String,
    pub label: String,
    /// When it expires; 0 if it never does.
    pub expires_ms: i64,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMsg {
    /// Hex 32-byte nonce for the device to sign.
    Challenge {
        nonce: String,
        info: ServerInfo,
    },
    /// No valid session: the user should open `url` to sign in with GitHub.
    LoginRequired {
        url: String,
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
    /// The account's enrollment keys.
    Keys {
        keys: Vec<KeyInfo>,
    },
    /// A new enrollment key. `key` is shown once and can't be recovered.
    /// The key `id` was stored (the creating device has the key itself).
    KeyCreated {
        id: String,
    },
    /// Sign-in refused or session ended; don't retry until the user acts.
    Denied {
        reason: String,
    },
    /// A request failed.
    Error {
        message: String,
    },
}
