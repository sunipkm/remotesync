//! Organizations: their members, settings and requests.

use serde::{Deserialize, Serialize};

use super::AccountRefDto;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RequestsDto {
    pub to_decide: Vec<RequestDto>,
    pub mine: Vec<RequestDto>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OrgDto {
    pub id: u64,
    pub login: String,
    /// This account is one of its Admins: it changes the settings and
    /// roles.
    pub admin: bool,
    /// One of its Inviters: its invitations need no vetting.
    pub inviter: bool,
    /// Members can invite others from the app.
    pub invites: bool,
    pub settings: OrgSettingsDto,
    /// To an Admin: its Admins and Inviters.
    pub staff: Vec<MemberDto>,
}

/// An invitation request (see `remotesync_coord::proto::InviteRequest`).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RequestDto {
    pub id: u64,
    pub org_id: u64,
    pub org: String,
    pub from: AccountRefDto,
    pub invitee: String,
    pub created_ms: i64,
    /// pending, sent, declined, failed or expired.
    pub state: &'static str,
    /// Who decided it.
    pub by: Option<String>,
    /// Why GitHub refused it.
    pub why: Option<String>,
}

impl RequestDto {
    pub fn new(
        r: &remotesync_coord::proto::InviteRequest,
        orgs: &[remotesync_coord::proto::Org],
    ) -> Self {
        use remotesync_coord::proto::RequestState as S;
        let (state, by, why) = match &r.state {
            S::Pending => ("pending", None, None),
            S::Sent { by } => ("sent", Some(by.login.clone()), None),
            S::Declined { by } => ("declined", Some(by.login.clone()), None),
            S::Failed { by, why } => ("failed", Some(by.login.clone()), Some(why.clone())),
            S::Expired => ("expired", None, None),
        };
        RequestDto {
            id: r.id,
            org_id: r.org,
            org: orgs
                .iter()
                .find(|o| o.id == r.org)
                .map_or_else(|| "an organization".into(), |o| o.login.clone()),
            from: AccountRefDto {
                account_id: r.from.id,
                login: r.from.login.clone(),
            },
            invitee: r.invitee.clone(),
            created_ms: r.created_ms,
            state,
            by,
            why,
        }
    }
}

impl From<&remotesync_coord::proto::Member> for MemberDto {
    fn from(m: &remotesync_coord::proto::Member) -> Self {
        MemberDto {
            account_id: m.account.id,
            login: m.account.login.clone(),
            name: m.account.name.clone(),
            admin: m.admin,
            inviter: m.inviter,
        }
    }
}

/// An organization's settings (see `remotesync_coord::proto::OrgSettings`).
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OrgSettingsDto {
    pub direct_messages: bool,
    pub everyone_group: bool,
    pub groups_by_admins: bool,
    pub directory_for_admins: bool,
    /// A member's invitation waits for an Admin's or Inviter's approval.
    pub vetted: bool,
}

impl From<&remotesync_coord::proto::OrgSettings> for OrgSettingsDto {
    fn from(s: &remotesync_coord::proto::OrgSettings) -> Self {
        OrgSettingsDto {
            direct_messages: s.direct_messages,
            everyone_group: s.everyone_group,
            groups_by_admins: s.groups_by_admins,
            directory_for_admins: s.directory_for_admins,
            vetted: s.vetted,
        }
    }
}

impl From<OrgSettingsDto> for remotesync_coord::proto::OrgSettings {
    fn from(s: OrgSettingsDto) -> Self {
        remotesync_coord::proto::OrgSettings {
            direct_messages: s.direct_messages,
            everyone_group: s.everyone_group,
            groups_by_admins: s.groups_by_admins,
            directory_for_admins: s.directory_for_admins,
            vetted: s.vetted,
        }
    }
}

/// A member of an organization, as its directory lists them.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MemberDto {
    pub account_id: u64,
    pub login: String,
    pub name: Option<String>,
    /// One of the organization's Admins (shown with the Admin badge).
    pub admin: bool,
    pub inviter: bool,
}

/// A page of an organization's directory.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryDto {
    pub members: Vec<MemberDto>,
    pub more: bool,
}
