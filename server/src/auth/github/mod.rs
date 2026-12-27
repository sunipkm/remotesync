//! Sign-in and organizations on GitHub itself (its OAuth and REST APIs).

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_coord::proto::Account;
use serde::Deserialize;

use super::{
    BoxFuture, DeviceCode, DevicePoll, GhToken, Identity, Membership, Org, OrgCheck, Provider,
};

/// Renew this long before the expiry, not to race it.
const RENEW_EARLY_MS: i64 = 5 * 60 * 1000;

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
