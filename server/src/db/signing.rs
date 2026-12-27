//! The Capability Signing Key: kept in the database, proven to devices,
//! and replaced with a handover from the previous key.

use anyhow::Result;
use redb::{Database, ReadableTable};
use remotesync_coord::caps::{self};

use super::{CAPS_HANDOVER, CAPS_HANDOVERS, CAPS_SEED, Db, META, get, put};

impl Db {
    /// The signing key's seed, made the first time.
    pub(super) fn caps_seed(db: &Database) -> Result<[u8; 32]> {
        let w = db.begin_write()?;
        let seed = {
            let mut t = w.open_table(META)?;
            match get::<String>(&t, CAPS_SEED)?
                .and_then(|h| remotesync_coord::ids::parse_hex(&h).ok())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
            {
                Some(seed) => seed,
                None => {
                    let mut seed = [0u8; 32];
                    getrandom::fill(&mut seed)
                        .map_err(|e| anyhow::anyhow!("no randomness from the OS: {e}"))?;
                    put(&mut t, CAPS_SEED, &remotesync_net::remote::hex(&seed))?;
                    seed
                }
            }
        };
        w.commit()?;
        Ok(seed)
    }

    /// The public key capabilities are signed with.
    pub fn caps_key(&self) -> [u8; 32] {
        self.1.verifying_key().to_bytes()
    }

    /// The previous key's word for the current one, if it was changed.
    pub fn caps_handover(&self) -> Option<caps::Handover> {
        self.2.last().cloned()
    }

    /// Every handover, oldest first (see [`caps::follow`]).
    pub fn caps_handovers(&self) -> Vec<caps::Handover> {
        self.2.clone()
    }

    /// The handovers stored in `t`: the chain, or the single one a server
    /// kept before it kept the chain.
    pub(super) fn handovers(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
    ) -> Result<Vec<caps::Handover>> {
        Ok(match get::<Vec<caps::Handover>>(t, CAPS_HANDOVERS)? {
            Some(chain) => chain,
            None => get::<caps::Handover>(t, CAPS_HANDOVER)?
                .into_iter()
                .collect(),
        })
    }

    /// Proves to a device that this server holds the key it pinned: the
    /// signature over [`proto::SERVER_PROOF_CONTEXT`](remotesync_coord::proto::SERVER_PROOF_CONTEXT) + `exported`, the
    /// bytes exported from that device's TLS connection (hex).
    pub fn prove(&self, exported: &[u8]) -> String {
        use ed25519_dalek::Signer;
        let m = [remotesync_coord::proto::SERVER_PROOF_CONTEXT, exported].concat();
        remotesync_net::remote::hex(&self.1.sign(&m).to_bytes())
    }

    /// Makes a new key for capabilities, vouched for by the one stored
    /// now; the server signs with it once restarted. Its public key (hex).
    pub fn rotate_caps_key(&self) -> Result<String> {
        use ed25519_dalek::Signer;
        self.write(|w| {
            let mut t = w.open_table(META)?;
            let old = get::<String>(&t, CAPS_SEED)?
                .and_then(|h| remotesync_coord::ids::parse_hex(&h).ok())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| anyhow::anyhow!("no key to change"))?;
            let old = ed25519_dalek::SigningKey::from_bytes(&old);
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed)
                .map_err(|e| anyhow::anyhow!("no randomness from the OS: {e}"))?;
            let new = ed25519_dalek::SigningKey::from_bytes(&seed)
                .verifying_key()
                .to_bytes();
            let handover = caps::Handover::new(old.verifying_key().to_bytes(), &new, |m| {
                old.sign(m).to_bytes()
            });
            let mut chain = Db::handovers(&t)?;
            chain.push(handover.clone());
            put(&mut t, CAPS_SEED, &remotesync_net::remote::hex(&seed))?;
            put(&mut t, CAPS_HANDOVER, &handover)?;
            put(&mut t, CAPS_HANDOVERS, &chain)?;
            Ok(remotesync_net::remote::hex(&new))
        })
    }
}
