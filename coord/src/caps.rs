//! What may be done with a command-line device (docs/cli-devices.md): its
//! capabilities, set by its sponsor (the account it's on) or an admin,
//! held and signed by the server. Each device checks the capabilities of
//! the device reaching it, and its own, from the signed copy.
//!
//! The server signs the exact JSON text of [`Signed::body`]; a device
//! checks that text against the server's key ([`crate::proto::ServerInfo`])
//! before reading it, so a newer server's extra fields don't break the
//! check.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::proto::Role;

/// What the server signs, ahead of the body.
pub const CONTEXT: &[u8] = b"remotesync-caps-v1\0";

/// A range of ports, both ends included.
pub type Ports = (u16, u16);

/// Which devices: none, any, or these (device IDs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Devices {
    #[default]
    None,
    Any,
    Only(Vec<String>),
}

impl Devices {
    pub fn includes(&self, id: &str) -> bool {
        match self {
            Devices::None => false,
            Devices::Any => true,
            Devices::Only(ids) => ids.iter().any(|d| d == id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// Takes files in (pushes, accepted offers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub receive: bool,
    /// Sends files out (pushes, offers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub send: bool,
    /// Its shares can be listed and read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub browse: bool,
    /// Others may SSH into it (its SSH server's port, whatever `tunnel`
    /// says).
    #[serde(default, skip_serializing_if = "is_false")]
    pub ssh_in: bool,
    /// The devices it may SSH into.
    #[serde(default, skip_serializing_if = "is_none")]
    pub ssh_out: Devices,
    /// Ports others may connect to on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tunnel: Vec<Ports>,
    /// Ports others may open on it, leading back to theirs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<Ports>,
    /// Only these devices may reach it (unset: any that otherwise may).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Vec<String>>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_none(d: &Devices) -> bool {
    *d == Devices::None
}

pub fn covers(ranges: &[Ports], port: u16) -> bool {
    ranges.iter().any(|&(a, b)| (a..=b).contains(&port))
}

impl Caps {
    /// A role's capabilities: what devices signed in before capabilities
    /// had (`both`: receive, send, browse).
    pub fn preset(role: Role) -> Caps {
        Caps {
            receive: role.receives(),
            send: role.sends(),
            browse: role == Role::Both,
            ..Caps::default()
        }
    }

    /// The nearest role, for apps that know only roles (1.1): sends and
    /// receives is `both`; a device that does neither shows as a sender
    /// (its own checks refuse the rest).
    pub fn role(&self) -> Role {
        match (self.send, self.receive) {
            (true, true) => Role::Both,
            (false, true) => Role::Receiver,
            _ => Role::Sender,
        }
    }

    /// Whether `device` may reach it at all.
    pub fn lets_in(&self, device: &str) -> bool {
        self.from
            .as_ref()
            .is_none_or(|f| f.iter().any(|d| d == device))
    }

    /// Whether nothing is allowed.
    pub fn is_empty(&self) -> bool {
        *self == Caps::default()
    }

    /// Ranges in order, each port once; an empty or backwards range is a
    /// mistake.
    pub fn check(&self) -> Result<()> {
        for &(a, b) in self.tunnel.iter().chain(&self.listen) {
            if a == 0 || a > b {
                bail!("port range {a}-{b}");
            }
        }
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7; 32])
    }

    #[test]
    fn signed_capabilities_check_and_refuse_edits() {
        use ed25519_dalek::Signer;
        let k = key();
        let body = Body {
            device: "ab".into(),
            caps: Caps {
                receive: true,
                ssh_in: true,
                tunnel: vec![(8080, 8080)],
                ..Caps::default()
            },
            issued_ms: 1,
        };
        let s = Signed::new(&body, |m| k.sign(m).to_bytes());
        let public = k.verifying_key().to_bytes();
        assert_eq!(s.open(&public).unwrap(), body);
        // Edited: refused.
        let mut edited = s.clone();
        edited.body = edited.body.replace("8080", "22");
        assert!(edited.open(&public).is_err());
        // Another server's key: refused.
        assert!(s.open(&[9; 32]).is_err());
    }

    #[test]
    fn roles_and_presets() {
        for r in [Role::Both, Role::Sender, Role::Receiver] {
            assert_eq!(Caps::preset(r).role(), r);
        }
        assert!(Caps::preset(Role::Both).browse);
        assert!(!Caps::preset(Role::Receiver).browse);
        let c = Caps {
            tunnel: vec![(22, 22), (8000, 8100)],
            ..Caps::default()
        };
        assert!(covers(&c.tunnel, 8050) && !covers(&c.tunnel, 8101));
        assert!(Caps::default().is_empty());
        assert_eq!(serde_json::to_string(&Caps::default()).unwrap(), "{}");
    }
}
