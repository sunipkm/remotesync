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

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use remotesync_coord::proto::Account;
use serde::{Deserialize, Serialize};
use sha2::Digest;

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

/// Renew this long before the expiry, not to race it.
const RENEW_EARLY_MS: i64 = 5 * 60 * 1000;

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

/// Where the server's lookup token is kept: beside the client secret.
pub fn lookup_token_path(cfg: &crate::config::GitHub) -> PathBuf {
    cfg.client_secret_file.with_file_name("github-lookup-token")
}

/// The login a GitHub token belongs to: checks it before it is kept.
pub async fn token_login(token: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct U {
        login: String,
    }
    let r = reqwest::Client::builder()
        .user_agent(UA)
        .timeout(std::time::Duration::from_secs(20))
        .build()?
        .get("https://api.github.com/user")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .bearer_auth(token)
        .send()
        .await?;
    if r.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("GitHub rejects this token");
    }
    Ok(r.error_for_status()?.json::<U>().await?.login)
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

pub struct GitHub {
    client_id: String,
    client_secret: String,
    orgs: std::sync::RwLock<Vec<Org>>,
    callback: String,
    /// A token the server's administrator gave for looking users up
    /// (`remotesync-server github-token`), read at each lookup.
    lookup_token: PathBuf,
    http: reqwest::Client,
    /// `https://github.com` and `https://api.github.com` (others in tests).
    web: String,
    api: String,
}

/// GitHub's answer when it hands out a token (sign-in or renewal).
#[derive(Deserialize)]
struct TokenReply {
    access_token: Option<String>,
    refresh_token: Option<String>,
    /// Seconds; only for expiring tokens.
    expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

impl TokenReply {
    fn into_token(self, what: &str) -> Result<GhToken> {
        let access = self.access_token.ok_or_else(|| {
            anyhow!(
                "GitHub rejected the {what}: {}",
                self.error_description.or(self.error).unwrap_or_default()
            )
        })?;
        Ok(GhToken {
            access,
            refresh: self.refresh_token,
            expires_ms: self
                .expires_in
                .map(|s| crate::db::now_ms() + s.saturating_mul(1000)),
        })
    }
}

const UA: &str = concat!("remotesync-server/", env!("REMOTESYNC_VERSION"));

impl GitHub {
    pub fn new(cfg: &crate::config::GitHub, callback: String) -> Result<GitHub> {
        let client_secret = std::fs::read_to_string(&cfg.client_secret_file)
            .with_context(|| format!("reading {}", cfg.client_secret_file.display()))?
            .trim()
            .to_string();
        if client_secret.is_empty() {
            bail!("{} is empty", cfg.client_secret_file.display());
        }
        Ok(GitHub {
            client_id: cfg.client_id.clone(),
            client_secret,
            // Until the server's records replace it (see `lib.rs`).
            orgs: std::sync::RwLock::new(
                cfg.org
                    .iter()
                    .map(|login| Org {
                        id: 0,
                        login: login.clone(),
                    })
                    .collect(),
            ),
            callback,
            lookup_token: lookup_token_path(cfg),
            http: reqwest::Client::builder()
                .user_agent(UA)
                .timeout(std::time::Duration::from_secs(20))
                .build()?,
            web: "https://github.com".into(),
            api: "https://api.github.com".into(),
        })
    }

    /// Exchanges a refresh token for a new token (and refresh token).
    async fn renew(&self, refresh: &str) -> Result<GhToken> {
        let reply: TokenReply = self
            .http
            .post(format!("{}/login/oauth/access_token", self.web))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        reply.into_token("renewal")
    }

    /// The re-check: renews an expired token first, and a rejected one
    /// once, then asks about membership.
    async fn recheck_with(&self, token: &GhToken) -> (Vec<OrgCheck>, Option<GhToken>) {
        let mut renewed = None;
        let expired = token
            .expires_ms
            .is_some_and(|t| t - RENEW_EARLY_MS <= crate::db::now_ms());
        if expired && let Some(refresh) = &token.refresh {
            match self.renew(refresh).await {
                Ok(t) => renewed = Some(t),
                Err(e) => log::warn!("renewing a GitHub token: {e:#}"),
            }
        }
        let current = renewed.as_ref().unwrap_or(token);
        let checks = self.memberships(&current.access).await;
        if !rejected(&checks) || renewed.is_some() {
            return (checks, renewed);
        }
        // Rejected, not yet renewed: once more with a renewed token.
        let Some(refresh) = &token.refresh else {
            return (checks, None);
        };
        match self.renew(refresh).await {
            Ok(t) => {
                let checks = self.memberships(&t.access).await;
                (checks, Some(t))
            }
            Err(e) => {
                log::warn!("renewing a GitHub token: {e:#}");
                (checks, None)
            }
        }
    }

