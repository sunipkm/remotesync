//! The server's state on disk (SQLite): accounts, devices, sessions,
//! contacts. Session tokens are stored only as BLAKE3 hashes.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use remotesync_coord::endorse::Endorsement;
use remotesync_coord::proto::{Account, DeviceInfo, DeviceStatus, KeyInfo};
use rusqlite::{Connection, OptionalExtension, params};

pub struct Db(Mutex<Connection>);

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn hash_token(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY,
    login TEXT NOT NULL,
    name TEXT,
    gh_token TEXT,
    created_ms INTEGER NOT NULL,
    checked_ms INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS devices (
    key TEXT PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    cert TEXT NOT NULL,
    name TEXT NOT NULL,
    platform TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL,
    endorsement TEXT,
    created_ms INTEGER NOT NULL,
    last_seen_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS devices_account ON devices(account);
CREATE TABLE IF NOT EXISTS sessions (
    hash TEXT PRIMARY KEY,
    device TEXT NOT NULL REFERENCES devices(key) ON DELETE CASCADE,
    account INTEGER NOT NULL,
    created_ms INTEGER NOT NULL,
    last_used_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_device ON sessions(device);
CREATE TABLE IF NOT EXISTS enroll_keys (
    id TEXT PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    hash TEXT NOT NULL,
    uses_left INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS contacts (
    a INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    b INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    inviter INTEGER NOT NULL,
    accepted INTEGER NOT NULL DEFAULT 0,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY (a, b)
);
";

fn pair(x: u64, y: u64) -> (i64, i64) {
    let (a, b) = if x < y { (x, y) } else { (y, x) };
    (a as i64, b as i64)
}

fn status_str(s: DeviceStatus) -> &'static str {
    match s {
        DeviceStatus::Pending => "pending",
        DeviceStatus::Approved => "approved",
    }
}

fn row_device(r: &rusqlite::Row) -> rusqlite::Result<DeviceInfo> {
    let status: String = r.get("status")?;
    let endorsement: Option<String> = r.get("endorsement")?;
    Ok(DeviceInfo {
        key: r.get("key")?,
        cert: r.get("cert")?,
        name: r.get("name")?,
        platform: r.get("platform")?,
        status: if status == "approved" {
            DeviceStatus::Approved
        } else {
            DeviceStatus::Pending
        },
        endorsement: endorsement.and_then(|e| serde_json::from_str(&e).ok()),
        online: false,
        addr: None,
        last_seen_ms: r.get("last_seen_ms")?,
    })
}

fn row_account(r: &rusqlite::Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get::<_, i64>("id")? as u64,
        login: r.get("login")?,
        name: r.get("name")?,
    })
}

/// A device's session, as the server checks it.
#[derive(Debug, Clone)]
pub struct Session {
    pub device: String,
    pub account: u64,
}

#[allow(clippy::large_enum_variant)]
pub enum Registered {
    /// Device row exists for this account (new or already known).
    Ok(DeviceInfo),
    /// The device belongs to another account.
    OtherAccount,
    TooManyDevices,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        // The admin commands write while the server runs.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        restrict(path);
        Ok(Db(Mutex::new(conn)))
    }

    pub fn memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db(Mutex::new(conn)))
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        Ok(f(&self.0.lock().unwrap())?)
    }

    pub fn upsert_account(&self, a: &Account, gh_token: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts (id, login, name, gh_token, created_ms, checked_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(id) DO UPDATE SET login = ?2, name = ?3,
                   gh_token = COALESCE(?4, gh_token), checked_ms = ?5",
                params![a.id as i64, a.login, a.name, gh_token, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn account(&self, id: u64) -> Result<Option<Account>> {
        self.with(|c| {
            c.query_row(
                "SELECT * FROM accounts WHERE id = ?1",
                [id as i64],
                row_account,
            )
            .optional()
        })
    }

    pub fn account_by_login(&self, login: &str) -> Result<Option<Account>> {
        self.with(|c| {
            c.query_row(
                "SELECT * FROM accounts WHERE login = ?1 COLLATE NOCASE",
                [login],
                row_account,
            )
            .optional()
        })
    }

    pub fn accounts(&self) -> Result<Vec<(Account, usize)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT a.*, (SELECT COUNT(*) FROM devices d WHERE d.account = a.id) AS n
                 FROM accounts a ORDER BY login",
            )?;
            st.query_map([], |r| {
                Ok((row_account(r)?, r.get::<_, i64>("n")? as usize))
            })?
            .collect()
        })
    }

    /// Accounts whose stored GitHub token should be re-checked.
    pub fn accounts_to_check(&self, older_than_ms: i64) -> Result<Vec<(u64, String)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, gh_token FROM accounts WHERE gh_token IS NOT NULL AND checked_ms < ?1",
            )?;
            st.query_map([older_than_ms], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))
            })?
            .collect()
        })
    }

    pub fn mark_checked(&self, id: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE accounts SET checked_ms = ?2 WHERE id = ?1",
                params![id as i64, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn delete_account(&self, id: u64) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM accounts WHERE id = ?1", [id as i64])
                .map(|_| ())
        })
    }

    /// Registers a device with an account. The account's first device is
    /// approved at once (trust on first use); later ones start pending.
    pub fn register_device(
        &self,
        account: u64,
        key: &str,
        cert: &str,
        name: &str,
        platform: &str,
        max_devices: usize,
    ) -> Result<Registered> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let existing: Option<(i64, DeviceInfo)> = tx
            .query_row("SELECT * FROM devices WHERE key = ?1", [key], |r| {
                Ok((r.get("account")?, row_device(r)?))
            })
            .optional()?;
        if let Some((acct, d)) = existing {
            if acct as u64 != account {
                return Ok(Registered::OtherAccount);
            }
            return Ok(Registered::Ok(d));
        }
        let (count, approved): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(status = 'approved'), 0) FROM devices WHERE account = ?1",
            [account as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count as usize >= max_devices {
            return Ok(Registered::TooManyDevices);
        }
        let status = if approved == 0 {
            DeviceStatus::Approved
        } else {
            DeviceStatus::Pending
        };
        tx.execute(
            "INSERT INTO devices (key, account, cert, name, platform, status, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                key,
                account as i64,
                cert,
                name,
                platform,
                status_str(status),
                now_ms()
            ],
        )?;
        let d = tx.query_row("SELECT * FROM devices WHERE key = ?1", [key], row_device)?;
        tx.commit()?;
        Ok(Registered::Ok(d))
    }

    pub fn device(&self, key: &str) -> Result<Option<(u64, DeviceInfo)>> {
        self.with(|c| {
            c.query_row("SELECT * FROM devices WHERE key = ?1", [key], |r| {
                Ok((r.get::<_, i64>("account")? as u64, row_device(r)?))
            })
            .optional()
        })
    }

    pub fn devices(&self, account: u64) -> Result<Vec<DeviceInfo>> {
        self.with(|c| {
            let mut st =
                c.prepare("SELECT * FROM devices WHERE account = ?1 ORDER BY created_ms")?;
            st.query_map([account as i64], row_device)?.collect()
        })
    }

    pub fn approve(&self, key: &str, e: &Endorsement) -> Result<()> {
        let json = serde_json::to_string(e)?;
        self.with(|c| {
            c.execute(
                "UPDATE devices SET status = 'approved', endorsement = ?2 WHERE key = ?1",
                params![key, json],
            )
            .map(|_| ())
        })
    }

    pub fn rename(&self, key: &str, name: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE devices SET name = ?2 WHERE key = ?1",
                params![key, name],
            )
            .map(|_| ())
        })
    }

    pub fn seen(&self, key: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE devices SET last_seen_ms = ?2 WHERE key = ?1",
                params![key, now_ms()],
            )
            .map(|_| ())
        })
    }

    /// Removes a device and its sessions.
    pub fn remove_device(&self, key: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM devices WHERE key = ?1", [key])
                .map(|_| ())
        })
    }

    pub fn create_session(&self, token: &str, device: &str, account: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sessions (hash, device, account, created_ms, last_used_ms)
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                params![hash_token(token), device, account as i64, now_ms()],
            )
            .map(|_| ())
        })
    }

    /// The session for `token`, touching it.
    pub fn session(&self, token: &str) -> Result<Option<Session>> {
        let hash = hash_token(token);
        self.with(|c| {
            let s = c
                .query_row(
                    "SELECT device, account FROM sessions WHERE hash = ?1",
                    [&hash],
                    |r| {
                        Ok(Session {
                            device: r.get(0)?,
                            account: r.get::<_, i64>(1)? as u64,
                        })
                    },
                )
                .optional()?;
            if s.is_some() {
                c.execute(
                    "UPDATE sessions SET last_used_ms = ?2 WHERE hash = ?1",
                    params![hash, now_ms()],
                )?;
            }
            Ok(s)
        })
    }

    /// Whether `device` may use the relay: `token` is a live session of
    /// that same device.
    pub fn relay_allowed(&self, device: &str, token: &str) -> Result<bool> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM sessions WHERE hash = ?1 AND device = ?2",
                params![hash_token(token), device],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
        })
    }

    /// Hashes of every live session.
    pub fn live_sessions(&self) -> Result<std::collections::HashSet<String>> {
        self.with(|c| {
            c.prepare("SELECT hash FROM sessions")?
                .query_map([], |r| r.get(0))?
                .collect()
        })
    }

    /// Changes when another process (the admin commands) commits to the
    /// database; this connection's own writes leave it alone.
    pub fn data_version(&self) -> Result<i64> {
        self.with(|c| c.query_row("PRAGMA data_version", [], |r| r.get(0)))
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM sessions WHERE hash = ?1", [hash_token(token)])
                .map(|_| ())
        })
    }

    pub fn delete_sessions_of_account(&self, account: u64) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM sessions WHERE account = ?1", [account as i64])
                .map(|_| ())
        })
    }

    // ── enrollment keys ──

    pub fn create_key(
        &self,
        id: &str,
        account: u64,
        label: &str,
        secret: &str,
        uses: u32,
        expires_ms: i64,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO enroll_keys (id, account, label, hash, uses_left, expires_ms, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, account as i64, label, hash_token(secret), uses, expires_ms, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn keys(&self, account: u64) -> Result<Vec<KeyInfo>> {
        self.with(|c| {
            c.execute(
                "DELETE FROM enroll_keys WHERE expires_ms < ?1 OR uses_left <= 0",
                [now_ms()],
            )?;
            let mut st = c.prepare(
                "SELECT id, label, uses_left, expires_ms, created_ms FROM enroll_keys
                 WHERE account = ?1 ORDER BY created_ms",
            )?;
            st.query_map([account as i64], |r| {
                Ok(KeyInfo {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    uses_left: r.get::<_, i64>(2)? as u32,
                    expires_ms: r.get(3)?,
                    created_ms: r.get(4)?,
                })
            })?
            .collect()
        })
    }

    /// Spends one use of the key `rsk_<id>_<secret>`; returns its account.
    pub fn use_key(&self, key: &str) -> Result<Option<u64>> {
        let Some((id, secret)) = key.strip_prefix("rsk_").and_then(|k| k.split_once('_')) else {
            return Ok(None);
        };
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT account, hash FROM enroll_keys
                 WHERE id = ?1 AND uses_left > 0 AND expires_ms >= ?2",
                params![id, now_ms()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((account, hash)) = row else {
            return Ok(None);
        };
        if hash != hash_token(secret) {
            return Ok(None);
        }
        tx.execute(
            "UPDATE enroll_keys SET uses_left = uses_left - 1 WHERE id = ?1",
            [id],
        )?;
        tx.commit()?;
        Ok(Some(account as u64))
    }

    pub fn revoke_key(&self, account: u64, id: &str) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "DELETE FROM enroll_keys WHERE id = ?1 AND account = ?2",
                params![id, account as i64],
            )
            .map(|n| n > 0)
        })
    }

    pub fn delete_keys_of_account(&self, account: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM enroll_keys WHERE account = ?1",
                [account as i64],
            )
            .map(|_| ())
        })
    }

    // ── contacts ──

    /// Invites `to` from `from`. If `to` had already invited `from`, the
    /// contact is accepted.
    pub fn invite(&self, from: u64, to: u64) -> Result<()> {
        if from == to {
            bail!("that's your own account");
        }
        let (a, b) = pair(from, to);
        self.with(|c| {
            let existing: Option<(i64, i64)> = c
                .query_row(
                    "SELECT inviter, accepted FROM contacts WHERE a = ?1 AND b = ?2",
                    params![a, b],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match existing {
                None => c
                    .execute(
                        "INSERT INTO contacts (a, b, inviter, created_ms) VALUES (?1, ?2, ?3, ?4)",
                        params![a, b, from as i64, now_ms()],
                    )
                    .map(|_| ()),
                Some((inviter, 0)) if inviter as u64 != from => c
                    .execute(
                        "UPDATE contacts SET accepted = 1 WHERE a = ?1 AND b = ?2",
                        params![a, b],
                    )
                    .map(|_| ()),
                Some(_) => Ok(()),
            }
        })
    }

    /// `account` answers an invitation from `from`.
    pub fn answer(&self, account: u64, from: u64, accept: bool) -> Result<bool> {
        let (a, b) = pair(account, from);
        self.with(|c| {
            let n = if accept {
                c.execute(
                    "UPDATE contacts SET accepted = 1
                     WHERE a = ?1 AND b = ?2 AND inviter = ?3 AND accepted = 0",
                    params![a, b, from as i64],
                )?
            } else {
                c.execute(
                    "DELETE FROM contacts WHERE a = ?1 AND b = ?2 AND inviter = ?3 AND accepted = 0",
                    params![a, b, from as i64],
                )?
            };
            Ok(n > 0)
        })
    }

    pub fn remove_contact(&self, x: u64, y: u64) -> Result<()> {
        let (a, b) = pair(x, y);
        self.with(|c| {
            c.execute(
                "DELETE FROM contacts WHERE a = ?1 AND b = ?2",
                params![a, b],
            )
            .map(|_| ())
        })
    }

    pub fn are_contacts(&self, x: u64, y: u64) -> Result<bool> {
        let (a, b) = pair(x, y);
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM contacts WHERE a = ?1 AND b = ?2 AND accepted = 1",
                params![a, b],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
        })
    }

    /// (accepted, invites to `account`, invites from `account`).
    pub fn contacts(&self, account: u64) -> Result<(Vec<Account>, Vec<Account>, Vec<Account>)> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT acc.*, k.accepted, k.inviter FROM contacts k
                 JOIN accounts acc ON acc.id = (CASE WHEN k.a = ?1 THEN k.b ELSE k.a END)
                 WHERE k.a = ?1 OR k.b = ?1 ORDER BY acc.login",
            )?;
            let rows = st.query_map([account as i64], |r| {
                Ok((
                    row_account(r)?,
                    r.get::<_, i64>("accepted")?,
                    r.get::<_, i64>("inviter")? as u64,
                ))
            })?;
            let (mut acc, mut inc, mut out) = (vec![], vec![], vec![]);
            for row in rows {
                let (a, accepted, inviter) = row?;
                if accepted == 1 {
                    acc.push(a);
                } else if inviter == account {
                    out.push(a);
                } else {
                    inc.push(a);
                }
            }
            Ok((acc, inc, out))
        })
    }
}

