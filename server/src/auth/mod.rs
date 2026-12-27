//! Sign-in with GitHub (OAuth web flow, PKCE), optionally limited to the
//! members of the server's organizations (see [`Org`]).
//!
//! The server runs the whole flow: the client secret never leaves it, and
//! the device only ever sees a session token for itself. With organizations
//! on the server, membership of each is checked at every sign-in and
//! re-checked periodically with the stored token (scope `read:org` only).
//! Signing in takes membership of at least one; a server without
//! organizations takes any GitHub user.
//!
//! GitHub may issue expiring tokens (8 hours, with a refresh token lasting
//! months; an app setting). The re-check renews such a token when it has
//! expired or GitHub rejects it, and hands the new one back to be stored.

mod fake;
mod github;

use std::future::Future;
use std::pin::Pin;

use anyhow::{Result, bail};
use base64::Engine;
use remotesync_coord::proto::Account;
use serde::{Deserialize, Serialize};
use sha2::Digest;

pub use fake::Fake;
pub use github::{GitHub, lookup_token_path, token_login};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Who someone is, a token to re-check their memberships later, and the
/// organizations they were found a member of.
pub struct Identity {
    pub account: Account,
    pub token: Option<GhToken>,
    pub orgs: Vec<OrgCheck>,
}

/// An organization on this server: GitHub's ID for it (the key, as logins
/// can be renamed) and its login. ID 0: not looked up on GitHub yet (the
/// one in `[github] org`, while GitHub can't be reached); its members are
/// checked by its login all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Org {
    pub id: u64,
    pub login: String,
}

/// What checking one organization's membership found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgCheck {
    pub org: u64,
    pub membership: Membership,
    /// An owner of the organization (GitHub's role `admin`).
    pub owner: bool,
}

/// The organizations as text, for people: `lab, other`.
pub fn org_names(orgs: &[Org]) -> Option<String> {
    (!orgs.is_empty()).then(|| {
        orgs.iter()
            .map(|o| o.login.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// A GitHub user token, with what renews it when it expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhToken {
    pub access: String,
    /// Renews `access` (expiring tokens only).
    pub refresh: Option<String>,
    /// When `access` expires (Unix ms); `None`: it doesn't.
    pub expires_ms: Option<i64>,
}

impl GhToken {
    /// A token that doesn't expire.
    pub fn lasting(access: &str) -> GhToken {
        GhToken {
            access: access.into(),
            refresh: None,
            expires_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Membership {
    Member,
    /// Not an active member; why, in words for the user.
    NotMember(String),
    /// GitHub rejected the stored token (expired or revoked) and it couldn't
    /// be renewed: membership can't be checked until the person signs in
    /// again. Not a sign that they left, but access ends all the same.
    BadToken,
    /// Couldn't tell (GitHub unreachable); keep the current state.
    Unknown,
}

/// GitHub's device sign-in, started: the user enters `user_code` at
/// `verification_uri`; the server asks with `device_code` every `interval`
/// seconds whether they have.
#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
}

/// Where a device sign-in is.
pub enum DevicePoll {
    Pending,
    /// Ask less often (by 5 s more, GitHub says).
    SlowDown,
    Done(Identity),
}

pub trait Provider: Send + Sync + 'static {
    /// Where to send the browser for sign-in.
    fn authorize_url(&self, state: &str, pkce_challenge: &str) -> String;
    /// Finishes a sign-in from the callback's `code`. Refuses accounts that
    /// aren't allowed (e.g. not in the organisation).
    fn complete<'a>(
        &'a self,
        code: &'a str,
        pkce_verifier: &'a str,
    ) -> BoxFuture<'a, Result<Identity>>;
    /// Re-checks membership of each organization with a stored token,
    /// renewing it first if it has expired (or on a rejection). Returns the
    /// renewed token, if any, to be stored in place of the old one.
    fn recheck<'a>(&'a self, token: &'a GhToken)
    -> BoxFuture<'a, (Vec<OrgCheck>, Option<GhToken>)>;
    /// The organizations sign-in is limited to (none: anyone).
    fn orgs(&self) -> Vec<Org>;
    /// Replaces the organizations (the server's records changed).
    fn set_orgs(&self, orgs: Vec<Org>);
    /// The organization with this login, as GitHub knows it.
    fn find_org<'a>(&'a self, login: &'a str) -> BoxFuture<'a, Result<Org>> {
        Box::pin(async move { bail!("looking up {login} is not supported on this server") })
    }
    /// Looks a GitHub user up by login: its ID and login as GitHub spells
    /// it; `None` if GitHub has no such user.
    /// Looks a GitHub user up by login, with `token` (the asking
    /// account's) if given, else the server's lookup token, if any.
    fn find_user<'a>(
        &'a self,
        login: &'a str,
        _token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<Org>>> {
        Box::pin(async move { bail!("looking up @{login} is not supported on this server") })
    }
    /// Checks a token that is to invite members to organization `org`:
    /// it must belong to an active owner of it. Returns that owner's login.
    fn check_org_token<'a>(
        &'a self,
        _token: &'a str,
        org: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { bail!("checking a token for {org} is not supported on this server") })
    }
    /// Invites `invitee` (a GitHub login, or an email address) to
    /// organization `org`, with `token` (see `check_org_token`).
    fn invite_to_org<'a>(
        &'a self,
        _token: &'a str,
        org: &'a str,
        _invitee: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { bail!("inviting to {org} is not supported on this server") })
    }
    /// Starts a device sign-in (a code to enter on GitHub).
    fn device_start(&self) -> BoxFuture<'_, Result<DeviceCode>> {
        Box::pin(async { bail!("signing in with a code is not supported on this server") })
    }
    /// Asks whether the device sign-in `device_code` is done.
    fn device_poll<'a>(&'a self, _device_code: &'a str) -> BoxFuture<'a, Result<DevicePoll>> {
        Box::pin(async { bail!("signing in with a code is not supported on this server") })
    }
    /// Signs in whoever `token` (a GitHub token) belongs to.
    fn with_token<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async { bail!("signing in with a token is not supported on this server") })
    }
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}