    fn orgs_now(&self) -> Vec<Org> {
        self.orgs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Membership of each of the server's organizations.
    async fn memberships(&self, token: &str) -> Vec<OrgCheck> {
        let mut out = Vec::new();
        for org in self.orgs_now() {
            let (membership, owner) = self.membership(token, &org.login).await;
            out.push(OrgCheck {
                org: org.id,
                membership,
                owner,
            });
        }
        out
    }

    /// Who `token` is, if they may sign in (the organisation's member, when
    /// there is one). The token is kept only for the hourly membership
    /// checks, so only with an organisation.
    async fn identify(&self, token: GhToken) -> Result<Identity> {
        let account = self.user(&token.access).await?;
        if self.orgs_now().is_empty() {
            return Ok(Identity {
                account,
                token: None,
                orgs: Vec::new(),
            });
        }
        let checks = self.memberships(&token.access).await;
        let allowed = may_sign_in(&checks).map_err(|why| anyhow!("@{}: {why}", account.login))?;
        Ok(Identity {
            account,
            token: Some(token),
            orgs: allowed,
        })
    }

    async fn user(&self, token: &str) -> Result<Account> {
        #[derive(Deserialize)]
        struct User {
            id: u64,
            login: String,
            name: Option<String>,
        }
        let u: User = self
            .api(token, &format!("{}/user", self.api))
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(Account {
            id: u.id,
            login: u.login,
            name: u.name,
            ..Default::default()
        })
    }

    /// A pasted token that's kept may only read: a classic token (GitHub
    /// says its scopes) with no scope beyond reading the user and their
    /// organisations. A fine-grained token doesn't say what it may do.
    async fn only_reading(&self, token: &str) -> Result<()> {
        const READING: &[&str] = &["read:user", "user:email", "read:org"];
        let r = self.api(token, &format!("{}/user", self.api)).await?;
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("GitHub does not accept that token");
        }
        let Some(scopes) = r.headers().get("x-oauth-scopes") else {
            bail!(
                "use a classic token with only the read:user and read:org scopes: this server \
                 stores it to recheck your organization membership"
            );
        };
        let more: Vec<&str> = scopes
            .to_str()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !READING.contains(s))
            .collect();
        if !more.is_empty() {
            bail!(
                "that token has more scopes than RemoteSync requires ({}): this server stores it, \
                 so create a token with only read:user and read:org",
                more.join(", ")
            );
        }
        Ok(())
    }

    async fn api(&self, token: &str, url: &str) -> Result<reqwest::Response> {
        Ok(self
            .http
            .get(url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await?)
    }

    /// Membership of the organization `org` (its login), and whether as an
    /// owner.
    async fn membership(&self, token: &str, org: &str) -> (Membership, bool) {
        let url = format!("{}/user/memberships/orgs/{org}", self.api);
        let r = match self.api(token, &url).await {
            Ok(r) => r,
            Err(e) => {
                log::warn!("membership check: {e:#}");
                return (Membership::Unknown, false);
            }
        };
        let status = r.status();
        let body = r.text().await.unwrap_or_default();
        #[derive(Deserialize, Default)]
        struct M {
            #[serde(default)]
            state: String,
            #[serde(default)]
            role: String,
            #[serde(default)]
            message: String,
        }
        let m: M = serde_json::from_str(&body).unwrap_or_default();
        if status.is_success() && m.state == "active" {
            return (Membership::Member, m.role == "admin");
        }
        log::info!("membership of {org}: GitHub said {status}: {}", body.trim());
        let why = if status.is_success() && m.state == "pending" {
            format!(
                "your invitation to {org} is not yet accepted: accept it on GitHub, then sign in again"
            )
        } else if m.message.contains("OAuth App access restrictions") {
            format!(
                "{org} restricts third-party apps and has not approved this server's GitHub app: an \
                 owner must approve it (Organization settings → Third-party access), then sign in again"
            )
        } else if status.as_u16() == 401 {
            // Bad credentials: the token expired or was revoked. Says
            // nothing about membership.
            return (Membership::BadToken, false);
        } else if matches!(status.as_u16(), 403 | 404) {
            format!("not a member of {org}")
        } else {
            return (Membership::Unknown, false);
        };
        (Membership::NotMember(why), false)
    }
}

impl Provider for GitHub {
    fn authorize_url(&self, state: &str, pkce_challenge: &str) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.callback)
            .append_pair(
                "scope",
                if self.orgs_now().is_empty() {
                    ""
                } else {
                    "read:org"
                },
            )
            .append_pair("state", state)
            .append_pair("code_challenge", pkce_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("allow_signup", "false")
            .finish();
        format!("{}/login/oauth/authorize?{query}", self.web)
    }

