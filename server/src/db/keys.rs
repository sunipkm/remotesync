//! Enrollment keys for managed devices.

use anyhow::{Result, bail};
use remotesync_coord::caps::Caps;
use remotesync_coord::proto::{KeyInfo, Role};

use super::{Db, KEYS, KeyRec, all, expired, get, now_ms, put, remove_where};

/// What an enrollment key gives the device it signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyGives {
    pub role: Role,
    /// Unset for keys made before capabilities: the role alone, as before.
    pub caps: Option<Caps>,
    /// The manager whose fleet the device joins.
    pub manager: Option<String>,
}

impl KeyGives {
    pub fn role(role: Role) -> KeyGives {
        KeyGives {
            role,
            caps: None,
            manager: None,
        }
    }

    pub fn caps(caps: Caps) -> KeyGives {
        KeyGives {
            role: caps.role(),
            caps: Some(caps),
            manager: None,
        }
    }

    /// A key created by manager `manager`, for its fleet.
    pub fn fleet(caps: Caps, manager: &str) -> KeyGives {
        KeyGives {
            manager: Some(manager.to_string()),
            ..KeyGives::caps(caps)
        }
    }
}

impl Db {
    // ── enrollment keys ──

    /// Stores a key the account's device made (its secret's hash). Refused
    /// if the ID is in use or the account has a live key of that name.
    pub fn create_key(
        &self,
        id: &str,
        account: u64,
        label: &str,
        hash: &str,
        expires_ms: i64,
        gives: KeyGives,
    ) -> Result<()> {
        let now = now_ms();
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            remove_where::<KeyRec>(&mut t, |_, k| expired(k.expires_ms, now))?;
            if get::<KeyRec>(&t, id)?.is_some() {
                bail!("that key ID is in use; try again");
            }
            let mine = all::<KeyRec>(&t)?
                .into_iter()
                .filter(|(_, k)| k.account == account)
                .map(|(_, k)| k.label)
                .collect::<Vec<_>>();
            if remotesync_coord::keys::name_taken(label, mine.iter().map(String::as_str)) {
                bail!("you already have a key named “{label}”");
            }
            put(
                &mut t,
                id,
                &KeyRec {
                    account,
                    label: label.into(),
                    hash: hash.into(),
                    expires_ms,
                    created_ms: now,
                    role: gives.role,
                    caps: gives.caps,
                    manager: gives.manager,
                },
            )
        })
    }

    /// The account's live keys (expired ones are dropped; used ones are
    /// gone already).
    pub fn keys(&self, account: u64) -> Result<Vec<KeyInfo>> {
        let now = now_ms();
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            remove_where::<KeyRec>(&mut t, |_, k| expired(k.expires_ms, now))?;
            let mut list: Vec<(String, KeyRec)> = all::<KeyRec>(&t)?
                .into_iter()
                .filter(|(_, k)| k.account == account)
                .collect();
            list.sort_by_key(|(_, k)| k.created_ms);
            Ok(list
                .into_iter()
                .map(|(id, k)| KeyInfo {
                    id,
                    label: k.label,
                    expires_ms: k.expires_ms,
                    created_ms: k.created_ms,
                    role: k.role,
                    caps: k.caps,
                    manager: k.manager,
                })
                .collect())
        })
    }

    /// Spends the key `rsk_<id>_<secret>`: it signs in this one device,
    /// and is gone. Returns its account and what it gives.
    pub fn use_key(&self, key: &str) -> Result<Option<(u64, KeyGives)>> {
        let Some((id, secret)) = remotesync_coord::keys::parse(key) else {
            return Ok(None);
        };
        self.write(|w| {
            let mut t = w.open_table(KEYS)?;
            let Some(k) = get::<KeyRec>(&t, id)? else {
                return Ok(None);
            };
            if expired(k.expires_ms, now_ms()) || k.hash != remotesync_coord::keys::hash(secret) {
                return Ok(None);
            }
            t.remove(id)?;
            Ok(Some((
                k.account,
                KeyGives {
                    role: k.role,
                    caps: k.caps,
                    manager: k.manager,
                },
            )))
        })
    }

    /// Revokes `account`'s key `id`; with `manager`, only a key that
    /// manager created.
    pub fn revoke_key(&self, account: u64, id: &str, manager: Option<&str>) -> Result<bool> {
        self.write(|w| {
            Ok(remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |k, r| {
                k == id
                    && r.account == account
                    && manager.is_none_or(|m| r.manager.as_deref() == Some(m))
            })? > 0)
        })
    }

    pub fn delete_keys_of_account(&self, account: u64) -> Result<()> {
        self.write(|w| {
            remove_where::<KeyRec>(&mut w.open_table(KEYS)?, |_, k| k.account == account)?;
            Ok(())
        })
    }
}
