//! `remotesync account org …`: the account's GitHub organizations.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};

use crate::Locked;
use crate::cli::OrgCmd;
use crate::node::Node;
use crate::term::outln;

/// `remotesync account org …`.
pub(super) async fn org(node: &Arc<Node>, cmd: OrgCmd) -> Result<()> {
    match cmd {
        OrgCmd::List => list(node),
        OrgCmd::Members { org, query } => members(node, &org, query).await?,
        OrgCmd::Converse { org, login } => {
            let o = find_org(node, &org)?;
            let m = find_member(node, &o, &login).await?;
            node.converse(m.account.id, o.id).await?;
            outln!(
                "You and @{} may now message each other: remotesync msg {} <text>",
                m.account.login,
                m.account.login
            );
        }
        OrgCmd::Invite { org, invitee } => {
            let o = find_org(node, &org)?;
            if node.invite_member(o.id, &invitee).await? {
                outln!(
                    "Requested an invitation of {invitee} to {}. An Admin or Inviter must approve it first.",
                    o.login
                );
            } else {
                outln!("GitHub sent {invitee} an invitation to {}.", o.login);
            }
        }
        OrgCmd::Requests => requests(node),
        OrgCmd::Approve { request } => {
            node.decide(request, true).await?;
            outln!("Approved: GitHub sent the invitation.");
        }
        OrgCmd::Decline { request } => {
            node.decide(request, false).await?;
            outln!("Declined.");
        }
        OrgCmd::Role { org, login, role } => {
            use remotesync_coord::proto::OrgRole;
            let o = find_org(node, &org)?;
            let m = find_member(node, &o, &login).await?;
            let r = match role.as_str() {
                "admin" => Some(OrgRole::Admin),
                "inviter" => Some(OrgRole::Inviter),
                _ => None,
            };
            node.set_role(o.id, m.account.id, r)?;
            outln!("@{}: {role} of {}.", m.account.login, o.login);
        }
        OrgCmd::Set {
            org,
            directory,
            direct,
            invitations,
        } => set(node, &org, directory, direct, invitations)?,
    }
    Ok(())
}

/// The organizations, the user's role in each, and its settings.
fn list(node: &Node) {
    let orgs = node.account.locked().orgs.clone();
    if orgs.is_empty() {
        outln!("This account belongs to no organization on the server.");
    }
    for o in orgs {
        let role = if o.admin {
            "admin"
        } else if o.inviter {
            "inviter"
        } else {
            "member"
        };
        outln!(
            "{}  {role}  directory seen by {}  direct messages {}  invitations {}",
            o.login,
            readers(o.settings.directory_for_admins),
            if o.settings.direct_messages {
                "on"
            } else {
                "by invitation"
            },
            match (o.invites, o.settings.vetted) {
                (false, _) => "off",
                (true, true) => "vetted",
                (true, false) => "open",
            }
        );
        if !o.staff.is_empty() {
            let staff: Vec<String> = o
                .staff
                .iter()
                .map(|m| {
                    format!(
                        "@{} ({})",
                        m.account.login,
                        if m.admin { "admin" } else { "inviter" }
                    )
                })
                .collect();
            outln!("    {}", staff.join(", "));
        }
    }
}

/// The members of `org` whose login or name contains `query`.
async fn members(node: &Arc<Node>, org: &str, query: Option<String>) -> Result<()> {
    let o = find_org(node, org)?;
    let query = query.unwrap_or_default();
    let mut page = 0;
    let mut count = 0usize;
    loop {
        let p = node.directory(o.id, &query, page).await?;
        for m in &p.members {
            let mut tags = Vec::new();
            if m.admin {
                tags.push("admin");
            }
            if m.inviter {
                tags.push("inviter");
            }
            let name = m.account.name.as_deref().unwrap_or("");
            let tags = if tags.is_empty() {
                String::new()
            } else {
                format!("  ({})", tags.join(", "))
            };
            outln!("@{}  {name}{tags}", m.account.login);
        }
        count += p.members.len();
        if !p.more {
            break;
        }
        page += 1;
    }
    if count == 0 {
        outln!("No member found.");
    }
    Ok(())
}

