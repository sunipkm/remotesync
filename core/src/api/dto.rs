//! The JSON shapes the frontend sees (`ui/src/types.ts` mirrors these).
//!
//! The UI is driven by one [`Snapshot`] of everything on screen except
//! chat histories and remote listings, which are fetched on demand. The
//! backend pushes a fresh snapshot as the `state` event whenever something
//! changes (see `app.rs`).

use crate::Locked;
use std::sync::atomic::Ordering::Relaxed;

use crate::chat;
use crate::config::Share;
use crate::identity::short_id;
use crate::node::{Direction, Node, PromptKind, TransferState};
use crate::protocol::DirEntry;
use crate::transport::Preference;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub me: Me,
    pub settings: Settings,
    /// Muted conversations still muted: until when (ms since the epoch; 0:
    /// until unmuted). Apart from the settings, which a page edits and
    /// saves: a mute is set from its conversation, at once.
    pub muted: std::collections::BTreeMap<String, i64>,
    pub peers: Vec<PeerDto>,
    pub transfers: Vec<TransferDto>,
    pub prompts: Vec<PromptDto>,
    pub chats: Vec<ChatSummary>,
    /// This account ("My devices") and each collaborator, with their
    /// devices (one conversation each).
    pub people: Vec<PersonDto>,
    pub log: Vec<String>,
    pub integration_installed: bool,
    /// Starts at login (see `autostart.rs`).
    pub autostart: bool,
    pub account: AccountDto,
    pub keyboard_mouse: KeyboardMouseDto,
    pub remote_desktop: RemoteDesktopDto,
    /// What calls use here, where the user chose (else the system's default).
    pub calls: crate::config::Calls,
    pub tunnel: TunnelDto,
}

/// Remote desktop to this device.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDesktopDto {
    pub allow: bool,
    pub lock_on_disconnect: bool,
    /// The system lets this app share the screen, or doesn't ask (macOS
    /// does).
    pub permitted: bool,
    /// Asked of the devices this one views, in kbit/s.
    pub video_kbps: u32,
    pub audio_kbps: u32,
    /// Frames per second, asked of them.
    pub fps: u32,
}

/// Tunnels to this device (ssh, port forwards).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TunnelDto {
    pub allow: bool,
    /// Listening ports: what they may connect to here (`22`, `udp/53`,
    /// `8000-8100`, `any`; none when empty).
    pub connect: Vec<String>,
    /// Incoming ports: what they may attach theirs to here.
    pub listen: Vec<String>,
}