    fn complete<'a>(
        &'a self,
        code: &'a str,
        pkce_verifier: &'a str,
    ) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async move {
            let reply: TokenReply = self
                .http
                .post(format!("{}/login/oauth/access_token", self.web))
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("client_secret", self.client_secret.as_str()),
                    ("code", code),
                    ("redirect_uri", self.callback.as_str()),
                    ("code_verifier", pkce_verifier),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            self.identify(reply.into_token("sign-in")?).await
        })
    }

    fn device_start(&self) -> BoxFuture<'_, Result<DeviceCode>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct Reply {
                device_code: Option<String>,
                user_code: Option<String>,
                verification_uri: Option<String>,
                interval: Option<u64>,
                expires_in: Option<u64>,
                error: Option<String>,
                error_description: Option<String>,
            }
            let r: Reply = self
                .http
                .post(format!("{}/login/device/code", self.web))
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    (
                        "scope",
                        if self.orgs_now().is_empty() {
                            ""
                        } else {
                            "read:org"
                        },
                    ),
                ])
                .send()
                .await?
                .json()
                .await?;
            match (r.device_code, r.user_code, r.verification_uri) {
                (Some(device_code), Some(user_code), Some(verification_uri)) => Ok(DeviceCode {
                    device_code,
                    user_code,
                    verification_uri,
                    interval: r.interval.unwrap_or(5).max(1),
                    expires_in: r.expires_in.unwrap_or(900),
                }),
                _ if r.error.as_deref() == Some("device_flow_disabled") => bail!(
                    "this server's GitHub app does not permit signing in with a code (the server \
                     administrator must enable Device Flow in the app's settings)"
                ),
                _ => bail!(
                    "GitHub rejected the request for a sign-in code: {}",
                    r.error_description.or(r.error).unwrap_or_default()
                ),
            }
        })
    }

    fn device_poll<'a>(&'a self, device_code: &'a str) -> BoxFuture<'a, Result<DevicePoll>> {
        Box::pin(async move {
            let reply: TokenReply = self
                .http
                .post(format!("{}/login/oauth/access_token", self.web))
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("device_code", device_code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send()
                .await?
                .json()
                .await?;
            match reply.error.as_deref() {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown),
                Some("expired_token") => bail!("the code expired: sign in again"),
                Some("access_denied") => bail!("the sign-in was cancelled on GitHub"),
                _ => Ok(DevicePoll::Done(
                    self.identify(reply.into_token("sign-in")?).await?,
                )),
            }
        })
    }

    fn with_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async move {
            // With organizations, the token is kept (memberships are
            // rechecked): only one that can do no more than that.
            let orgs = !self.orgs_now().is_empty();
            if orgs {
                self.only_reading(token.trim()).await?;
            }
            let token = GhToken::lasting(token.trim());
            self.identify(token).await.map_err(|e| {
                if orgs {
                    e.context("a token requires the read:user and read:org scopes")
                } else {
                    e
                }
            })
        })
    }

    fn recheck<'a>(
        &'a self,
        token: &'a GhToken,
    ) -> BoxFuture<'a, (Vec<OrgCheck>, Option<GhToken>)> {
        Box::pin(self.recheck_with(token))
    }

    fn orgs(&self) -> Vec<Org> {
        self.orgs_now()
    }

    fn set_orgs(&self, orgs: Vec<Org>) {
        *self
            .orgs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = orgs;
    }

    fn find_org<'a>(&'a self, login: &'a str) -> BoxFuture<'a, Result<Org>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct O {
                id: u64,
                login: String,
            }
            let r = self
                .http
                .get(format!("{}/orgs/{login}", self.api))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send()
                .await?;
            if r.status() == reqwest::StatusCode::NOT_FOUND {
                bail!("GitHub has no organization {login}");
            }
            let o: O = r.error_for_status()?.json().await?;
            Ok(Org {
                id: o.id,
                login: o.login,
            })
        })
    }

    fn find_user<'a>(
        &'a self,
        login: &'a str,
        token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<Org>>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct U {
                id: u64,
                login: String,
                #[serde(rename = "type")]
                kind: String,
            }
            let server = std::fs::read_to_string(&self.lookup_token)
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            // The account's token, then the server's, then none (GitHub
            // allows 60 lookups an hour without one).
            let tokens: Vec<Option<&str>> = [token, server.as_deref(), None]
                .into_iter()
                .filter(|t| t.is_none_or(|t| !t.is_empty()))
                .collect();
            let mut answer = None;
            for t in tokens {
                let mut req = self
                    .http
                    .get(format!("{}/users/{login}", self.api))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28");
                if let Some(t) = t {
                    req = req.bearer_auth(t);
                }
                let r = req.send().await?;
                // A rejected or exhausted token: try the next way.
                if t.is_some()
                    && matches!(
                        r.status(),
                        reqwest::StatusCode::UNAUTHORIZED
                            | reqwest::StatusCode::FORBIDDEN
                            | reqwest::StatusCode::TOO_MANY_REQUESTS
                    )
                {
                    continue;
                }
                answer = Some(r);
                break;
            }
            let Some(r) = answer else {
                bail!("GitHub rejected the lookup");
            };
            if r.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let u: U = r.error_for_status()?.json().await?;
            // Organizations are listed as users too.
            Ok((u.kind == "User").then_some(Org {
                id: u.id,
                login: u.login,
            }))
        })
    }

    fn check_org_token<'a>(
        &'a self,
        token: &'a str,
        org: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct U {
                login: String,
            }
            #[derive(Deserialize)]
            struct M {
                state: String,
                role: String,
            }
            let get = |path: String| {
                self.http
                    .get(format!("{}{path}", self.api))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .bearer_auth(token)
                    .send()
            };
            let r = get("/user".into()).await?;
            if r.status() == reqwest::StatusCode::UNAUTHORIZED {
                bail!("GitHub rejects this token");
            }
            let login = r.error_for_status()?.json::<U>().await?.login;
            let r = get(format!("/user/memberships/orgs/{org}")).await?;
            if !r.status().is_success() {
                bail!(
                    "@{login}, whose token this is, is not a member of {org}, or the token cannot read the membership"
                );
            }
            let m: M = r.json().await?;
            if m.state != "active" || m.role != "admin" {
                bail!(
                    "@{login}, whose token this is, is not an owner of {org}: inviting members requires an owner's token"
                );
            }
            Ok(login)
        })
    }

    fn invite_to_org<'a>(
        &'a self,
        token: &'a str,
        org: &'a str,
        invitee: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let body = if invitee.contains('@') {
                serde_json::json!({ "email": invitee, "role": "direct_member" })
            } else {
                let user = self
                    .find_user(invitee, Some(token))
                    .await?
                    .ok_or_else(|| anyhow!("GitHub has no user @{invitee}"))?;
                serde_json::json!({ "invitee_id": user.id, "role": "direct_member" })
            };
            let r = self
                .http
                .post(format!("{}/orgs/{org}/invitations", self.api))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .bearer_auth(token)
                .json(&body)
                .send()
                .await?;
            if r.status().is_success() {
                return Ok(());
            }
            #[derive(Deserialize, Default)]
            struct E {
                #[serde(default)]
                message: String,
                #[serde(default)]
                errors: Vec<serde_json::Value>,
            }
            let status = r.status();
            let e: E = r.json().await.unwrap_or_default();
            let detail = e
                .errors
                .iter()
                .filter_map(|x| x.get("message").and_then(|m| m.as_str()))
                .collect::<Vec<_>>()
                .join("; ");
            bail!(
                "GitHub rejected the invitation ({status}): {}",
                if detail.is_empty() { e.message } else { detail }
            )
        })
    }
}

