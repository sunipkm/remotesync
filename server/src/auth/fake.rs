//! A stand-in for GitHub, for tests.

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::Account;

use super::{
    BoxFuture, DeviceCode, DevicePoll, GhToken, Identity, Membership, Org, OrgCheck, Provider,
};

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