/// The invitation requests: those to decide, and those made here.
fn requests(node: &Node) {
    let (to_decide, mine, orgs) = {
        let st = node.account.locked();
        (
            st.to_decide.clone(),
            st.my_requests.clone(),
            st.orgs.clone(),
        )
    };
    let org_login = |id: u64| {
        orgs.iter()
            .find(|o| o.id == id)
            .map_or_else(|| "?".to_string(), |o| o.login.clone())
    };
    if to_decide.is_empty() && mine.is_empty() {
        outln!("No invitation requests.");
    }
    if !to_decide.is_empty() {
        outln!("To decide (remotesync account org approve|decline <number>):");
    }
    for r in &to_decide {
        outln!(
            "  {}  @{} asks to invite {} to {}",
            r.id,
            r.from.login,
            r.invitee,
            org_login(r.org)
        );
    }
    if !mine.is_empty() {
        outln!("Yours:");
    }
    for r in &mine {
        use remotesync_coord::proto::RequestState as S;
        let state = match &r.state {
            S::Pending => "waiting for approval".to_string(),
            S::Sent { by } => format!("approved by @{}, sent", by.login),
            S::Declined { by } => format!("declined by @{}", by.login),
            S::Failed { by, why } => format!("approved by @{}, but {why}", by.login),
            S::Expired => "expired".to_string(),
        };
        outln!("  {} to {}: {state}", r.invitee, org_login(r.org));
    }
}

/// Changes the settings of `org`.
fn set(
    node: &Node,
    org: &str,
    directory: Option<String>,
    direct: Option<String>,
    invitations: Option<String>,
) -> Result<()> {
    let o = find_org(node, org)?;
    let mut settings = o.settings.clone();
    if directory.is_none() && direct.is_none() && invitations.is_none() {
        bail!(
            "nothing to change: give --directory members|admins, --direct on|invitation or --invitations open|vetted"
        );
    }
    if let Some(d) = &directory {
        settings.directory_for_admins = d == "admins";
    }
    if let Some(d) = &direct {
        settings.direct_messages = d == "on";
    }
    if let Some(i) = &invitations {
        settings.vetted = i == "vetted";
    }
    node.set_org_settings(o.id, settings)?;
    outln!("{}: settings changed.", o.login);
    Ok(())
}

/// The organization the user named (by login, without regard to case).
fn find_org(node: &Node, login: &str) -> Result<remotesync_coord::proto::Org> {
    let st = node.account.locked();
    if st.orgs.is_empty() {
        bail!(
            "this account belongs to no organization on the server, or the server requires an update"
        );
    }
    st.orgs
        .iter()
        .find(|o| o.login.eq_ignore_ascii_case(login.trim_start_matches('@')))
        .cloned()
        .ok_or_else(|| {
            let names: Vec<&str> = st.orgs.iter().map(|o| o.login.as_str()).collect();
            anyhow!("not one of your organizations: {}", names.join(", "))
        })
}

/// The directory's readers, as `org` prints and takes them.
fn readers(admins: bool) -> &'static str {
    if admins { "admins" } else { "members" }
}

/// A member of `o` by login, from its directory.
async fn find_member(
    node: &Arc<Node>,
    o: &remotesync_coord::proto::Org,
    login: &str,
) -> Result<remotesync_coord::proto::Member> {
    let login = login.trim_start_matches('@');
    let page = node.directory(o.id, login, 0).await?;
    page.members
        .into_iter()
        .find(|m| m.account.login.eq_ignore_ascii_case(login))
        .ok_or_else(|| anyhow!("no member @{login} of {} has signed in", o.login))
}
