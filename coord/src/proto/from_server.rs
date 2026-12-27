//! What the server says to a device.

use serde::{Deserialize, Serialize};

use super::account::{Account, Contact, Contacts, KeyInfo};
use super::device::DeviceInfo;
use super::org::{InviteRequest, Member, Org};
use super::{ServerInfo, is_false};
use crate::PeerAddr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMsg {
    /// Hex 32-byte nonce for the device to sign.
    Challenge {
        nonce: String,
        info: ServerInfo,
        /// Hex Ed25519 signature by `info.caps_key` over
        /// [`SERVER_PROOF_CONTEXT`](super::SERVER_PROOF_CONTEXT) + the connection's exported bytes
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
    /// Device `from`'s half of a punch (see [`ClientMsg::Punch`](super::ClientMsg::Punch)).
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
    /// The account's display name as set (see [`ClientMsg::SetName`](super::ClientMsg::SetName)), and
    /// its GitHub profile name: after `Welcome`, and whenever it changes
    /// (protocol 1.7).
    Name {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        github: Option<String>,
    },
    /// The account's Do not disturb (see [`ClientMsg::SetBusy`](super::ClientMsg::SetBusy)): after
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
    /// [`ClientMsg::Directory`](super::ClientMsg::Directory) with the same `id` (protocol 1.6): its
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
