//! Where a device can be reached, and its key: as exchanged through the
//! coordination server.

use std::net::{SocketAddr, SocketAddrV4};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use serde::{Deserialize, Serialize};

/// Where a device can be reached: its key (iroh endpoint ID), the relay
/// it's attached to, and its direct address candidates. Exchanged through
/// the coordination server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAddr {
    /// Ed25519 public key, hex.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct: Vec<SocketAddr>,
    /// The UDP port of its local path: with its private addresses among
    /// `direct`, where devices on its network reach it, mDNS or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
}

impl PeerAddr {
    /// Its IP addresses, in order: they change with its network, its ports
    /// more often.
    pub fn ips(&self) -> std::collections::BTreeSet<std::net::IpAddr> {
        self.direct.iter().map(SocketAddr::ip).collect()
    }

    pub fn key_bytes(&self) -> Result<[u8; 32]> {
        parse_key(&self.key)
    }

    pub(super) fn to_iroh(&self) -> Result<EndpointAddr> {
        let id = endpoint_id(&self.key_bytes()?)?;
        let mut addrs: Vec<TransportAddr> =
            self.direct.iter().map(|a| TransportAddr::Ip(*a)).collect();
        if let Some(r) = &self.relay {
            addrs.push(TransportAddr::Relay(
                RelayUrl::from_str(r).context("bad relay URL")?,
            ));
        }
        Ok(EndpointAddr::from_parts(id, addrs))
    }

    pub(super) fn from_iroh(a: &EndpointAddr) -> PeerAddr {
        let mut relay = None;
        let mut direct = Vec::new();
        for t in a.addrs.iter() {
            match t {
                TransportAddr::Relay(u) => relay = Some(u.to_string()),
                TransportAddr::Ip(s) => direct.push(*s),
                _ => {}
            }
        }
        PeerAddr {
            key: hex(a.id.as_bytes()),
            relay,
            direct,
            local_port: None,
        }
    }

    /// Its local paths: its private IPv4 addresses with the port of its
    /// local path, if it said which.
    pub(super) fn local_paths(&self) -> Vec<SocketAddrV4> {
        let Some(port) = self.local_port else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for a in &self.direct {
            if let SocketAddr::V4(v4) = a
                && crate::transport::is_local_ip(a.ip())
            {
                let at = SocketAddrV4::new(*v4.ip(), port);
                if !out.contains(&at) {
                    out.push(at);
                }
            }
        }
        out
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn parse_key(s: &str) -> Result<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        bail!("key must be 64 hex digits");
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        let digits = s.get(2 * i..2 * i + 2).unwrap_or_default();
        *o = u8::from_str_radix(digits, 16).context("key is not hexadecimal")?;
    }
    Ok(out)
}

pub(super) fn endpoint_id(key: &[u8; 32]) -> Result<EndpointId> {
    EndpointId::from_bytes(key).map_err(|e| anyhow!("bad key: {e}"))
}
