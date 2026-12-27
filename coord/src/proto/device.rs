//! Devices, as the server lists them.

use serde::{Deserialize, Serialize};

use super::{is_default, is_false, is_zero};
use crate::PeerAddr;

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
    /// connection already had it (see [`Certs`](super::Certs)).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cert: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    /// A headless device (`remotesync-cli`), not an app (protocol
    /// 1.2): what other devices may do there by default differs (see
    /// `core/src/tunnel/`).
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
    /// [`ClientMsg::Guests`](super::ClientMsg::Guests)). Set only in [`Contacts`](super::Contacts), for that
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

/// The most collaborators a device states in [`ClientMsg::Guests`](super::ClientMsg::Guests), and
/// the longest text of ports for one.
pub const GUESTS_MAX: usize = 256;
pub const GUEST_PORTS_MAX: usize = 1024;
