//! Sign-in with GitHub (OAuth web flow, PKCE), optionally limited to the
//! members of one organisation.
//!
//! The server runs the whole flow: the client secret never leaves it, and
//! the device only ever sees a session token for itself. With an
//! organisation configured, membership is checked at every sign-in and
//! re-checked periodically with the stored token (scope `read:org` only).
//!
//! GitHub may issue expiring tokens (8 hours, with a refresh token lasting
//! months; an app setting). The re-check renews such a token when it has
//! expired or GitHub rejects it, and hands the new one back to be stored.

use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use remotesync_coord::proto::Account;
use serde::Deserialize;
use sha2::Digest;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Who someone is, and a token to re-check their membership later.
pub struct Identity {
    pub account: Account,
    pub token: Option<GhToken>,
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
    /// Re-checks membership with a stored token, renewing it first if it
    /// has expired (or on a rejection). Returns the renewed token, if any,
    /// to be stored in place of the old one.
    fn recheck<'a>(&'a self, token: &'a GhToken) -> BoxFuture<'a, (Membership, Option<GhToken>)>;
    /// The organisation sign-in is limited to, if any.
    fn org(&self) -> Option<&str>;
    /// Starts a device sign-in (a code to enter on GitHub).
    fn device_start(&self) -> BoxFuture<'_, Result<DeviceCode>> {
        Box::pin(async { bail!("signing in with a code isn't available on this server") })
    }
    /// Asks whether the device sign-in `device_code` is done.
    fn device_poll<'a>(&'a self, _device_code: &'a str) -> BoxFuture<'a, Result<DevicePoll>> {
        Box::pin(async { bail!("signing in with a code isn't available on this server") })
    }
    /// Signs in whoever `token` (a GitHub token) belongs to.
    fn with_token<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async { bail!("signing in with a token isn't available on this server") })
    }
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

pub struct GitHub {
    client_id: String,
    client_secret: String,
    org: Option<String>,
    callback: String,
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
                "GitHub refused the {what}: {}",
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
            org: cfg.org.clone(),
            callback,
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
    async fn recheck_with(&self, token: &GhToken) -> (Membership, Option<GhToken>) {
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
        let m = self.membership(&current.access).await;
        if m != Membership::BadToken || renewed.is_some() {
            return (m, renewed);
        }
        // Rejected, not yet renewed: once more with a renewed token.
        let Some(refresh) = &token.refresh else {
            return (m, None);
        };
        match self.renew(refresh).await {
            Ok(t) => {
                let m = self.membership(&t.access).await;
                (m, Some(t))
            }
            Err(e) => {
                log::warn!("renewing a GitHub token: {e:#}");
                (Membership::BadToken, None)
            }
        }
    }

    /// Who `token` is, if they may sign in (the organisation's member, when
    /// there is one). The token is kept only for the hourly membership
    /// checks, so only with an organisation.
    async fn identify(&self, token: GhToken) -> Result<Identity> {
        let account = self.user(&token.access).await?;
        match self.membership(&token.access).await {
            Membership::Member => {}
            Membership::NotMember(why) => bail!("@{}: {why}", account.login),
            Membership::BadToken | Membership::Unknown => {
                bail!("couldn't check organisation membership; try again")
            }
        }
        Ok(Identity {
            account,
            token: self.org.is_some().then_some(token),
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
            bail!("GitHub doesn't take that token");
        }
        let Some(scopes) = r.headers().get("x-oauth-scopes") else {
            bail!(
                "use a classic token with only the read:user and read:org scopes: this server \
                 keeps it to recheck your organisation membership"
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
                "that token can do more than RemoteSync needs ({}): this server keeps it, so make \
                 one with only read:user and read:org",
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

    async fn membership(&self, token: &str) -> Membership {
        let Some(org) = &self.org else {
            return Membership::Member;
        };
        let url = format!("{}/user/memberships/orgs/{org}", self.api);
        let r = match self.api(token, &url).await {
            Ok(r) => r,
            Err(e) => {
                log::warn!("membership check: {e:#}");
                return Membership::Unknown;
            }
        };
        let status = r.status();
        let body = r.text().await.unwrap_or_default();
        #[derive(Deserialize, Default)]
        struct M {
            #[serde(default)]
            state: String,
            #[serde(default)]
            message: String,
        }
        let m: M = serde_json::from_str(&body).unwrap_or_default();
        if status.is_success() && m.state == "active" {
            return Membership::Member;
        }
        log::info!("membership of {org}: GitHub said {status}: {}", body.trim());
        let why = if status.is_success() && m.state == "pending" {
            format!(
                "your invitation to {org} isn't accepted yet: accept it on GitHub, then sign in again"
            )
        } else if m.message.contains("OAuth App access restrictions") {
            format!(
                "{org} restricts third-party apps and hasn't approved this one: an owner approves it \
                 (Organization settings → Third-party access), then sign in again"
            )
        } else if status.as_u16() == 401 {
            // Bad credentials: the token expired or was revoked. Says
            // nothing about membership.
            return Membership::BadToken;
        } else if matches!(status.as_u16(), 403 | 404) {
            format!("not a member of {org}")
        } else {
            return Membership::Unknown;
        };
        Membership::NotMember(why)
    }
}

impl Provider for GitHub {
    fn authorize_url(&self, state: &str, pkce_challenge: &str) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.callback)
            .append_pair("scope", if self.org.is_some() { "read:org" } else { "" })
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
                    ("scope", if self.org.is_some() { "read:org" } else { "" }),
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
                    "this server's GitHub app doesn't allow signing in with a code (its \
                     administrator turns on Device Flow in the app's settings)"
                ),
                _ => bail!(
                    "GitHub refused a sign-in code: {}",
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
            // With an organisation, the token is kept (membership is
            // rechecked hourly): only one that can do no more than that.
            if self.org.is_some() {
                self.only_reading(token.trim()).await?;
            }
            let token = GhToken::lasting(token.trim());
            self.identify(token).await.map_err(|e| {
                if self.org.is_some() {
                    e.context("a token needs the read:user and read:org scopes")
                } else {
                    e
                }
            })
        })
    }

