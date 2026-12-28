//! The JSON shapes the frontend sees (`ui/src/types.ts` mirrors these).
//!
//! The UI is driven by one [`Snapshot`] of everything on screen except
//! chat histories and remote listings, which are fetched on demand. The
//! backend pushes a fresh snapshot as the `state` event whenever something
//! changes (see `app/pump.rs`).

mod account;
mod chat;
mod orgs;
mod settings;
mod transfers;

pub use account::{
    AccountContactDto, AccountDeviceDto, AccountDto, AccountRefDto, KeyDto, ManagedDto, NewKeyDto,
    ServerBuildDto, account,
};
pub use chat::{ChatSummary, FileDto, LastMessage, MessageDto, message};
pub use orgs::{DirectoryDto, MemberDto, OrgDto, OrgSettingsDto, RequestDto, RequestsDto};
pub use settings::{
    KeyboardMouseDto, NotificationsDto, RemoteDesktopDto, Settings, ShareDto, TunnelDto, settings,
};
pub use transfers::{
    DirEntryDto, PromptDto, SearchDto, SearchHitDto, SummaryDto, TargetDto, TransferDto,
};

use std::collections::BTreeMap;

use serde::Serialize;

use crate::Locked;
use crate::config::Config;
use crate::identity::short_id;
use crate::node::{Discovered, Node};
use account::{person_busy, person_name};
use chat::chats;
use settings::{keyboard_mouse, remote_desktop};
use transfers::{prompts, transfers};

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
    /// The chat history cannot be read now: another RemoteSync process has it.
    pub chats_unavailable: bool,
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
    /// A managed device's capabilities, checked (see `config/access.rs`).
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

pub fn snapshot(node: &Node) -> Snapshot {
    let cfg = node.config.locked().clone();
    let disc = node.discovered.locked().clone();
    let port = node.listen_port.locked().unwrap_or(cfg.port);
    let peers = peers(node, &cfg, &disc);
    let transfers = transfers(node);
    let prompts = prompts(node);
    let chats = chats(node, &cfg);
    let chats_unavailable = node.chat.locked().is_held_elsewhere();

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
        chats_unavailable,
        people: people(node, &cfg),
        log: node.log.locked().iter().rev().cloned().collect(),
        integration_installed: crate::integration::is_installed(),
        autostart: crate::autostart::is_enabled(),
        account: account(node),
        remote_desktop: remote_desktop(&cfg),
        calls: cfg.calls.clone(),
        tunnel: TunnelDto {
            allow: cfg.tunnel.allow,
            connect: cfg.tunnel.connect.iter().map(|p| p.to_string()).collect(),
            listen: cfg.tunnel.listen.iter().map(|p| p.to_string()).collect(),
        },
        keyboard_mouse: keyboard_mouse(node, &cfg),
    }
}

/// The devices this one knows, with where they can be reached now.
fn peers(node: &Node, cfg: &Config, disc: &BTreeMap<String, Discovered>) -> Vec<PeerDto> {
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

    cfg.peers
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
        .collect()
}

/// The people devices belong to.
fn people(node: &Node, cfg: &Config) -> Vec<PersonDto> {
    cfg.people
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
        .collect()
}