/// Keeps the database (session hashes, GitHub tokens) away from other
/// local users.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: u64, login: &str) -> Account {
        Account {
            id,
            login: login.into(),
            name: None,
        }
    }

    #[test]
    fn first_device_approved_later_pending_and_keys_bound_to_one_account() {
        let db = Db::memory().unwrap();
        db.upsert_account(&acct(1, "ann"), None).unwrap();
        db.upsert_account(&acct(2, "bob"), None).unwrap();
        let Registered::Ok(d) = db.register_device(1, "k1", "c", "a", "", 4).unwrap() else {
            panic!()
        };
        assert_eq!(d.status, DeviceStatus::Approved);
        let Registered::Ok(d) = db.register_device(1, "k2", "c", "b", "", 4).unwrap() else {
            panic!()
        };
        assert_eq!(d.status, DeviceStatus::Pending);
        assert!(matches!(
            db.register_device(2, "k1", "c", "x", "", 4).unwrap(),
            Registered::OtherAccount
        ));
        assert!(matches!(
            db.register_device(1, "k3", "c", "x", "", 2).unwrap(),
            Registered::TooManyDevices
        ));
        db.create_session("tok", "k2", 1).unwrap();
        assert!(db.relay_allowed("k2", "tok").unwrap());
        assert!(!db.relay_allowed("k1", "tok").unwrap());
        assert!(!db.relay_allowed("k2", "other").unwrap());
        db.remove_device("k2").unwrap();
        assert!(db.session("tok").unwrap().is_none());
    }

    #[test]
    fn contacts_need_both_sides() {
        let db = Db::memory().unwrap();
        for (i, l) in [(1, "ann"), (2, "bob"), (3, "cy")] {
            db.upsert_account(&acct(i, l), None).unwrap();
        }
        db.invite(1, 2).unwrap();
        assert!(!db.are_contacts(1, 2).unwrap());
        // Only the invitee can accept.
        assert!(!db.answer(1, 2, true).unwrap());
        assert!(db.answer(2, 1, true).unwrap());
        assert!(db.are_contacts(2, 1).unwrap());
        // Crossing invitations accept each other.
        db.invite(1, 3).unwrap();
        db.invite(3, 1).unwrap();
        assert!(db.are_contacts(1, 3).unwrap());
        let (acc, inc, out) = db.contacts(1).unwrap();
        assert_eq!(acc.len(), 2);
        assert!(inc.is_empty() && out.is_empty());
        db.remove_contact(3, 1).unwrap();
        assert!(!db.are_contacts(1, 3).unwrap());
    }
}