/// The token was rejected (expired or revoked): GitHub says so for every
/// organization alike.
fn rejected(checks: &[OrgCheck]) -> bool {
    checks.iter().any(|c| c.membership == Membership::BadToken)
}

/// Whether checks found a membership that lets one sign in: the
/// memberships, or why not, in words for the user.
fn may_sign_in(checks: &[OrgCheck]) -> std::result::Result<Vec<OrgCheck>, String> {
    let member: Vec<OrgCheck> = checks
        .iter()
        .filter(|c| c.membership == Membership::Member)
        .cloned()
        .collect();
    if !member.is_empty() {
        return Ok(member);
    }
    let why: Vec<&str> = checks
        .iter()
        .filter_map(|c| match &c.membership {
            Membership::NotMember(why) => Some(why.as_str()),
            _ => None,
        })
        .collect();
    if why.len() < checks.len() {
        return Err("could not check organization membership; try again".into());
    }
    Err(why.join("; "))
}

/// For tests: "signs in" whoever the code names. The authorize URL points
/// straight back at the server's callback with `code=<id>:<login>`.
/// Re-checks go by the stored token: `gone` (not a member), `expired`
/// (rejected, can't be renewed), `renewable` (renewed to `renewed`);
/// anything else is a member.
#[derive(Default)]
pub struct Fake {
    pub callback: String,
    /// Logins refused at sign-in (as if not in the organisation).
    pub refuse: Vec<String>,
    /// The server's organizations; none: as if one.
    pub orgs: std::sync::RwLock<Vec<Org>>,
    /// Logins signed in as owners of every organization.
    pub owners: Vec<String>,
    /// Invitations sent to GitHub: (organization, invitee).
    pub invited: std::sync::Mutex<Vec<(String, String)>>,
}

