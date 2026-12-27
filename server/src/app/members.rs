//! Re-checks of organization membership, and the accounts they end.

use std::time::Duration;

use anyhow::{Result, anyhow};

use super::App;
use crate::auth::Membership;

/// How often a re-check GitHub couldn't answer (unreachable) is tried
/// again.
const RETRY_EVERY: Duration = Duration::from_secs(1800);

impl App {
    /// Ends every session of an account (e.g. it left the organisation).
    pub fn revoke_account(&self, account: u64, reason: &str) -> Result<()> {
        self.db.delete_sessions_of_account(account)?;
        self.db.delete_keys_of_account(account)?;
        for d in self.db.devices(account)? {
            self.kick(&d.key, reason);
        }
        Ok(())
    }

    /// Re-checks organisation membership with each account's stored token.
    pub async fn recheck_members(&self, older_than: Duration) {
        for due in self.due_checks(older_than) {
            self.recheck_one(due).await;
        }
    }

    /// Checks, once, the accounts with no membership recorded (verified
    /// before memberships were recorded), so that the directories list them.
    /// Checks every account's memberships now (their devices hear of any
    /// change): how many are members of `org`.
    pub(super) async fn check_all(&self, org: u64) -> usize {
        let mut found = 0;
        for due in self.due_checks(Duration::ZERO) {
            let id = due.id;
            self.recheck_one(due).await;
            if self
                .db
                .memberships(id)
                .is_ok_and(|m| m.iter().any(|(o, _)| *o == org))
            {
                found += 1;
            }
        }
        found
    }

    /// `org check`: an organization's members found again, now.
    pub async fn check_org(&self, login: &str) -> Result<String> {
        let org = self
            .db
            .orgs()?
            .into_iter()
            .find(|o| o.login.eq_ignore_ascii_case(login.trim()))
            .ok_or_else(|| anyhow!("no organization {login} on this server"))?;
        let before = self.db.members_of(org.id)?.len();
        let found = self.check_all(org.id).await;
        log::info!(
            "admin: checked {}: {found} member(s), {before} before",
            org.login
        );
        Ok(format!(
            "Checked {}: {found} account(s) on this server are its members ({before} before). \
             An account whose membership GitHub did not report is left unchanged: see the log.",
            org.login
        ))
    }

    pub async fn recheck_unrecorded(&self) {
        for due in self.due_checks(Duration::ZERO) {
            if self.db.memberships(due.id).is_ok_and(|m| m.is_empty()) {
                self.recheck_one(due).await;
            }
        }
    }

    /// Re-checks one account, if it wasn't checked within `older_than`.
    pub async fn recheck_account(&self, account: u64, older_than: Duration) {
        if let Some(due) = self
            .due_checks(older_than)
            .into_iter()
            .find(|d| d.id == account)
        {
            self.recheck_one(due).await;
        }
    }

    /// Accounts not confirmed within `older_than`, nor tried within
    /// [`RETRY_EVERY`] (or `older_than`, if shorter: tests check at once).
    fn due_checks(&self, older_than: Duration) -> Vec<crate::db::ToCheck> {
        let now = crate::db::now_ms();
        let cutoff = now - older_than.as_millis() as i64;
        let retry = now - RETRY_EVERY.min(older_than).as_millis() as i64;
        self.db.accounts_to_check(cutoff, retry).unwrap_or_default()
    }

    async fn recheck_one(&self, due: crate::db::ToCheck) {
        let id = due.id;
        let (checks, renewed) = self.provider.recheck(&due.token).await;
        if let Some(t) = &renewed {
            match self.db.set_gh_token(id, t) {
                Ok(()) => log::info!("account {id}: renewed its GitHub token"),
                Err(e) => log::warn!("account {id}: storing its renewed GitHub token: {e:#}"),
            }
        }
        if checks.iter().any(|c| c.membership == Membership::BadToken) {
            // Membership can't be confirmed any more: access ends, but as
            // "sign in again", not as having left. The dead token is dropped
            // (no point asking with it again); a sign-in stores a fresh one.
            log::warn!(
                "account {id}: GitHub rejects its stored token (revoked, or expired and not \
                 renewable); ending its sessions until it signs in again"
            );
            let _ = self.revoke_account(
                id,
                "The GitHub authentication token expired. Sign in again.",
            );
            let _ = self.db.clear_gh_token(id);
            return;
        }
        // Each organization's finding is recorded; one that couldn't be
        // checked stays as it was.
        if let Err(e) = self.db.set_memberships(id, &checks) {
            log::warn!("account {id}: recording its memberships: {e:#}");
        }
        self.memberships_changed(id);
        let member = checks.is_empty() || checks.iter().any(|c| c.membership == Membership::Member);
        let unknown = checks.iter().any(|c| c.membership == Membership::Unknown);
        if member {
            log::info!("account {id}: membership confirmed");
            let _ = self.db.mark_checked(id);
        } else if unknown {
            let _ = self.db.mark_tried(id);
        } else {
            let why: Vec<String> = checks
                .iter()
                .filter_map(|c| match &c.membership {
                    Membership::NotMember(why) => Some(why.clone()),
                    _ => None,
                })
                .collect();
            log::warn!(
                "account {id} is no longer allowed ({}); ending its sessions",
                why.join("; ")
            );
            let _ = self.revoke_account(
                id,
                "This account is no longer a member of an organization on this server.",
            );
            let _ = self.db.mark_checked(id);
        }
    }
}
