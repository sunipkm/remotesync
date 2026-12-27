//! Messages between a device and the coordination server, over one
//! WebSocket (`/v1/ws`), as JSON text frames.
//!
//! The server speaks first with a [`ServerMsg::Challenge`]. The device
//! answers [`ClientMsg::Hello`], proving it holds its key by signing the
//! challenge, and either resumes a session or starts a GitHub sign-in whose
//! result arrives on the same socket. Everything after that is
//! asynchronous in both directions.

mod account;
mod device;
mod from_device;
mod from_server;
mod org;

use serde::{Deserialize, Serialize};

pub use crate::version::{Mismatch, Version, Window};
pub use account::{
    Account, BUSY_MAX_MS, BUSY_REASON_MAX, Contact, Contacts, KeyInfo, NAME_MAX, SERVICE_BASE,
};
pub use device::{Access, DeviceInfo, DeviceStatus, GUEST_PORTS_MAX, GUESTS_MAX, Guest, Role};
pub use from_device::{ClientMsg, LoginWith};
pub use from_server::{Certs, ServerMsg};
pub use org::{InviteRequest, Member, Org, OrgRole, OrgSettings, RequestState};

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

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[cfg(test)]
mod tests;
