//! Requests to invite someone into an organization, and their approval.

use std::collections::HashMap;

use anyhow::{Result, bail};
use remotesync_coord::proto::Account;

use super::{Db, LAST_REQUEST, META, REQUESTS, RequestRec, RequestRecState, all, get, now_ms, put};

/// How long an undecided request waits, and a decided one is listed to
/// the member who asked.
pub const REQUEST_DAYS: i64 = 30;

/// What came of a decision on a request.
#[derive(Debug, Clone)]
pub struct Decided {
    pub org: u64,
    pub from: u64,
    pub invitee: String,
}

impl Db {
    /// Records a member's request to invite `invitee` to `org`.
    pub fn add_request(&self, org: u64, from: u64, invitee: &str) -> Result<u64> {
        self.write(|w| {
            let mut requests = w.open_table(REQUESTS)?;
            let waiting = all::<RequestRec>(&requests)?.into_iter().any(|(_, r)| {
                r.org == org
                    && r.state == RequestRecState::Pending
                    && r.invitee.eq_ignore_ascii_case(invitee)
            });
            if waiting {
                bail!("{invitee} is already waiting for approval");
            }
            let mut meta = w.open_table(META)?;
            let id = get::<u64>(&meta, LAST_REQUEST)?.unwrap_or(0) + 1;
            put(&mut meta, LAST_REQUEST, &id)?;
            put(
                &mut requests,
                &id.to_string(),
                &RequestRec {
                    org,
                    from,
                    invitee: invitee.to_string(),
                    created_ms: now_ms(),
                    state: RequestRecState::Pending,
                    decided_ms: 0,
                },
            )?;
            Ok(id)
        })
    }

    /// `by` approves or declines request `id`. The first decision holds:
    /// a request decided already is refused, naming who decided it.
    pub fn decide(&self, id: u64, by: u64, approve: bool) -> Result<Decided> {
        let mut decided_by = None;
        let out = self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let key = id.to_string();
            let Some(mut r) = get::<RequestRec>(&t, &key)? else {
                bail!("no such request");
            };
            match &r.state {
                RequestRecState::Pending => {}
                RequestRecState::Sent { by } | RequestRecState::Failed { by, .. } => {
                    decided_by = Some((true, *by));
                    return Ok(None);
                }
                RequestRecState::Declined { by } => {
                    decided_by = Some((false, *by));
                    return Ok(None);
                }
                RequestRecState::Expired => bail!("the request expired"),
            }
            r.state = if approve {
                RequestRecState::Sent { by }
            } else {
                RequestRecState::Declined { by }
            };
            r.decided_ms = now_ms();
            put(&mut t, &key, &r)?;
            Ok(Some(Decided {
                org: r.org,
                from: r.from,
                invitee: r.invitee,
            }))
        })?;
        match (out, decided_by) {
            (Some(d), _) => Ok(d),
            (None, Some((approved, who))) => {
                let login = self
                    .account(who)?
                    .map_or_else(|| "someone".to_string(), |a| format!("@{}", a.login));
                bail!(
                    "Already {} by {login}",
                    if approved { "approved" } else { "declined" }
                )
            }
            (None, None) => bail!("no such request"),
        }
    }

    /// The organization of request `id`.
    pub fn request_org(&self, id: u64) -> Result<Option<u64>> {
        Ok(self
            .read::<RequestRec>(REQUESTS, &id.to_string())?
            .map(|r| r.org))
    }

    /// An approved request that GitHub refused.
    pub fn request_failed(&self, id: u64, why: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let key = id.to_string();
            if let Some(mut r) = get::<RequestRec>(&t, &key)?
                && let RequestRecState::Sent { by } = r.state
            {
                r.state = RequestRecState::Failed {
                    by,
                    why: why.to_string(),
                };
                put(&mut t, &key, &r)?;
            }
            Ok(())
        })
    }

    /// Expires requests undecided for [`REQUEST_DAYS`], and forgets those
    /// decided longer ago. Returns the expired ones' organizations and the
    /// members who asked.
    pub fn expire_requests(&self) -> Result<Vec<(u64, u64)>> {
        let cutoff = now_ms() - REQUEST_DAYS * 86_400_000;
        self.write(|w| {
            let mut t = w.open_table(REQUESTS)?;
            let mut expired = Vec::new();
            for (k, mut r) in all::<RequestRec>(&t)? {
                if r.state == RequestRecState::Pending && r.created_ms < cutoff {
                    r.state = RequestRecState::Expired;
                    r.decided_ms = now_ms();
                    put(&mut t, &k, &r)?;
                    expired.push((r.org, r.from));
                } else if r.state != RequestRecState::Pending && r.decided_ms < cutoff {
                    t.remove(k.as_str())?;
                }
            }
            Ok(expired)
        })
    }

    /// The requests `account` may decide (pending), and those it asked for.
    pub fn requests_for(
        &self,
        account: u64,
    ) -> Result<(
        Vec<remotesync_coord::proto::InviteRequest>,
        Vec<remotesync_coord::proto::InviteRequest>,
    )> {
        let mut to_decide = Vec::new();
        let mut mine = Vec::new();
        let mut approvers: HashMap<u64, Vec<u64>> = HashMap::new();
        for (k, r) in self.read_all::<RequestRec>(REQUESTS)? {
            let Ok(id) = k.parse::<u64>() else { continue };
            if r.from == account {
                mine.push(self.request_view(id, &r)?);
            }
            if r.state == RequestRecState::Pending && r.from != account {
                let list = match approvers.get(&r.org) {
                    Some(l) => l.clone(),
                    None => {
                        let l = self.approvers(r.org)?;
                        approvers.insert(r.org, l.clone());
                        l
                    }
                };
                if list.contains(&account) {
                    to_decide.push(self.request_view(id, &r)?);
                }
            }
        }
        to_decide.sort_by_key(|r| r.created_ms);
        mine.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
        Ok((to_decide, mine))
    }

    /// The accounts concerned by `org`'s requests: its approvers, and the
    /// members who asked.
    pub fn request_audience(&self, org: u64) -> Result<Vec<u64>> {
        let mut out = self.approvers(org)?;
        for (_, r) in self.read_all::<RequestRec>(REQUESTS)? {
            if r.org == org && !out.contains(&r.from) {
                out.push(r.from);
            }
        }
        Ok(out)
    }

    fn request_view(
        &self,
        id: u64,
        r: &RequestRec,
    ) -> Result<remotesync_coord::proto::InviteRequest> {
        use remotesync_coord::proto::RequestState;
        let who = |id: u64| -> Result<Account> {
            Ok(self.account(id)?.unwrap_or_else(|| Account {
                id,
                login: "a removed account".into(),
                ..Default::default()
            }))
        };
        Ok(remotesync_coord::proto::InviteRequest {
            id,
            org: r.org,
            from: who(r.from)?,
            invitee: r.invitee.clone(),
            created_ms: r.created_ms,
            state: match &r.state {
                RequestRecState::Pending => RequestState::Pending,
                RequestRecState::Sent { by } => RequestState::Sent { by: who(*by)? },
                RequestRecState::Declined { by } => RequestState::Declined { by: who(*by)? },
                RequestRecState::Failed { by, why } => RequestState::Failed {
                    by: who(*by)?,
                    why: why.clone(),
                },
                RequestRecState::Expired => RequestState::Expired,
            },
        })
    }
}
