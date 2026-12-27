//! The settings.

use serde::{Deserialize, Serialize};

use crate::Locked;
use crate::config::{Config, Share};
use crate::node::Node;
use crate::transport::Preference;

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

/// The settings of remote desktops here, and whether the system permits them.
pub(super) fn remote_desktop(cfg: &Config) -> RemoteDesktopDto {
    RemoteDesktopDto {
        allow: cfg.remote_desktop.allow,
        lock_on_disconnect: cfg.remote_desktop.lock_on_disconnect,
        video_kbps: cfg.remote_desktop.video_kbps,
        audio_kbps: cfg.remote_desktop.audio_kbps,
        fps: cfg.remote_desktop.fps,
        permitted: crate::desktop::part()
            .and_then(|p| p.remote_desktop_permitted())
            .unwrap_or(true),
    }
}

/// Keyboard and mouse sharing: its settings, screens and desks.
pub(super) fn keyboard_mouse(node: &Node, cfg: &Config) -> KeyboardMouseDto {
    KeyboardMouseDto {
        allow_control: cfg.keyboard_mouse.allow_control,
        natural_scrolling_mouse: cfg.keyboard_mouse.natural_scrolling_mouse,
        natural_scrolling_trackpad: cfg.keyboard_mouse.natural_scrolling_trackpad,
        keep_screens_on: !cfg.keyboard_mouse.let_screens_sleep,
        screens: node.arranged_screens(),
        desks: node.desks(),
        desks_disconnected: node.desks_disconnected(),
        status: node.keyboard_mouse_status(),
    }
}