impl Fake {
    /// The organizations checked: one with ID 0 when there are none, so that
    /// re-checks test the same either way.
    fn checked(&self) -> Vec<u64> {
        let orgs = self
            .orgs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if orgs.is_empty() {
            vec![0]
        } else {
            orgs.iter().map(|o| o.id).collect()
        }
    }

    fn all(&self, membership: &Membership) -> Vec<OrgCheck> {
        self.checked()
            .into_iter()
            .map(|org| OrgCheck {
                org,
                membership: membership.clone(),
                owner: false,
            })
            .collect()
    }
}

impl Provider for Fake {
    fn authorize_url(&self, state: &str, _pkce: &str) -> String {
        format!("{}?state={state}&code=", self.callback)
    }

    fn complete<'a>(&'a self, code: &'a str, _v: &'a str) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async move {
            let (id, login) = code.split_once(':').ok_or_else(|| anyhow!("bad code"))?;
            if self.refuse.iter().any(|r| r == login) {
                bail!("@{login} is not a member");
            }
            Ok(Identity {
                account: Account {
                    id: id.parse()?,
                    login: login.into(),
                    ..Default::default()
                },
                token: None,
                orgs: self
                    .orgs()
                    .into_iter()
                    .map(|o| OrgCheck {
                        org: o.id,
                        membership: Membership::Member,
                        owner: self.owners.iter().any(|w| w == login),
                    })
                    .collect(),
            })
        })
    }

    /// `gone`: a member of none; `expired`: rejected; `renewable`: renewed;
    /// `member-of:1,2`: a member of those organizations (by ID) only;
    /// anything else: a member of all.
    fn recheck<'a>(
        &'a self,
        token: &'a GhToken,
    ) -> BoxFuture<'a, (Vec<OrgCheck>, Option<GhToken>)> {
        Box::pin(async move {
            match token.access.as_str() {
                "gone" => (
                    self.all(&Membership::NotMember("not a member".into())),
                    None,
                ),
                "expired" => (self.all(&Membership::BadToken), None),
                "renewable" => (
                    self.all(&Membership::Member),
                    Some(GhToken::lasting("renewed")),
                ),
                t => match t.strip_prefix("member-of:") {
                    Some(ids) => {
                        let ids: Vec<u64> = ids.split(',').filter_map(|i| i.parse().ok()).collect();
                        let checks = self
                            .checked()
                            .into_iter()
                            .map(|org| OrgCheck {
                                org,
                                membership: if ids.contains(&org) {
                                    Membership::Member
                                } else {
                                    Membership::NotMember(format!("not a member of {org}"))
                                },
                                owner: false,
                            })
                            .collect();
                        (checks, None)
                    }
                    None => (self.all(&Membership::Member), None),
                },
            }
        })
    }

    fn orgs(&self) -> Vec<Org> {
        self.orgs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_orgs(&self, orgs: Vec<Org>) {
        *self
            .orgs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = orgs;
    }

    /// Any login: its ID is the sum of its bytes.
    fn find_user<'a>(
        &'a self,
        login: &'a str,
        _token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<Org>>> {
        Box::pin(async move {
            // Logins starting with "nobody" don't exist; others get an ID
            // from their bytes, above those the tests sign in with.
            Ok((!login.starts_with("nobody")).then(|| Org {
                id: 1_000_000 + login.bytes().map(u64::from).sum::<u64>(),
                login: login.into(),
            }))
        })
    }

    fn check_org_token<'a>(
        &'a self,
        token: &'a str,
        _org: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            match token.strip_prefix("owner:") {
                Some(login) => Ok(login.to_string()),
                None => bail!("not an owner's token"),
            }
        })
    }

    fn invite_to_org<'a>(
        &'a self,
        _token: &'a str,
        org: &'a str,
        invitee: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if invitee.starts_with("refused") {
                bail!("GitHub rejected the invitation (422): already a member");
            }
            if let Ok(mut sent) = self.invited.lock() {
                sent.push((org.to_string(), invitee.to_string()));
            }
            Ok(())
        })
    }

    fn find_org<'a>(&'a self, login: &'a str) -> BoxFuture<'a, Result<Org>> {
        Box::pin(async move {
            Ok(Org {
                id: login.bytes().map(u64::from).sum(),
                login: login.into(),
            })
        })
    }

    /// The code is `FAKE-CODE`; the sign-in finishes at once, as account
    /// 4242, `coder`.
    fn device_start(&self) -> BoxFuture<'_, Result<DeviceCode>> {
        Box::pin(async {
            Ok(DeviceCode {
                device_code: "4242:coder".into(),
                user_code: "FAKE-CODE".into(),
                verification_uri: "https://github.com/login/device".into(),
                interval: 1,
                expires_in: 60,
            })
        })
    }

    fn device_poll<'a>(&'a self, device_code: &'a str) -> BoxFuture<'a, Result<DevicePoll>> {
        Box::pin(async move { Ok(DevicePoll::Done(self.complete(device_code, "").await?)) })
    }

    /// A token names its account as a code does: `ID:LOGIN`.
    fn with_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<Identity>> {
        self.complete(token, "")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::extract::Form;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use std::collections::HashMap;

    /// A stand-in for GitHub: refresh token `r-good` renews to `fresh`;
    /// tokens `good` and `fresh` are members, `gone` isn't, the rest are
    /// rejected (401).
    async fn fake_github() -> GitHub {
        async fn token(Form(f): Form<HashMap<String, String>>) -> axum::Json<serde_json::Value> {
            // The device flow: the device code says how it goes.
            if f.get("grant_type").map(String::as_str)
                == Some("urn:ietf:params:oauth:grant-type:device_code")
            {
                return axum::Json(match f.get("device_code").map(String::as_str) {
                    Some("pending") => serde_json::json!({"error": "authorization_pending"}),
                    Some("slow") => serde_json::json!({"error": "slow_down"}),
                    Some("ok") => serde_json::json!({"access_token": "good"}),
                    _ => serde_json::json!({"error": "access_denied"}),
                });
            }
            let ok = f.get("grant_type").map(String::as_str) == Some("refresh_token")
                && f.get("refresh_token").map(String::as_str) == Some("r-good")
                && f.get("client_secret").map(String::as_str) == Some("secret");
            axum::Json(if ok {
                serde_json::json!({"access_token": "fresh", "refresh_token": "r-next", "expires_in": 28800})
            } else {
                serde_json::json!({"error": "bad_refresh_token", "error_description": "The refresh token passed is incorrect or expired."})
            })
        }
        async fn membership(h: HeaderMap) -> (StatusCode, String) {
            match h.get("authorization").and_then(|v| v.to_str().ok()) {
                Some("Bearer good" | "Bearer fresh") => (
                    StatusCode::OK,
                    r#"{"state":"active","role":"admin"}"#.into(),
                ),
                Some("Bearer gone") => (StatusCode::NOT_FOUND, r#"{"message":"Not Found"}"#.into()),
                _ => (
                    StatusCode::UNAUTHORIZED,
                    r#"{"message":"Bad credentials"}"#.into(),
                ),
            }
        }
        async fn device_code() -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({
                "device_code": "ok", "user_code": "WDJB-MJHT",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900, "interval": 5
            }))
        }
        async fn user(h: HeaderMap) -> axum::response::Response {
            use axum::response::IntoResponse;
            let ann = r#"{"id":7,"login":"ann","name":null}"#;
            // What GitHub says a classic token may do (a fine-grained one,
            // "fine", says nothing).
            let scopes = |s: &'static str| (StatusCode::OK, [("x-oauth-scopes", s)], ann);
            match h.get("authorization").and_then(|v| v.to_str().ok()) {
                Some("Bearer good" | "Bearer gone") => {
                    scopes("read:org, read:user").into_response()
                }
                Some("Bearer broad") => scopes("repo, read:org").into_response(),
                Some("Bearer fine") => (StatusCode::OK, ann).into_response(),
                _ => (StatusCode::UNAUTHORIZED, r#"{"message":"Bad credentials"}"#).into_response(),
            }
        }
        let router = axum::Router::new()
            .route("/login/device/code", post(device_code))
            .route("/user", get(user))
            .route("/login/oauth/access_token", post(token))
            .route("/user/memberships/orgs/lab", get(membership))
            .route(
                "/users/{login}",
                get(
                    |axum::extract::Path(login): axum::extract::Path<String>,
                     h: axum::http::HeaderMap| async move {
                        let auth = h
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        match (auth, login.as_str()) {
                            ("", _) => (StatusCode::FORBIDDEN, "{}".to_string()),
                            ("Bearer good", "octo") => (
                                StatusCode::OK,
                                r#"{"id":583231,"login":"octocat","type":"User"}"#.into(),
                            ),
                            ("Bearer good", "lab") => (
                                StatusCode::OK,
                                r#"{"id":1,"login":"lab","type":"Organization"}"#.into(),
                            ),
                            ("Bearer good", _) => (StatusCode::NOT_FOUND, "{}".into()),
                            _ => (StatusCode::UNAUTHORIZED, "{}".into()),
                        }
                    },
                ),
            )
            // Another organization, of which no one is a member.
            .route(
                "/user/memberships/orgs/other",
                get(|| async { (StatusCode::NOT_FOUND, r#"{"message":"Not Found"}"#) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        GitHub {
            client_id: "id".into(),
            client_secret: "secret".into(),
            orgs: std::sync::RwLock::new(vec![Org {
                id: 1,
                login: "lab".into(),
            }]),
            callback: String::new(),
            lookup_token: std::env::temp_dir().join(format!("rs-lookup-{}", rand_suffix())),
            http: reqwest::Client::new(),
            web: base.clone(),
            api: base,
        }
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        u64::from(std::process::id()) * 1000 + N.fetch_add(1, Ordering::Relaxed)
    }

    #[tokio::test]
    async fn users_are_looked_up_with_the_first_token_that_works() {
        let gh = fake_github().await;
        // Without a token, the mock refuses (GitHub's hourly limit).
        assert!(gh.find_user("octo", None).await.is_err());
        // The account's token works.
        let u = gh.find_user("octo", Some("good")).await.unwrap().unwrap();
        assert_eq!((u.id, u.login.as_str()), (583231, "octocat"));
        // A rejected one falls back to the server's.
        assert!(gh.find_user("octo", Some("bad")).await.is_err());
        std::fs::write(&gh.lookup_token, "good\n").unwrap();
        assert!(gh.find_user("octo", Some("bad")).await.unwrap().is_some());
        // Unknown users and organizations are none.
        assert!(
            gh.find_user("nobody", Some("good"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(gh.find_user("lab", Some("good")).await.unwrap().is_none());
        let _ = std::fs::remove_file(&gh.lookup_token);
    }

    fn token(access: &str, refresh: Option<&str>, expires_in_ms: Option<i64>) -> GhToken {
        GhToken {
            access: access.into(),
            refresh: refresh.map(String::from),
            expires_ms: expires_in_ms.map(|d| crate::db::now_ms() + d),
        }
    }

    #[tokio::test]
    async fn signs_in_with_a_code_or_a_token() {
        let gh = fake_github().await;
        let code = gh.device_start().await.unwrap();
        assert_eq!(code.user_code, "WDJB-MJHT");
        assert_eq!(code.device_code, "ok");
        assert!(matches!(
            gh.device_poll("pending").await.unwrap(),
            DevicePoll::Pending
        ));
        assert!(matches!(
            gh.device_poll("slow").await.unwrap(),
            DevicePoll::SlowDown
        ));
        let DevicePoll::Done(id) = gh.device_poll("ok").await.unwrap() else {
            panic!("not signed in");
        };
        assert_eq!(id.account.login, "ann");
        // Kept for the organisation's membership checks.
        assert_eq!(id.token.unwrap().access, "good");
        let e = gh.device_poll("no").await.err().unwrap();
        assert!(format!("{e:#}").contains("cancelled"), "{e:#}");

        let id = gh.with_token("good").await.unwrap();
        assert_eq!(id.account.id, 7);
        let e = gh.with_token("gone").await.err().unwrap();
        assert!(format!("{e:#}").contains("not a member of lab"), "{e:#}");
        assert!(format!("{e:#}").contains("read:org"), "{e:#}");
        assert!(gh.with_token("nonsense").await.is_err());
        // Kept (an organisation is set): only a token that can just read.
        let e = gh.with_token("broad").await.err().unwrap();
        assert!(format!("{e:#}").contains("repo"), "{e:#}");
        assert!(gh.with_token("fine").await.is_err());
    }

    /// With two organizations, a member of one signs in (its owner role
    /// read); one of neither is told, for each, why not.
    #[tokio::test]
    async fn any_organization_lets_one_sign_in() {
        let gh = fake_github().await;
        gh.set_orgs(vec![
            Org {
                id: 1,
                login: "lab".into(),
            },
            Org {
                id: 2,
                login: "other".into(),
            },
        ]);
        let id = gh.with_token("good").await.unwrap();
        assert_eq!(
            id.orgs,
            [OrgCheck {
                org: 1,
                membership: Membership::Member,
                owner: true,
            }]
        );
        assert!(id.token.is_some(), "kept for the re-checks");
        let e = format!("{:#}", gh.with_token("gone").await.err().unwrap());
        assert!(
            e.contains("not a member of lab") && e.contains("not a member of other"),
            "{e}"
        );
        // No organization: anyone, and no token kept.
        gh.set_orgs(vec![]);
        let id = gh.with_token("gone").await.unwrap();
        assert!(id.token.is_none() && id.orgs.is_empty());
    }

    /// A re-check of the one organization, `lab`: its finding.
    async fn recheck_lab(gh: &GitHub, t: &GhToken) -> (Membership, Option<GhToken>) {
        let (checks, renewed) = gh.recheck_with(t).await;
        let [one] = <[OrgCheck; 1]>::try_from(checks).unwrap();
        (one.membership, renewed)
    }

    #[tokio::test]
    async fn rechecks_renew_expiring_tokens_and_tell_bad_tokens_from_leaving() {
        let gh = fake_github().await;
        let hour = 3_600_000;

        // A lasting, valid token: a member, nothing renewed.
        assert_eq!(
            recheck_lab(&gh, &token("good", None, None)).await,
            (Membership::Member, None)
        );

        // Expired by the clock: renewed first, then checked with the new one.
        let (m, renewed) = recheck_lab(&gh, &token("stale", Some("r-good"), Some(-hour))).await;
        assert_eq!(m, Membership::Member);
        let renewed = renewed.unwrap();
        assert_eq!(
            (renewed.access.as_str(), renewed.refresh.as_deref()),
            ("fresh", Some("r-next"))
        );
        assert!(renewed.expires_ms.unwrap() > crate::db::now_ms() + 7 * hour);

        // Not due yet, but GitHub rejects it: renewed once, then a member.
        let (m, renewed) =
            recheck_lab(&gh, &token("revoked", Some("r-good"), Some(5 * hour))).await;
        assert_eq!(
            (m, renewed.map(|t| t.access)),
            (Membership::Member, Some("fresh".into()))
        );

        // Rejected and can't be renewed: a bad token, never "not a member".
        assert_eq!(
            recheck_lab(&gh, &token("revoked", None, None)).await,
            (Membership::BadToken, None)
        );
        assert_eq!(
            recheck_lab(&gh, &token("stale", Some("r-dead"), Some(-hour))).await,
            (Membership::BadToken, None)
        );

        // Actually gone from the organisation: still ends access.
        assert!(matches!(
            recheck_lab(&gh, &token("gone", None, None)).await,
            (Membership::NotMember(_), None)
        ));
    }
}
