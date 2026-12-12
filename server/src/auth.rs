//! Sign-in with GitHub (OAuth web flow, PKCE), optionally limited to the
//! members of one organisation.
//!
//! The server runs the whole flow: the client secret never leaves it, and
//! the device only ever sees a session token for itself. With an
//! organisation configured, membership is checked at every sign-in and
//! re-checked periodically with the stored token (scope `read:org` only).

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
    pub token: Option<String>,
}

pub enum Membership {
    Member,
    NotMember,
    /// Couldn't tell (GitHub unreachable); keep the current state.
    Unknown,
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
    fn recheck<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Membership>;
    /// The organisation sign-in is limited to, if any.
    fn org(&self) -> Option<&str>;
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
}

const UA: &str = concat!("remotesync-server/", env!("CARGO_PKG_VERSION"));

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
            .api(token, "https://api.github.com/user")
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(Account {
            id: u.id,
            login: u.login,
            name: u.name,
        })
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
        let url = format!("https://api.github.com/user/memberships/orgs/{org}");
        match self.api(token, &url).await {
            Ok(r) if r.status().is_success() => {
                #[derive(Deserialize)]
                struct M {
                    state: String,
                }
                match r.json::<M>().await {
                    Ok(m) if m.state == "active" => Membership::Member,
                    Ok(_) => Membership::NotMember,
                    Err(_) => Membership::Unknown,
                }
            }
            // 404: not a member (or the org restricts this OAuth app);
            // 401: token revoked.
            Ok(r) if matches!(r.status().as_u16(), 401 | 403 | 404) => Membership::NotMember,
            _ => Membership::Unknown,
        }
    }
}

impl Provider for GitHub {
    fn authorize_url(&self, state: &str, pkce_challenge: &str) -> String {
        let mut u = url::Url::parse("https://github.com/login/oauth/authorize").unwrap();
        u.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.callback)
            .append_pair("scope", if self.org.is_some() { "read:org" } else { "" })
            .append_pair("state", state)
            .append_pair("code_challenge", pkce_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("allow_signup", "false");
        u.into()
    }

    fn complete<'a>(
        &'a self,
        code: &'a str,
        pkce_verifier: &'a str,
    ) -> BoxFuture<'a, Result<Identity>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct Tok {
                access_token: Option<String>,
                error_description: Option<String>,
            }
            let tok: Tok = self
                .http
                .post("https://github.com/login/oauth/access_token")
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
            let token = tok.access_token.ok_or_else(|| {
                anyhow!(
                    "GitHub refused the sign-in: {}",
                    tok.error_description.unwrap_or_default()
                )
            })?;
            let account = self.user(&token).await?;
            match self.membership(&token).await {
                Membership::Member => {}
                Membership::NotMember => bail!(
                    "@{} isn't a member of {} (or the organisation hasn't approved this app)",
                    account.login,
                    self.org.as_deref().unwrap_or("")
                ),
                Membership::Unknown => bail!("couldn't check organisation membership; try again"),
            }
            Ok(Identity {
                account,
                token: self.org.is_some().then_some(token),
            })
        })
    }

    fn recheck<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Membership> {
        Box::pin(self.membership(token))
    }

    fn org(&self) -> Option<&str> {
        self.org.as_deref()
    }
}

/// For tests: "signs in" whoever the code names. The authorize URL points
/// straight back at the server's callback with `code=<id>:<login>`.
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
                    name: None,
                },
                token: None,
            })
        })
    }

    fn recheck<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, Membership> {
        Box::pin(async { Membership::Member })
    }

    fn org(&self) -> Option<&str> {
        None
    }
}
