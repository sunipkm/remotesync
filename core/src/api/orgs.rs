//! Commands on organizations.

use std::sync::Arc;

use super::dto::{DirectoryDto, MemberDto, OrgSettingsDto};
use super::{Res, plain};
use crate::node::Node;

/// Sets the account's away time (all its devices), in minutes.
pub(super) async fn org_directory(
    node: &Arc<Node>,
    org: u64,
    query: String,
    page: u32,
) -> Res<DirectoryDto> {
    let p = node.directory(org, &query, page).await.map_err(plain)?;
    Ok(DirectoryDto {
        members: p.members.iter().map(MemberDto::from).collect(),
        more: p.more,
    })
}

pub(super) async fn org_invite(node: &Arc<Node>, org: u64, invitee: String) -> Res<bool> {
    node.invite_member(org, &invitee).await.map_err(plain)
}

pub(super) async fn org_decide(node: &Arc<Node>, request: u64, approve: bool) -> Res<()> {
    node.decide(request, approve).await.map_err(plain)
}

/// `role`: admin, inviter, or none.
pub(super) fn org_set_role(
    node: &Arc<Node>,
    org: u64,
    account: u64,
    role: Option<String>,
) -> Res<()> {
    use remotesync_coord::proto::OrgRole;
    let role = match role.as_deref() {
        Some("admin") => Some(OrgRole::Admin),
        Some("inviter") => Some(OrgRole::Inviter),
        None | Some("none") => None,
        Some(r) => return Err(format!("no such role: {r}")),
    };
    node.set_role(org, account, role).map_err(plain)
}

pub(super) async fn org_converse(node: &Arc<Node>, account: u64, org: u64) -> Res<()> {
    node.converse(account, org).await.map_err(plain)
}

pub(super) fn set_org_settings(node: &Arc<Node>, org: u64, settings: OrgSettingsDto) -> Res<()> {
    node.set_org_settings(org, settings.into()).map_err(plain)
}
