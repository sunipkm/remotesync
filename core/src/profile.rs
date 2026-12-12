//! Moving a device identity between installs (e.g. the two OSes of a
//! dual-boot PC), so both appear to other devices as the same paired
//! device.
//!
//! The export holds the private key, so it is always encrypted with a
//! passphrase: Argon2id derives the key, XChaCha20-Poly1305 encrypts and
//! authenticates. File layout:
//!
//! ```text
//! "RMTSYNC-ID\0\0"  format:u8  m_cost:u32le  t_cost:u32le  p_cost:u32le
//! salt[16]  nonce[24]  ciphertext (JSON Profile + 16-byte tag)
//! ```
//!
//! Everything before the ciphertext is authenticated as associated data,
//! so the KDF parameters can't be tampered with.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Peer};
use crate::identity;

/// File extension for exports.
pub const EXTENSION: &str = "remotesync-identity";
pub const MIN_PASSPHRASE: usize = 8;

const MAGIC: &[u8; 12] = b"RMTSYNC-ID\0\0";
const FORMAT: u8 = 1;
const HEADER: usize = MAGIC.len() + 1 + 12 + 16 + 24;

/// Argon2id cost for new exports: 64 MiB, 3 passes (~0.2–0.5 s).
const M_COST: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;
/// Upper bounds accepted when importing, so a crafted file can't make the
/// app allocate gigabytes or spin for minutes.
const MAX_M_COST: u32 = 1024 * 1024;
const MAX_T_COST: u32 = 16;
const MAX_P_COST: u32 = 16;

/// What an export carries: the identity plus the paired devices, so the
/// importing install trusts the same devices that trust this identity.
/// Paths (shares, download folder) are left out: they're per-OS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub cert: String,
    pub key: String,
    #[serde(default)]
    pub peers: Vec<Peer>,
}

impl Profile {
    /// This install's current identity and pairings.
    pub fn current(home: &Path, cfg: &Config) -> Result<Profile> {
        let (cert, key) = identity::read_pem(home)?;
        Ok(Profile {
            name: cfg.name.clone(),
            cert,
            key,
            peers: cfg.peers.clone(),
        })
    }

    /// The device ID this profile carries (validating it).
    pub fn id(&self) -> Result<String> {
        identity::validate(&self.cert, &self.key)
    }
}

pub fn check_passphrase(passphrase: &str) -> Result<()> {
    ensure!(
        passphrase.chars().count() >= MIN_PASSPHRASE,
        "The passphrase must be at least {MIN_PASSPHRASE} characters"
    );
    Ok(())
}

fn derive(passphrase: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Result<[u8; 32]> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("bad KDF parameters: {e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("deriving key: {e}"))?;
    Ok(key)
}

/// Encrypts `profile` with `passphrase`.
pub fn seal(profile: &Profile, passphrase: &str) -> Result<Vec<u8>> {
    check_passphrase(passphrase)?;
    profile.id()?;
    let salt: [u8; 16] = rand::random();
    let nonce: [u8; 24] = rand::random();
    let mut out = Vec::with_capacity(HEADER + 4096);
    out.extend_from_slice(MAGIC);
    out.push(FORMAT);
    for v in [M_COST, T_COST, P_COST] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);

    let key = derive(passphrase, &salt, M_COST, T_COST, P_COST)?;
    let plain = serde_json::to_vec(profile)?;
    let sealed = XChaCha20Poly1305::new(&key.into())
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &plain,
                aad: &out,
            },
        )
        .map_err(|_| anyhow!("encryption failed"))?;
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Decrypts an export. Fails with a plain message for the two cases users
/// hit: not an identity file, and a wrong passphrase.
pub fn open(bytes: &[u8], passphrase: &str) -> Result<Profile> {
    ensure!(
        bytes.len() > HEADER && bytes.starts_with(MAGIC),
        "This isn't a RemoteSync identity file"
    );
    let format = bytes[MAGIC.len()];
    ensure!(
        format == FORMAT,
        "This identity file needs a newer version of RemoteSync"
    );
    let num = |i: usize| {
        let at = MAGIC.len() + 1 + 4 * i;
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    };
    let (m, t, p) = (num(0), num(1), num(2));
    ensure!(
        m <= MAX_M_COST && t <= MAX_T_COST && p <= MAX_P_COST,
        "This identity file is damaged"
    );
    let salt = &bytes[MAGIC.len() + 13..MAGIC.len() + 29];
    let nonce = &bytes[MAGIC.len() + 29..HEADER];
    let key = derive(passphrase, salt, m, t, p)?;
    let plain = XChaCha20Poly1305::new(&key.into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: &bytes[HEADER..],
                aad: &bytes[..HEADER],
            },
        )
        .map_err(|_| anyhow!("Wrong passphrase, or the file is damaged"))?;
    let profile: Profile =
        serde_json::from_slice(&plain).context("This identity file is damaged")?;
    profile.id()?;
    Ok(profile)
}

