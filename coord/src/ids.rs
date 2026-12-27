//! Device identities as the server lists them.
//!
//! A device's ID is the BLAKE3 fingerprint of its certificate; its key (the
//! iroh endpoint ID) is the certificate's Ed25519 key. [`device_id`] checks
//! that the two belong together, so a listed device can't claim another's
//! ID. Connections then pin that certificate.

use anyhow::{Result, anyhow, bail};
use remotesync_net::identity;
use remotesync_net::remote::hex;

use crate::proto::DeviceInfo;

pub fn parse_hex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        bail!("odd-length hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            let digits = s.get(i..i + 2).unwrap_or_default();
            u8::from_str_radix(digits, 16).map_err(|e| anyhow!("bad hex: {e}"))
        })
        .collect()
}

/// Checks that a listed device's certificate really carries its key, and
/// returns its device ID.
pub fn device_id(d: &DeviceInfo) -> Result<String> {
    let cert = parse_hex(&d.cert)?;
    let key = identity::cert_public_key(&cert).ok_or_else(|| anyhow!("not an Ed25519 cert"))?;
    if hex(&key) != d.key {
        bail!("certificate does not match the device key");
    }
    Ok(identity::fingerprint(&cert.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::DeviceStatus;
    use remotesync_net::identity::Identity;

    #[test]
    fn device_id_checks_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(dir.path()).unwrap();
        let mut d = DeviceInfo {
            key: hex(&id.public_key()),
            cert: hex(&id.cert),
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
            role: Default::default(),
            caps: None,
            user: false,
            manager: None,
            access: None,
        };
        assert_eq!(device_id(&d).unwrap(), id.id);
        d.key = "00".repeat(32);
        assert!(device_id(&d).is_err());
    }
}
