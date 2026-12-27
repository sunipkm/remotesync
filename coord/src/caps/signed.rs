//! Capabilities as the server signs them, and its word for a new key.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::Caps;

/// What the server signs, ahead of the body.
pub const CONTEXT: &[u8] = b"remotesync-caps-v1\0";

/// What the server's previous key signs to vouch for its new one.
pub const HANDOVER_CONTEXT: &[u8] = b"remotesync-caps-key-handover-v1\0";

/// The server's previous signing key vouching for its current one: a
/// device that kept the previous key follows it to the new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handover {
    /// The previous key (hex).
    pub prev: String,
    /// Hex Ed25519 signature by `prev` over [`HANDOVER_CONTEXT`] + the new
    /// key's 32 bytes.
    pub sig: String,
}

impl Handover {
    pub fn new(prev: [u8; 32], new: &[u8; 32], sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Handover {
        Handover {
            prev: remotesync_net::remote::hex(&prev),
            sig: remotesync_net::remote::hex(&sign(&[HANDOVER_CONTEXT, new].concat())),
        }
    }

    /// Whether `pinned` (the key a device kept) vouches for `new`.
    pub fn vouches(&self, pinned: &[u8; 32], new: &[u8; 32]) -> bool {
        if self.prev != remotesync_net::remote::hex(pinned) {
            return false;
        }
        let Some(sig) = crate::ids::parse_hex(&self.sig)
            .ok()
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
        else {
            return false;
        };
        remotesync_net::identity::verify(pinned, &[HANDOVER_CONTEXT, new].concat(), &sig)
    }
}

/// The key a device should hold after following `chain` (oldest first)
/// from `pinned` to the server's `current` key: `current` when it is
/// `pinned`, or when every handover from `pinned` onwards verifies, each
/// vouching for the next one's `prev` and the last for `current`.
/// `None` when nothing vouches for `current`.
pub fn follow(pinned: &[u8; 32], current: &[u8; 32], chain: &[Handover]) -> Option<[u8; 32]> {
    if pinned == current {
        return Some(*current);
    }
    let start = chain
        .iter()
        .position(|h| h.prev == remotesync_net::remote::hex(pinned))?;
    let mut held = *pinned;
    for (i, h) in chain.iter().enumerate().skip(start) {
        let next: [u8; 32] = match chain.get(i + 1) {
            Some(n) => crate::ids::parse_hex(&n.prev).ok()?.try_into().ok()?,
            None => *current,
        };
        if !h.vouches(&held, &next) {
            return None;
        }
        held = next;
    }
    (held == *current).then_some(held)
}

/// A device's capabilities as the server signed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    /// JSON of [`Body`], exactly as signed.
    pub body: String,
    /// Hex Ed25519 signature over [`CONTEXT`] + `body`.
    pub sig: String,
}

/// What the server signs: whose capabilities, which, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    /// The device's key (hex).
    pub device: String,
    /// The account it's on: its sponsor.
    #[serde(default)]
    pub account: u64,
    pub caps: Caps,
    /// When signed (Unix milliseconds): the newest wins.
    pub issued_ms: i64,
}

impl Signed {
    /// Signs `body` with `sign` (the server's key).
    pub fn new(body: &Body, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Signed {
        let body = serde_json::to_string(body).unwrap_or_default();
        let sig = sign(&[CONTEXT, body.as_bytes()].concat());
        Signed {
            body,
            sig: remotesync_net::remote::hex(&sig),
        }
    }

    /// The body, if the server whose key is `server_key` signed it.
    pub fn open(&self, server_key: &[u8; 32]) -> Result<Body> {
        let sig: [u8; 64] = crate::ids::parse_hex(&self.sig)?
            .try_into()
            .map_err(|_| anyhow!("bad signature length"))?;
        let msg = [CONTEXT, self.body.as_bytes()].concat();
        if !remotesync_net::identity::verify(server_key, &msg, &sig) {
            bail!("capabilities not signed by this server");
        }
        Ok(serde_json::from_str(&self.body)?)
    }

    /// The body, unchecked (for showing; never for deciding).
    pub fn peek(&self) -> Option<Body> {
        serde_json::from_str(&self.body).ok()
    }
}