    fn recheck<'a>(&'a self, token: &'a GhToken) -> BoxFuture<'a, (Membership, Option<GhToken>)> {
        Box::pin(self.recheck_with(token))
    }

    fn org(&self) -> Option<&str> {
        self.org.as_deref()
    }
}

/// For tests: "signs in" whoever the code names. The authorize URL points
/// straight back at the server's callback with `code=<id>:<login>`.
/// Re-checks go by the stored token: `gone` (not a member), `expired`
/// (rejected, can't be renewed), `renewable` (renewed to `renewed`);
/// anything else is a member.
pub struct Fake {
    pub callback: String,
    /// Logins refused at sign-in (as if not in the organisation).
    pub refuse: Vec<String>,
}

impl Provider for Fake {
    fn authorize_url(&self, state: &str, _pkce: &str) -> String {
        format!("{}?state={state}&code=", self.callback)
    }

    fn complete<'a>(&'a self, code: &'a str, _v: &'a str) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async move {
            let (id, login) = code.split_once(':').ok_or_else(|| anyhow!("bad code"))?;
            if self.refuse.iter().any(|r| r == login) {
                bail!("@{login} isn't a member");
            }
            Ok(Identity {
                account: Account {
                    id: id.parse()?,
                    login: login.into(),
                    ..Default::default()
                },
                token: None,
            })
        })
    }

    fn recheck<'a>(&'a self, token: &'a GhToken) -> BoxFuture<'a, (Membership, Option<GhToken>)> {
        Box::pin(async move {
            match token.access.as_str() {
                "gone" => (Membership::NotMember("not a member".into()), None),
                "expired" => (Membership::BadToken, None),
                "renewable" => (Membership::Member, Some(GhToken::lasting("renewed"))),
                _ => (Membership::Member, None),
            }
        })
    }

    fn org(&self) -> Option<&str> {
        None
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
                Some("Bearer good" | "Bearer fresh") => {
                    (StatusCode::OK, r#"{"state":"active"}"#.into())
                }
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
            .route("/user/memberships/orgs/lab", get(membership));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        GitHub {
            client_id: "id".into(),
            client_secret: "secret".into(),
            org: Some("lab".into()),
            callback: String::new(),
            http: reqwest::Client::new(),
            web: base.clone(),
            api: base,
        }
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

    #[tokio::test]
    async fn rechecks_renew_expiring_tokens_and_tell_bad_tokens_from_leaving() {
        let gh = fake_github().await;
        let hour = 3_600_000;

        // A lasting, valid token: a member, nothing renewed.
        assert_eq!(
            gh.recheck_with(&token("good", None, None)).await,
            (Membership::Member, None)
        );

        // Expired by the clock: renewed first, then checked with the new one.
        let (m, renewed) = gh
            .recheck_with(&token("stale", Some("r-good"), Some(-hour)))
            .await;
        assert_eq!(m, Membership::Member);
        let renewed = renewed.unwrap();
        assert_eq!(
            (renewed.access.as_str(), renewed.refresh.as_deref()),
            ("fresh", Some("r-next"))
        );
        assert!(renewed.expires_ms.unwrap() > crate::db::now_ms() + 7 * hour);

        // Not due yet, but GitHub rejects it: renewed once, then a member.
        let (m, renewed) = gh
            .recheck_with(&token("revoked", Some("r-good"), Some(5 * hour)))
            .await;
        assert_eq!(
            (m, renewed.map(|t| t.access)),
            (Membership::Member, Some("fresh".into()))
        );

        // Rejected and can't be renewed: a bad token, never "not a member".
        assert_eq!(
            gh.recheck_with(&token("revoked", None, None)).await,
            (Membership::BadToken, None)
        );
        assert_eq!(
            gh.recheck_with(&token("stale", Some("r-dead"), Some(-hour)))
                .await,
            (Membership::BadToken, None)
        );

        // Actually gone from the organisation: still ends access.
        assert!(matches!(
            gh.recheck_with(&token("gone", None, None)).await,
            (Membership::NotMember(_), None)
        ));
    }
}