pub fn export_to(path: &Path, profile: &Profile, passphrase: &str) -> Result<()> {
    let bytes = seal(profile, passphrase)?;
    let tmp = path.with_extension("tmp");
    // Encrypted, but still nobody else's business.
    identity::write_private(&tmp, &bytes).with_context(|| format!("writing {}", path.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn read_from(path: &Path, passphrase: &str) -> Result<Profile> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    open(&bytes, passphrase)
}

#[derive(Debug, Clone)]
pub struct Imported {
    pub id: String,
    pub previous_id: String,
    pub name: String,
    /// Paired devices that weren't paired here before.
    pub peers_added: usize,
}

/// Makes `profile` this install's identity: installs the key (backing up
/// the old one), takes its device name, and merges its paired devices
/// into `cfg`, which is saved. Takes effect on the next start.
pub fn apply(home: &Path, cfg: &mut Config, profile: &Profile) -> Result<Imported> {
    let previous_id = identity::read_pem(home)
        .ok()
        .and_then(|(c, k)| identity::validate(&c, &k).ok())
        .unwrap_or_default();
    let id = profile.id()?;
    if id == previous_id {
        bail!("This device already uses that identity");
    }

    let mut next = cfg.clone();
    if !profile.name.trim().is_empty() {
        next.name = profile.name.clone();
    }
    let mut peers_added = 0;
    for peer in &profile.peers {
        if peer.id == id {
            continue;
        }
        match next.peers.iter_mut().find(|p| p.id == peer.id) {
            Some(existing) => {
                if existing.manual_addr.is_none() {
                    existing.manual_addr = peer.manual_addr.clone();
                }
                for a in &peer.last_addrs {
                    if !existing.last_addrs.contains(a) {
                        existing.last_addrs.push(*a);
                    }
                }
            }
            None => {
                next.peers.push(peer.clone());
                peers_added += 1;
            }
        }
    }
    // Being paired with yourself makes no sense (it happens if the two
    // installs had paired with each other).
    next.peers.retain(|p| p.id != id);

    identity::install(home, &profile.cert, &profile.key)?;
    next.save(home)?;
    *cfg = next;
    Ok(Imported {
        id,
        previous_id,
        name: cfg.name.clone(),
        peers_added,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str) -> Peer {
        Peer {
            id: id.into(),
            name: name.into(),
            relation: Default::default(),
            manual_addr: None,
            last_addrs: Vec::new(),
            updated_ms: 0,
            ..Default::default()
        }
    }

    #[test]
    fn roundtrip_and_wrong_passphrase() {
        let a = tempfile::tempdir().unwrap();
        identity::Identity::load_or_create(a.path()).unwrap();
        let cfg = Config {
            name: "linux-side".into(),
            peers: vec![peer(&"b".repeat(64), "bravo")],
            ..Default::default()
        };
        let profile = Profile::current(a.path(), &cfg).unwrap();

        let bytes = seal(&profile, "correct horse").unwrap();
        assert!(open(&bytes, "wrong horse").is_err());
        let back = open(&bytes, "correct horse").unwrap();
        assert_eq!(back.id().unwrap(), profile.id().unwrap());
        assert_eq!(back.peers, cfg.peers);

        // Tampering with the header (KDF parameters) is detected.
        let mut bad = bytes.clone();
        bad[MAGIC.len() + 5] ^= 1;
        assert!(open(&bad, "correct horse").is_err());
        assert!(open(b"not an identity file at all, clearly", "x").is_err());
        assert!(seal(&profile, "short").is_err());
    }

    #[test]
    fn apply_replaces_identity_and_merges_peers() {
        let src = tempfile::tempdir().unwrap();
        let src_id = identity::Identity::load_or_create(src.path()).unwrap().id;
        let src_cfg = Config {
            name: "pc".into(),
            peers: vec![
                peer(&"b".repeat(64), "bravo"),
                peer(&"c".repeat(64), "charlie"),
            ],
            ..Default::default()
        };
        let profile = Profile::current(src.path(), &src_cfg).unwrap();

        let dst = tempfile::tempdir().unwrap();
        let old_id = identity::Identity::load_or_create(dst.path()).unwrap().id;
        let mut dst_cfg = Config::default();
        let mut known = peer(&"b".repeat(64), "bravo");
        known.manual_addr = Some("bravo.lan".into());
        // The two installs had paired with each other.
        dst_cfg.peers = vec![known, peer(&src_id, "pc")];

        let r = apply(dst.path(), &mut dst_cfg, &profile).unwrap();
        assert_eq!(r.id, src_id);
        assert_eq!(r.previous_id, old_id);
        assert_eq!(r.peers_added, 1);
        assert_eq!(dst_cfg.name, "pc");
        let ids: Vec<_> = dst_cfg.peers.iter().map(|p| p.id.clone()).collect();
        assert_eq!(ids, vec!["b".repeat(64), "c".repeat(64)]);
        assert_eq!(dst_cfg.peers[0].manual_addr.as_deref(), Some("bravo.lan"));

        // Takes effect on load, and the old identity is backed up.
        assert_eq!(
            identity::Identity::load_or_create(dst.path()).unwrap().id,
            src_id
        );
        let backups = std::fs::read_dir(dst.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("identity-backup-")
            })
            .count();
        assert_eq!(backups, 2);
        assert!(apply(dst.path(), &mut dst_cfg, &profile).is_err());
    }
}