/// Keyboard and mouse sharing: the settings and what's going on.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardMouseDto {
    pub allow_control: bool,
    pub natural_scrolling_mouse: bool,
    pub natural_scrolling_trackpad: bool,
    /// This screen stays on while another device at the desk is used.
    pub keep_screens_on: bool,
    /// The arranged devices: their screens' top-left corners (this
    /// computer's screen at 0, 0) and sizes.
    pub screens: Vec<crate::kvm::Screen>,
    /// The desks this computer is in (see [`crate::kvm::DeskInfo`]).
    pub desks: Vec<crate::kvm::DeskInfo>,
    /// Disconnected from all desks, until a device of another desk
    /// connects or a desk is chosen.
    pub desks_disconnected: bool,
    pub status: crate::kvm::Status,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    /// "signedOut" | "connecting" | "signIn" | "online" | "offline" | "unverified" | "denied"
    pub status: &'static str,
    /// The sign-in URL, or why it's offline / denied.
    pub detail: Option<String>,
    pub server: Option<String>,
    /// What the server said about itself when this device last connected:
    /// its release, commit and protocol (version and commit are empty
    /// from servers older than protocol 1.1).
    pub server_build: Option<ServerBuildDto>,
    pub login: Option<String>,
    /// The name others see: the display name set, else the GitHub profile
    /// name (none: the login is shown).
    pub name: Option<String>,
    /// The display name as set, and the GitHub profile name; `names`: the
    /// server keeps display names (protocol 1.7).
    pub display_name: Option<String>,
    pub github_name: Option<String>,
    pub names: bool,
    /// The account's ID: the person in `people` that is "My devices".
    pub id: Option<String>,
    pub org: Option<String>,
    pub devices: Vec<AccountDeviceDto>,
    pub contacts: Vec<AccountContactDto>,
    pub invites_in: Vec<AccountRefDto>,
    pub invites_out: Vec<AccountRefDto>,
    /// Accounts this one blocked.
    pub blocked: Vec<AccountRefDto>,
    /// The accounts tagged as the server's owners (this one may be among
    /// them).
    pub owners: Vec<AccountRefDto>,
    /// The organizations this account belongs to (from servers with
    /// protocol 1.6).
    pub orgs: Vec<OrgDto>,
    /// Invitation requests: to decide, and asked for.
    pub requests: RequestsDto,
    /// Minutes unused before devices count as away (the account's; none
    /// from servers that don't keep it).
    pub away_minutes: Option<u32>,
    /// Do not disturb (others see the account busy): until when (Unix
    /// milliseconds) and why; and whether the server keeps it at all.
    pub busy_until_ms: Option<i64>,
    pub busy_reason: Option<String>,
    pub dnd: bool,
    pub keys: Vec<KeyDto>,
    /// To an owner: every managed device on the server, with its sponsor
    /// and whole capabilities (empty otherwise).
    pub managed: Vec<ManagedDto>,
    /// An enrollment key just created here: shown once, for ten minutes.
    pub new_key: Option<NewKeyDto>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeviceDto {
    pub key: String,
    pub short_id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub asleep: bool,
    pub last_seen_ms: i64,
    pub is_me: bool,
    /// Waits for approval (signed in with a GitHub code or token).
    pub pending: bool,
    /// "both" | "sender" | "receiver"
    pub role: &'static str,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RequestsDto {
    pub to_decide: Vec<RequestDto>,
    pub mine: Vec<RequestDto>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountContactDto {
    pub account_id: u64,
    pub login: String,
    /// Their display name, or GitHub profile name.
    pub name: Option<String>,
    pub devices: usize,
    pub online: usize,
    /// The organization the collaboration began through, without an
    /// invitation: it ends when the two no longer share one.
    pub org: Option<String>,
    /// An Admin of an organization both belong to.
    pub admin: bool,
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

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefDto {
    pub account_id: u64,
    pub login: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct KeyDto {
    pub id: String,
    /// The ID as people see it (`1F2E-3D4C`).
    pub fingerprint: String,
    pub label: String,
    /// 0: never.
    pub expires_ms: i64,
    pub created_ms: i64,
    /// "both" | "sender" | "receiver"
    pub role: &'static str,
    /// The capabilities it gives; none for keys made with a role only.
    pub caps: Option<remotesync_coord::caps::Caps>,
}

/// A managed device, as an admin sees it.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ManagedDto {
    /// Its key on its account (to set its capabilities, or take it over).
    pub key: String,
    pub short_id: String,
    pub name: String,
    /// Its sponsor: the account it's on.
    pub sponsor: String,
    pub sponsor_id: u64,
    pub online: bool,
    /// Checked against the server's key; none if they don't check.
    pub caps: Option<remotesync_coord::caps::Caps>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NewKeyDto {
    pub key: String,
    pub fingerprint: String,
    pub name: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServerBuildDto {
    pub version: String,
    pub commit: String,
    pub protocol: String,
}

/// A Do not disturb that hasn't ended.
fn busy_now(b: &Option<(i64, Option<String>)>) -> Option<&(i64, Option<String>)> {
    b.as_ref().filter(|b| b.0 > crate::chat::now_ms())
}

/// Person `id`'s Do not disturb: this account's own, or a contact's (as
/// the server lists it), if it hasn't ended.
fn person_busy(node: &Node, id: &str) -> Option<(i64, Option<String>)> {
    let st = node.account.locked();
    let now = crate::chat::now_ms();
    if st.account.as_ref().is_some_and(|a| a.id.to_string() == id) {
        return busy_now(&st.busy).cloned();
    }
    let a = st
        .contacts
        .accepted
        .iter()
        .find(|c| c.account.id.to_string() == id)?;
    let until = a.account.busy_until_ms.filter(|t| *t > now)?;
    Some((until, a.account.busy_reason.clone()))
}

/// The name to show for person `id` (an account ID): this account's, or a
/// collaborator's, as the server gave it.
fn person_name(node: &Node, id: &str) -> Option<String> {
    let st = node.account.locked();
    if let Some(a) = st.account.as_ref()
        && a.id.to_string() == id
    {
        return a.name.clone();
    }
    st.contacts
        .accepted
        .iter()
        .find(|c| c.account.id.to_string() == id)
        .and_then(|c| c.account.name.clone())
}

pub fn account(node: &Node) -> AccountDto {
    use crate::account::Status;
    use remotesync_coord::ids;
    // Signed in earlier: known even while the server is unreachable.
    let saved = node.config.locked().account.clone();
    // For checking managed devices' capabilities (taken before the account
    // lock: never the config's while holding it).
    let cfg = node.config.locked().clone();
    let mut st = node.account.locked();
    let new_key = st.shown_key().map(|k| NewKeyDto {
        key: k.key.clone(),
        fingerprint: remotesync_coord::keys::fingerprint(&k.id),
        name: k.name.clone(),
    });
    let (status, detail) = match &st.status {
        Status::SignedOut => ("signedOut", None),
        Status::Connecting => ("connecting", None),
        Status::SignIn(u) => ("signIn", Some(u.clone())),
        Status::Online => ("online", None),
        Status::Offline(e) => ("offline", Some(e.clone())),
        Status::Unverified(e) => ("unverified", Some(e.clone())),
        Status::Denied(r) => ("denied", Some(r.clone())),
    };
    let me = st.me.as_ref().map(|m| m.key.clone()).unwrap_or_default();
    let r = |a: &remotesync_coord::proto::Account| AccountRefDto {
        account_id: a.id,
        login: a.login.clone(),
    };
    AccountDto {
        status,
        detail,
        server: st
            .server
            .clone()
            .or(saved.as_ref().map(|a| a.server.clone())),
        server_build: st.info.as_ref().map(|i| ServerBuildDto {
            version: i.version.clone(),
            commit: i.commit.clone(),
            protocol: i.protocol.to_string(),
        }),
        login: st
            .account
            .as_ref()
            .map(|a| a.login.clone())
            .or(saved.as_ref().and_then(|a| a.login.clone())),
        name: st.account.as_ref().and_then(|a| a.name.clone()),
        display_name: st.names.as_ref().and_then(|n| n.0.clone()),
        github_name: st.names.as_ref().and_then(|n| n.1.clone()),
        names: st.names.is_some(),
        id: st
            .account
            .as_ref()
            .map(|a| a.id)
            .or(saved.as_ref().and_then(|a| a.id))
            .map(|id| id.to_string()),
        org: st.info.as_ref().and_then(|i| i.github_org.clone()),
        devices: st
            .devices
            .iter()
            .map(|d| AccountDeviceDto {
                key: d.key.clone(),
                short_id: short_id(&ids::device_id(d).unwrap_or_default()),
                name: d.name.clone(),
                platform: d.platform.clone(),
                online: d.online,
                asleep: d.asleep,
                last_seen_ms: d.last_seen_ms,
                is_me: d.key == me,
                pending: d.status == remotesync_coord::proto::DeviceStatus::Pending,
                role: d.role.as_str(),
            })
            .collect(),
        contacts: st
            .contacts
            .accepted
            .iter()
            .map(|c| AccountContactDto {
                account_id: c.account.id,
                login: c.account.login.clone(),
                name: c.account.name.clone(),
                devices: c.devices.len(),
                online: c.devices.iter().filter(|d| d.online).count(),
                admin: c.admin,
                org: c.org.map(|id| {
                    st.orgs
                        .iter()
                        .find(|o| o.id == id)
                        .map_or_else(|| "an organization".into(), |o| o.login.clone())
                }),
            })
            .collect(),
        invites_in: st.contacts.invites_in.iter().map(r).collect(),
        invites_out: st.contacts.invites_out.iter().map(r).collect(),
        blocked: st.contacts.blocked.iter().map(r).collect(),
        owners: st.owners.iter().map(r).collect(),
        orgs: st
            .orgs
            .iter()
            .map(|o| OrgDto {
                id: o.id,
                login: o.login.clone(),
                admin: o.admin,
                inviter: o.inviter,
                invites: o.invites,
                settings: (&o.settings).into(),
                staff: o.staff.iter().map(MemberDto::from).collect(),
            })
            .collect(),
        requests: RequestsDto {
            to_decide: st
                .to_decide
                .iter()
                .map(|r| RequestDto::new(r, &st.orgs))
                .collect(),
            mine: st
                .my_requests
                .iter()
                .map(|r| RequestDto::new(r, &st.orgs))
                .collect(),
        },
        away_minutes: st.away_minutes,
        busy_until_ms: busy_now(&st.busy).map(|b| b.0),
        busy_reason: busy_now(&st.busy).and_then(|b| b.1.clone()),
        dnd: st.busy_kept,
        managed: {
            st.managed
                .iter()
                .flat_map(|c| c.devices.iter().map(move |d| (c, d)))
                .map(|(c, d)| ManagedDto {
                    key: d.key.clone(),
                    short_id: ids::device_id(d).map(|i| short_id(&i)).unwrap_or_default(),
                    name: d.name.clone(),
                    sponsor: c.account.login.clone(),
                    sponsor_id: c.account.id,
                    online: d.online,
                    caps: d.caps.as_ref().and_then(|s| cfg.verify_caps(s, &d.key)),
                })
                .collect()
        },
        keys: st
            .keys
            .iter()
            .map(|k| KeyDto {
                id: k.id.clone(),
                fingerprint: remotesync_coord::keys::fingerprint(&k.id),
                label: k.label.clone(),
                expires_ms: k.expires_ms,
                created_ms: k.created_ms,
                role: k.role.as_str(),
                caps: k.caps.clone(),
            })
            .collect(),
        new_key,
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub name: String,
    pub id: String,
    pub short_id: String,
    pub port: u16,
    /// What this device may do with files: "both" | "sender" | "receiver".
    pub role: &'static str,
    /// "macos" | "windows" | "linux-x11" | "linux-wayland": what the
    /// privacy notice puts first.
    pub system: &'static str,
}

/// This computer's system, and on Linux its session's kind.
fn system() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
    {
        "linux-wayland"
    } else {
        "linux-x11"
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub name: String,
    pub port: u16,
    pub download_dir: String,
    pub close_to_tray: bool,
    pub read_receipts: bool,
    /// Days of chat history kept on this device (0: all).
    pub chat_keep_days: u32,
    /// "auto" | "quic" | "tcp"
    pub transport: Preference,
    pub respect_gitignore: bool,
    pub shares: Vec<ShareDto>,
    pub notifications: NotificationsDto,
}

/// Settings → Notifications (`notifications.rs`), without the mutes
/// (`Snapshot::muted`, set with `chat_mute`).
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NotificationsDto {
    pub enabled: bool,
    pub show_text: bool,
    pub sound: bool,
    pub in_front: bool,
    pub people: bool,
    pub my_devices: bool,
    pub ring: bool,
    pub transfers: bool,
    pub collaborator_requests: bool,
    pub invitations_to_approve: bool,
    pub invitation_decisions: bool,
}

impl NotificationsDto {
    pub fn of(n: &crate::notifications::Notifications) -> NotificationsDto {
        NotificationsDto {
            enabled: n.enabled,
            show_text: n.show_text,
            sound: n.sound,
            in_front: n.in_front,
            people: n.people,
            my_devices: n.my_devices,
            ring: n.ring,
            transfers: n.transfers,
            collaborator_requests: n.collaborator_requests,
            invitations_to_approve: n.invitations_to_approve,
            invitation_decisions: n.invitation_decisions,
        }
    }

    /// These switches over `n` (its mutes stay).
    pub fn apply(&self, n: &mut crate::notifications::Notifications) {
        n.enabled = self.enabled;
        n.show_text = self.show_text;
        n.sound = self.sound;
        n.in_front = self.in_front;
        n.people = self.people;
        n.my_devices = self.my_devices;
        n.ring = self.ring;
        n.transfers = self.transfers;
        n.collaborator_requests = self.collaborator_requests;
        n.invitations_to_approve = self.invitations_to_approve;
        n.invitation_decisions = self.invitation_decisions;
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ShareDto {
    pub name: String,
    pub path: String,
    pub writable: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PeerDto {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub online: bool,
    /// It said it's asleep (see `sleep/`): not online, whatever else.
    pub asleep: bool,
    /// Online, but its user hasn't used it for the away time (see
    /// `away.rs`).
    pub away: bool,
    /// Headless (`remotesync-cli`): no one at it to be away.
    pub cli: bool,
    /// A host device: its screen is viewed and controlled through remote
    /// desktop, with no app on it.
    pub host: bool,
    /// How it's reached: "local" | "internet" | "relay" (the relay is
    /// slower); none until it has been.
    pub path: Option<&'static str>,
    /// On this network (found over mDNS): connections go straight over
    /// the LAN.
    pub lan: bool,
    /// A collaborator's device (chat and offers only), not one of the
    /// user's own.
    pub contact: bool,
    /// The person (account ID) it belongs to.
    pub person: Option<String>,
    /// Its key on the account (to rename or remove it there).
    pub key: Option<String>,
    /// What it may do with files: "both" | "sender" | "receiver".
    pub role: &'static str,
    /// A managed device's capabilities, checked (see `config.rs`).
    pub caps: Option<remotesync_coord::caps::Caps>,
    /// This device may change them: one of the sponsor's user devices
    /// (signed in through GitHub, no capabilities of its own).
    pub caps_editable: bool,
    /// Listed, but not signed by this server's key: shown, never edited.
    pub caps_unverified: bool,
    /// The name of the manager whose fleet it is in (a device with Manage
    /// that enrolled it), if any.
    pub manager: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TransferDto {
    pub id: u64,
    /// When it started (ms since 1970).
    pub started_ms: i64,
    /// "outgoing" | "incoming"
    pub direction: &'static str,
    pub peer: String,
    /// The other device's ID, once connected (groups "By device").
    pub peer_id: Option<String>,
    pub label: String,
    /// "waiting" | "running" | "done" | "failed"
    pub state: &'static str,
    /// Waiting reason, or failure description.
    pub message: Option<String>,
    pub transport: Option<String>,
    pub fraction: f32,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: u64,
    pub total_files: u64,
    pub rate: Option<f64>,
    pub eta_secs: Option<f64>,
    pub current: String,
    pub elapsed_secs: Option<f64>,
    pub average_rate: Option<f64>,
    pub summary: Option<SummaryDto>,
    pub can_resume: bool,
    pub can_discard: bool,
    /// Its item (received, downloaded or sent) or that item's folder is on
    /// this device, so it can be shown in the file manager.
    pub can_show: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SummaryDto {
    pub files_total: u64,
    pub files_transferred: u64,
    pub files_failed: u64,
    pub bytes_sent: u64,
    pub bytes_logical: u64,
    pub deleted: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PromptDto {
    #[serde(rename_all = "camelCase")]
    Offer {
        id: u64,
        peer_name: String,
        short_id: String,
        items: Vec<String>,
        total_files: u64,
        total_bytes: u64,
        default_dest: String,
    },
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PersonDto {
    pub id: String,
    /// The GitHub login.
    pub name: String,
    /// The name to show: their display name, or GitHub profile name.
    pub display_name: Option<String>,
    pub devices: Vec<String>,
    /// Busy (Do not disturb) until then (Unix milliseconds), and why.
    pub busy_until_ms: Option<i64>,
    pub busy_reason: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub peer: String,
    pub unread: usize,
    pub last: Option<LastMessage>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LastMessage {
    pub preview: String,
    pub ts: i64,
    pub outgoing: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MessageDto {
    pub id: String,
    /// The device this copy is with: where an incoming message came from
    /// (its attachment is fetched, opened and accepted there).
    pub device: String,
    pub ts: i64,
    pub outgoing: bool,
    pub text: Option<String>,
    pub file: Option<FileDto>,
    /// "sending" | "waiting" | "delivered" | "read" | "failed" |
    /// "received" | "awaiting" | "offered" | "receiving" | "declined"
    pub status: &'static str,
    pub error: Option<String>,
    /// Upload progress of an attachment being sent.
    pub progress: Option<f32>,
    pub rate: Option<f64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FileDto {
    pub name: String,
    pub size: u64,
    /// "image" | "video" | "audio" | "document"
    pub kind: &'static str,
    /// The file is on disk here (can be shown, opened, revealed).
    pub available: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub hidden: bool,
}

impl From<DirEntry> for DirEntryDto {
    fn from(e: DirEntry) -> Self {
        DirEntryDto {
            name: e.name,
            is_dir: e.is_dir,
            size: e.size,
            mtime: e.mtime,
            hidden: e.hidden,
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SearchHitDto {
    pub path: String,
    pub entry: DirEntryDto,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SearchDto {
    pub hits: Vec<SearchHitDto>,
    pub truncated: bool,
}

/// Where to send: one known device by ID, or a person (account ID): all
/// their devices are offered it, and the first to accept takes it.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub enum TargetDto {
    Device(String),
    Person(String),
}

pub fn settings(node: &Node) -> Settings {
    let c = node.config.locked();
    Settings {
        name: c.name.clone(),
        port: c.port,
        download_dir: c.download_dir.display().to_string(),
        close_to_tray: c.close_to_tray,
        read_receipts: c.read_receipts,
        chat_keep_days: c.chat_keep_days,
        transport: c.transport,
        respect_gitignore: c.respect_gitignore,
        shares: c
            .shares
            .iter()
            .map(|s: &Share| ShareDto {
                name: s.name.clone(),
                path: s.path.display().to_string(),
                writable: s.writable,
            })
            .collect(),
        notifications: NotificationsDto::of(&c.notifications),
    }
}

pub fn snapshot(node: &Node) -> Snapshot {
    let cfg = node.config.locked().clone();
    let disc = node.discovered.locked().clone();
    let port = node.listen_port.locked().unwrap_or(cfg.port);
    // The sponsor: a user device of the account (as the server
    // checks). Owners' edits to other accounts' devices wait for a view
    // with their whole capabilities (collaborators see only their part).
    let (sponsor, me_key, account_devices) = {
        let st = node.account.locked();
        let me = st.me.as_ref();
        (
            cfg.my_caps().is_none() && me.is_some_and(|m| m.user),
            me.map(|m| m.key.clone()),
            st.devices.clone(),
        )
    };
    // A manager (Manage) edits its fleet's capabilities.
    let manager = cfg.my_caps().is_some_and(|c| c.manage);
    let manager_of = |key: Option<&String>| {
        let key = key?;
        account_devices
            .iter()
            .find(|d| &d.key == key)?
            .manager
            .clone()
    };
    let name_of_key = |key: &str| {
        account_devices
            .iter()
            .find(|d| d.key == key)
            .map(|d| d.name.clone())
    };

    let peers = cfg
        .peers
        .iter()
        .map(|p| {
            let lan = disc.contains_key(&p.id);
            let asleep = node.device_asleep(&p.id);
            PeerDto {
                id: p.id.clone(),
                short_id: short_id(&p.id),
                name: p.name.clone(),
                // On the LAN, answered a sync (see Node::sync_all), or
                // online on the account.
                online: !asleep
                    && (lan || node.is_reachable(&p.id) || node.online_via_account(&p.id)),
                asleep,
                away: node.device_away(&p.id),
                cli: node.device_cli(&p.id),
                host: node.device_host(&p.id),
                path: if lan {
                    Some("local")
                } else {
                    node.path_to(&p.id)
                },
                lan,
                contact: p.relation == crate::config::Relation::Contact,
                person: cfg.person_of(&p.id).map(|x| x.id.clone()),
                key: p.key.clone(),
                role: p.role.as_str(),
                caps: cfg.caps_of(&p.id).filter(|_| !cfg.caps_unverified(&p.id)),
                caps_editable: (sponsor
                    || (manager
                        && manager_of(p.key.as_ref()).is_some()
                        && manager_of(p.key.as_ref()) == me_key))
                    && p.relation == crate::config::Relation::Device
                    && !p.user
                    && !cfg.caps_unverified(&p.id),
                caps_unverified: cfg.caps_unverified(&p.id),
                manager: manager_of(p.key.as_ref()).and_then(|m| name_of_key(&m)),
            }
        })
        .collect();

    let transfers = node
        .transfers
        .locked()
        .iter()
        .rev()
        .map(|t| {
            let p = &t.progress;
            let (state, message, summary) = match t.state() {
                TransferState::Waiting(m) => ("waiting", Some(m), None),
                TransferState::Running => ("running", None, None),
                TransferState::Done(s) => (
                    "done",
                    None,
                    Some(SummaryDto {
                        files_total: s.files_total,
                        files_transferred: s.files_transferred,
                        files_failed: s.files_failed,
                        bytes_sent: s.bytes_sent,
                        bytes_logical: s.bytes_logical,
                        deleted: s.deleted,
                    }),
                ),
                TransferState::Failed(e) => ("failed", Some(e), None),
            };
            let failed = state == "failed";
            TransferDto {
                id: t.id,
                peer_id: t.peer_id.lock().ok().and_then(|g| g.clone()),
                started_ms: t.started_ms,
                direction: match t.direction {
                    Direction::Outgoing => "outgoing",
                    Direction::Incoming => "incoming",
                },
                peer: t.peer.clone(),
                label: t.label.clone(),
                state,
                message,
                // The probe taken out first: `path_kind` locks `path` too.
                transport: {
                    let probe = t.path.locked().clone();
                    probe
                        .map(|p| p.reach().to_string())
                        .or_else(|| t.path_kind().map(|k| k.to_string()))
                },
                fraction: p.fraction(),
                done_bytes: p.done_bytes.load(Relaxed),
                total_bytes: p.total_bytes.load(Relaxed),
                done_files: p.done_files.load(Relaxed),
                total_files: p.total_files.load(Relaxed),
                rate: (state == "running").then(|| p.rate()).flatten(),
                eta_secs: (state == "running")
                    .then(|| p.eta().map(|d| d.as_secs_f64()))
                    .flatten(),
                current: p.current.locked().clone(),
                elapsed_secs: p.elapsed().map(|d| d.as_secs_f64()),
                average_rate: p.average_rate(),
                summary,
                can_resume: failed && t.resume.is_some(),
                can_discard: failed && !t.journal.locked().is_empty(),
                can_show: t
                    .place
                    .locked()
                    .as_ref()
                    .is_some_and(|p| p.exists() || p.parent().is_some_and(|d| d.is_dir())),
            }
        })
        .collect();

    let prompts = node
        .prompts
        .locked()
        .iter()
        .map(|p| match &p.kind {
            PromptKind::IncomingOffer {
                peer_name,
                peer_id,
                items,
                total_files,
                total_bytes,
                default_dest,
            } => PromptDto::Offer {
                id: p.id,
                peer_name: peer_name.clone(),
                short_id: short_id(peer_id),
                items: items.clone(),
                total_files: *total_files,
                total_bytes: *total_bytes,
                default_dest: default_dest.display().to_string(),
            },
        })
        .collect();

    let chats = {
        let mut store = node.chat.locked();
        cfg.peers
            .iter()
            .map(|p| ChatSummary {
                peer: p.id.clone(),
                unread: store.unread.get(&p.id).copied().unwrap_or(0),
                last: store.last(&p.id).map(|m| LastMessage {
                    preview: m.preview(),
                    ts: m.ts,
                    outgoing: m.outgoing,
                }),
            })
            .collect()
    };

    Snapshot {
        me: Me {
            name: cfg.name.clone(),
            id: node.id().to_string(),
            short_id: short_id(node.id()),
            port,
            role: cfg.my_role().as_str(),
            system: system(),
        },
        settings: settings(node),
        muted: cfg.notifications.live_mutes(crate::chat::now_ms()),
        peers,
        transfers,
        prompts,
        chats,
        people: cfg
            .people
            .iter()
            .map(|p| {
                let busy = person_busy(node, &p.id);
                PersonDto {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    display_name: person_name(node, &p.id),
                    devices: p.devices.clone(),
                    busy_until_ms: busy.as_ref().map(|b| b.0),
                    busy_reason: busy.and_then(|b| b.1),
                }
            })
            .collect(),
        log: node.log.locked().iter().rev().cloned().collect(),
        integration_installed: crate::integration::is_installed(),
        autostart: crate::autostart::is_enabled(),
        account: account(node),
        remote_desktop: RemoteDesktopDto {
            allow: cfg.remote_desktop.allow,
            lock_on_disconnect: cfg.remote_desktop.lock_on_disconnect,
            video_kbps: cfg.remote_desktop.video_kbps,
            audio_kbps: cfg.remote_desktop.audio_kbps,
            fps: cfg.remote_desktop.fps,
            permitted: crate::desktop::part()
                .and_then(|p| p.remote_desktop_permitted())
                .unwrap_or(true),
        },
        calls: cfg.calls.clone(),
        tunnel: TunnelDto {
            allow: cfg.tunnel.allow,
            connect: cfg.tunnel.connect.iter().map(|p| p.to_string()).collect(),
            listen: cfg.tunnel.listen.iter().map(|p| p.to_string()).collect(),
        },
        keyboard_mouse: KeyboardMouseDto {
            allow_control: cfg.keyboard_mouse.allow_control,
            natural_scrolling_mouse: cfg.keyboard_mouse.natural_scrolling_mouse,
            natural_scrolling_trackpad: cfg.keyboard_mouse.natural_scrolling_trackpad,
            keep_screens_on: !cfg.keyboard_mouse.let_screens_sleep,
            screens: node.arranged_screens(),
            desks: node.desks(),
            desks_disconnected: node.desks_disconnected(),
            status: node.keyboard_mouse_status(),
        },
    }
}

pub fn message(
    m: &chat::Message,
    progress: Option<&crate::sync::Progress>,
    device: &str,
) -> MessageDto {
    let (status, error) = match &m.status {
        chat::Status::Sending => ("sending", None),
        chat::Status::Waiting => ("waiting", None),
        chat::Status::Delivered => ("delivered", None),
        chat::Status::Read => ("read", None),
        chat::Status::Failed(e) => ("failed", Some(e.clone())),
        chat::Status::Received => ("received", None),
        chat::Status::Awaiting => ("awaiting", None),
        chat::Status::Offered => ("offered", None),
        chat::Status::Receiving => ("receiving", None),
        chat::Status::Declined => ("declined", None),
    };
    let (text, file) = match &m.body {
        chat::Body::Text(t) => (Some(t.clone()), None),
        chat::Body::File { name, size, kind } => (
            None,
            Some(FileDto {
                name: name.clone(),
                size: *size,
                kind: match kind {
                    chat::FileKind::Image => "image",
                    chat::FileKind::Video => "video",
                    chat::FileKind::Audio => "audio",
                    chat::FileKind::Document => "document",
                },
                available: m.path.as_ref().is_some_and(|p| p.exists()),
            }),
        ),
    };
    let sending = matches!(m.status, chat::Status::Sending | chat::Status::Receiving);
    MessageDto {
        id: m.id.clone(),
        device: device.to_string(),
        ts: m.ts,
        outgoing: m.outgoing,
        text,
        file,
        status,
        error,
        progress: progress.filter(|_| sending).map(|p| p.fraction()),
        rate: progress.filter(|_| sending).and_then(|p| p.rate()),
    }
}
