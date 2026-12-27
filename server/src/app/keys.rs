//! Enrollment keys: issued, listed and revoked, by an administrator or by
//! a device.

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{Account, ClientMsg, Role, ServerMsg};

use super::authority::known_only;
use super::{App, random_hex};
use crate::db::Db;

/// An enrollment key the administrator made: shown once, then only its
/// hash is kept.
pub struct IssuedKey {
    pub id: String,
    pub key: String,
    /// What to print.
    pub message: String,
}

/// The administrator's enrollment key for `account`: signs in one device
/// with `role`, within `hours` (0: until used or revoked).
pub fn issue_key(
    db: &Db,
    server: &str,
    account: u64,
    name: &str,
    hours: u32,
    role: Role,
    manage: bool,
) -> Result<IssuedKey> {
    use remotesync_coord::keys;
    let a = db
        .account(account)?
        .ok_or_else(|| anyhow!("no such account"))?;
    let name = keys::name(name).map_err(|e| anyhow!(e))?;
    let id = random_hex(4)?;
    let secret = random_hex(24)?;
    let expires = match hours {
        0 => 0,
        h => crate::db::now_ms() + i64::from(h) * 3_600_000,
    };
    db.create_key(
        &id,
        account,
        &name,
        &keys::hash(&secret),
        expires,
        // The manager preset: Manage, and Stream In (it chooses whom from
        // in its Accept entries for its fleet).
        if manage {
            crate::db::KeyGives::caps(remotesync_coord::caps::Caps {
                manage: true,
                stream_in: true,
                ..remotesync_coord::caps::Caps::preset(role)
            })
        } else {
            crate::db::KeyGives::role(role)
        },
    )?;
    let key = format!("rsk_{id}_{secret}");
    let until = match hours {
        0 => "until it is used or revoked".to_string(),
        h => format!("for {h} hour(s)"),
    };
    let message = format!(
        "{key}\n\nEnrollment key “{name}” ({}) for @{}: signs in one {} device, {until}.\n\
         It is shown only once. On the device:\n  \
         remotesync-cli login {server} --key {key}",
        keys::fingerprint(&id),
        a.login,
        role.as_str(),
    );
    Ok(IssuedKey { id, key, message })
}

/// The account's live enrollment keys, one per line.
pub fn list_keys(db: &Db, account: u64) -> Result<String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    for k in db.keys(account)? {
        let until = match k.expires_ms {
            0 => "no expiry".to_string(),
            ms => format!(
                "expires in {}h",
                ((ms - crate::db::now_ms()).max(0) + 3_599_999) / 3_600_000
            ),
        };
        let _ = writeln!(
            out,
            "{}  {:<24} {:<8} {until}",
            remotesync_coord::keys::fingerprint(&k.id),
            k.label,
            k.role.as_str()
        );
    }
    if out.is_empty() {
        out.push_str("No enrollment keys.\n");
    }
    Ok(out.trim_end().to_string())
}

/// Revokes a key by fingerprint (`1F2E-3D4C`), ID or name.
pub fn revoke_key(db: &Db, account: u64, which: &str) -> Result<String> {
    let id = remotesync_coord::keys::id_from(which);
    let found = db
        .keys(account)?
        .into_iter()
        .find(|k| k.id == id || k.label.eq_ignore_ascii_case(which.trim()));
    let Some(k) = found else {
        bail!("No live enrollment key “{which}” on that account");
    };
    db.revoke_key(account, &k.id, None)?;
    Ok(format!(
        "Revoked enrollment key {} ({})",
        remotesync_coord::keys::fingerprint(&k.id),
        k.label
    ))
}

impl App {
    pub(super) fn create_key(&self, me: &str, account: u64, msg: &ClientMsg) -> Result<ServerMsg> {
        use remotesync_coord::keys;
        let ClientMsg::CreateKey {
            id,
            label,
            hours,
            hash,
            role,
            caps,
        } = msg
        else {
            bail!("not a key request");
        };
        let hours = *hours;
        // A user device (the sponsor), or a manager for its
        // fleet (service accounts' too).
        let managing = match self.sponsor_device(account, me) {
            Ok(()) if Account::is_service(account) => {
                bail!("Service account keys are assigned by the server administrator")
            }
            Ok(()) => false,
            Err(_) if self.managing_device(account, me).is_ok() => true,
            Err(_) if Account::is_service(account) => {
                bail!("Service account keys are assigned by the server administrator")
            }
            Err(e) => return Err(e),
        };
        let gives = match caps {
            Some(c) => {
                c.check()?;
                known_only(c)?;
                // A key isn't handed out without capabilities.
                if c.is_empty() {
                    bail!("Capabilities required");
                }
                if managing {
                    self.check_fleet_caps(me, None, c)?;
                    crate::db::KeyGives::fleet(c.clone(), me)
                } else {
                    crate::db::KeyGives::caps(c.clone())
                }
            }
            None if managing => bail!("Capabilities required"),
            None => crate::db::KeyGives::role(*role),
        };
        if !keys::valid_id(id) || !keys::valid_hash(hash) {
            bail!("malformed enrollment key");
        }
        let label = keys::name(label).map_err(|e| anyhow!(e))?;
        if self.db.keys(account)?.len() >= 20 {
            bail!("Enrollment key quota exceeded: revoke unused keys");
        }
        // 0 hours: no expiry (until it's used or revoked).
        let expires = match hours {
            0 => 0,
            h => crate::db::now_ms() + i64::from(h.min(24 * 30)) * 3_600_000,
        };
        self.db
            .create_key(id, account, &label, hash, expires, gives)?;
        log::info!(
            "enrollment key {id} ({label}) created by {}",
            crate::short(me, 8)
        );
        self.push_keys(account);
        Ok(ServerMsg::KeyCreated { id: id.into() })
    }

    pub(super) fn push_keys(&self, account: u64) {
        if let Ok(keys) = self.db.keys(account) {
            self.send_account(account, &ServerMsg::Keys { keys });
        }
    }
}
