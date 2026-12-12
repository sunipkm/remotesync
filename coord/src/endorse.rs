//! Device endorsements: how a device joins an account without the server
//! being able to add devices on its own.
//!
//! When an existing device approves a new one (after both users compared
//! the pairing code), it signs an [`Endorsement`]: "device `key` belongs to
//! account `account`, approved by `by` at `ts_ms`". The server stores and
//! forwards endorsements but can't forge them. Each device decides for
//! itself which of the listed devices to trust with [`trusted`]: those it
//! already trusts, plus any whose endorsement chain leads back to one.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use remotesync_net::identity;
use remotesync_net::remote::{hex, parse_key};
use serde::{Deserialize, Serialize};

use crate::proto::DeviceInfo;

const CONTEXT: &[u8] = b"remotesync-endorse-v1\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endorsement {
    pub account: u64,
    /// The approved device's key (hex).
    pub key: String,
    /// The approving device's key (hex).
    pub by: String,
    pub ts_ms: i64,
    /// Hex Ed25519 signature by `by`.
    pub sig: String,
}

fn message(account: u64, key: &[u8; 32], by: &[u8; 32], ts_ms: i64) -> Vec<u8> {
    let mut m = CONTEXT.to_vec();
    m.extend_from_slice(&account.to_be_bytes());
    m.extend_from_slice(key);
    m.extend_from_slice(by);
    m.extend_from_slice(&ts_ms.to_be_bytes());
    m
}

impl Endorsement {
    /// `signer` signs with the approving device's key.
    pub fn sign(
        account: u64,
        key: &[u8; 32],
        by: &[u8; 32],
        ts_ms: i64,
        signer: impl FnOnce(&[u8]) -> Result<[u8; 64]>,
    ) -> Result<Endorsement> {
        let sig = signer(&message(account, key, by, ts_ms))?;
        Ok(Endorsement {
            account,
            key: hex(key),
            by: hex(by),
            ts_ms,
            sig: hex(&sig),
        })
    }

    /// Checks the signature (not whether the signer is trusted).
    pub fn verify(&self) -> Result<()> {
        let key = parse_key(&self.key)?;
        let by = parse_key(&self.by)?;
        let sig = parse_sig(&self.sig)?;
        if !identity::verify(&by, &message(self.account, &key, &by, self.ts_ms), &sig) {
            bail!("bad endorsement signature");
        }
        Ok(())
    }
}

fn parse_sig(s: &str) -> Result<[u8; 64]> {
    if s.len() != 128 {
        bail!("signature must be 128 hex digits");
    }
    let (a, b) = s.split_at(64);
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&parse_key(a)?);
    out[32..].copy_from_slice(&parse_key(b)?);
    Ok(out)
}

pub fn parse_hex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        bail!("odd-length hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow!("bad hex: {e}")))
        .collect()
}

/// Checks that a listed device's certificate really carries its key, and
/// returns its device ID.
pub fn device_id(d: &DeviceInfo) -> Result<String> {
    let cert = parse_hex(&d.cert)?;
    let key = identity::cert_public_key(&cert).ok_or_else(|| anyhow!("not an Ed25519 cert"))?;
    if hex(&key) != d.key {
        bail!("certificate doesn't match the device key");
    }
    Ok(identity::fingerprint(&cert.into()))
}

/// The keys among `devices` (all of `account`) that a device trusting
/// `anchors` should trust: the anchors themselves, and every device with a
/// valid endorsement for this account from an already-trusted device,
/// repeated until nothing changes. Devices whose certificate doesn't match
/// their key are never trusted.
pub fn trusted(account: u64, devices: &[DeviceInfo], anchors: &HashSet<String>) -> HashSet<String> {
    let valid: Vec<&DeviceInfo> = devices.iter().filter(|d| device_id(d).is_ok()).collect();
    let mut out: HashSet<String> = valid
        .iter()
        .filter(|d| anchors.contains(&d.key))
        .map(|d| d.key.clone())
        .collect();
    loop {
        let before = out.len();
        for d in &valid {
            if out.contains(&d.key) {
                continue;
            }
            if let Some(e) = &d.endorsement
                && e.account == account
                && e.key == d.key
                && out.contains(&e.by)
                && e.verify().is_ok()
            {
                out.insert(d.key.clone());
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::DeviceStatus;
    use remotesync_net::identity::Identity;

    fn device(dir: &std::path::Path) -> (Identity, DeviceInfo) {
        let id = Identity::load_or_create(dir).unwrap();
        let info = DeviceInfo {
            key: hex(&id.public_key()),
            cert: hex(id.cert.as_ref()),
            name: "d".into(),
            platform: String::new(),
            status: DeviceStatus::Approved,
            endorsement: None,
            online: false,
            addr: None,
            last_seen_ms: 0,
        };
        (id, info)
    }

    fn endorse(by: &Identity, d: &mut DeviceInfo, account: u64) {
        let key = parse_key(&d.key).unwrap();
        d.endorsement =
            Some(Endorsement::sign(account, &key, &by.public_key(), 1, |m| by.sign(m)).unwrap());
    }

    #[test]
    fn chains_are_followed_and_forgeries_rejected() {
        let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
        let (a, da) = device(dirs[0].path());
        let (b, mut db) = device(dirs[1].path());
        let (_c, mut dc) = device(dirs[2].path());
        let (rogue, mut dr) = device(dirs[3].path());
        let (_x, mut dx) = device(dirs[4].path());
        endorse(&a, &mut db, 7); // a approved b
        endorse(&b, &mut dc, 7); // b approved c
        endorse(&rogue, &mut dr, 7); // self-made chain from an untrusted key
        endorse(&a, &mut dx, 8); // endorsement for another account
        let devices = vec![da.clone(), db.clone(), dc.clone(), dr.clone(), dx.clone()];

        let anchors: HashSet<String> = [da.key.clone()].into();
        let t = trusted(7, &devices, &anchors);
        assert!(t.contains(&da.key) && t.contains(&db.key) && t.contains(&dc.key));
        assert!(!t.contains(&dr.key));
        assert!(!t.contains(&dx.key));

        // A tampered signature breaks the chain from there on.
        let mut bad_b = db.clone();
        bad_b.endorsement.as_mut().unwrap().ts_ms = 2;
        let t = trusted(7, &[da.clone(), bad_b, dc.clone()], &anchors);
        assert_eq!(t, [da.key.clone()].into());

        // A certificate that doesn't carry the listed key is never trusted.
        let mut swapped = dc.clone();
        swapped.cert = da.cert.clone();
        assert!(device_id(&swapped).is_err());
        let _ = rogue;
    }
}
