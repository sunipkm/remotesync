//! Sessions of signed-in devices, also what the relay admits by.

use anyhow::Result;

use super::{
    DEVICES, Db, DeviceRec, SESSIONS, SessionRec, get, hash_token, now_ms, put, remove_where,
};

/// A device's session, as the server checks it.
#[derive(Debug, Clone)]
pub struct Session {
    pub device: String,
    pub account: u64,
}

impl Db {
    pub fn create_session(&self, token: &str, device: &str, account: u64) -> Result<()> {
        self.write(|w| {
            let now = now_ms();
            put(
                &mut w.open_table(SESSIONS)?,
                &hash_token(token),
                &SessionRec {
                    device: device.into(),
                    account,
                    created_ms: now,
                    last_used_ms: now,
                },
            )
        })
    }

    /// The session for `token`, touching it.
    pub fn session(&self, token: &str) -> Result<Option<Session>> {
        let hash = hash_token(token);
        self.write(|w| {
            let mut t = w.open_table(SESSIONS)?;
            let Some(mut s) = get::<SessionRec>(&t, &hash)? else {
                return Ok(None);
            };
            s.last_used_ms = now_ms();
            put(&mut t, &hash, &s)?;
            Ok(Some(Session {
                device: s.device,
                account: s.account,
            }))
        })
    }

    /// Whether `device` may use the relay: `token` is a live session of
    /// that same device.
    /// A signed-in, approved device (a pending one may not use the relay).
    pub fn relay_allowed(&self, device: &str, token: &str) -> Result<bool> {
        Ok(self
            .read::<SessionRec>(SESSIONS, &hash_token(token))?
            .is_some_and(|s| s.device == device)
            && self
                .read::<DeviceRec>(DEVICES, device)?
                .is_some_and(|d| !d.pending))
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        self.write(|w| {
            w.open_table(SESSIONS)?.remove(hash_token(token).as_str())?;
            Ok(())
        })
    }

    pub fn delete_sessions_of_account(&self, account: u64) -> Result<()> {
        self.write(|w| {
            remove_where::<SessionRec>(&mut w.open_table(SESSIONS)?, |_, s| s.account == account)?;
            Ok(())
        })
    }
}
