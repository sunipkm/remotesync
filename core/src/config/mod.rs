//! Persistent per-device settings: this device's name and listening port,
//! the folders it exposes to the account's other devices ("shares"), and
//! the devices it knows from the account server: the account's own, and
//! collaborators'. The list is kept here so they stay reachable on the LAN
//! while the server is down.
//!
//! Everything lives in one TOML file inside the app's home directory
//! (see [`home_dir`]) next to the TLS identity (see `identity.rs`).
//! `REMOTESYNC_HOME` overrides the location, which is what lets two
//! independent instances run side by side on one machine for testing.

mod access;
mod desktop;

pub use access::Grant;
pub use desktop::{Calls, RemoteDesktop};

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use remotesync_coord::caps;
use remotesync_coord::proto::Role;
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 47831;
const CONFIG_FILE: &str = "config.toml";

/// A local folder exposed to paired devices. Remote paths are written as
/// `<share name>/<relative path>`; nothing outside a share is reachable
/// over the network.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Share {
    pub name: String,
    pub path: PathBuf,
    /// Whether paired devices may push into this share. Pulling (read
    /// access) is always allowed for paired devices.
    #[serde(default = "yes")]
    pub writable: bool,
}

/// How much a known device may do here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    /// A collaborator's device: chat, and file offers this device's user
    /// accepts (and places) each time. No browsing, pulling or deleting.
    Contact,
    /// Another device of this account: browse, pull, push into folders,
    /// mirror.
    #[default]
    Device,
}

/// A device this one knows through the account server. `id` is the hex
/// BLAKE3 fingerprint of its TLS certificate: every connection is
/// authenticated against it, so another device can't pass for it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub relation: Relation,
    /// Addresses it was last reached at on the LAN, tried when it's not
    /// visible over mDNS.
    #[serde(default)]
    pub last_addrs: Vec<SocketAddr>,
    /// Its Ed25519 key (hex): the iroh endpoint ID, for reaching it outside
    /// the LAN.
    #[serde(default)]
    pub key: Option<String>,
    /// The account it belongs to.
    #[serde(default)]
    pub account: u64,
    /// What it may do with files (from the account server).
    #[serde(default)]
    pub role: Role,
    /// A managed device's capabilities, as the server signed them
    /// (see [`Config::caps_of`]).
    #[serde(default)]
    pub caps: Option<caps::Signed>,
    /// Signed in through GitHub as its account's person (as the account
    /// server lists it): one of their own devices, not a managed one.
    #[serde(default)]
    pub user: bool,
    /// What a collaborator's user device says it lets this device's person
    /// reach there (protocol 1.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<remotesync_coord::proto::Access>,
}

/// A person: an account (this device's own, or a collaborator's) and its
/// devices. Their devices share one conversation, and messages to the
/// person go to all of them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Person {
    /// The account ID, as a string.
    pub id: String,
    /// GitHub login.
    pub name: String,
    #[serde(default)]
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Where incoming files land when the sender doesn't pick a
    /// destination (always the case for collaborators, whose offers the
    /// user approves and may redirect in the accept prompt).
    pub download_dir: PathBuf,
    /// Hide to the tray instead of quitting when the window is closed.
    #[serde(default = "yes")]
    pub close_to_tray: bool,
    /// Tell senders when their messages were read here.
    #[serde(default = "yes")]
    pub read_receipts: bool,
    /// Delete chat messages older than this many days, on this device
    /// (0: keep everything).
    #[serde(default)]
    pub chat_keep_days: u32,
    /// QUIC (UDP) first with TCP fallback, or force one of them.
    #[serde(default)]
    pub transport: crate::transport::Preference,
    /// Apply `.gitignore` rules (like rsync's `--filter=':- .gitignore'`):
    /// matching files aren't sent from here, and `--delete` never removes
    /// them here.
    #[serde(default = "yes")]
    pub respect_gitignore: bool,
    #[serde(default)]
    pub shares: Vec<Share>,
    /// The devices this one knows (kept in `state.redb`; read from here
    /// only to move them there).
    #[serde(default, skip_serializing)]
    pub peers: Vec<Peer>,
    /// This account and each collaborator, with their devices (in
    /// `state.redb`, like `peers`).
    #[serde(default, skip_serializing)]
    pub people: Vec<Person>,
    /// The account this device is signed in to, if any. The session token
    /// lives apart, in `session.token`.
    #[serde(default)]
    pub account: Option<AccountConfig>,
    /// Keyboard and mouse sharing (see `kvm/`).
    #[serde(default)]
    pub keyboard_mouse: crate::kvm::KeyboardMouse,
    /// Remote desktop to this device (the desktop crate's `remote`).
    #[serde(default)]
    pub remote_desktop: RemoteDesktop,
    /// What calls use on this device (the desktop crate's `call`).
    #[serde(default)]
    pub calls: Calls,
    /// Tunnels to this device: ssh, port forwards (see `tunnel.rs`).
    #[serde(default)]
    pub tunnel: crate::tunnel::TunnelSettings,
    /// Streams: the repository for incoming ones, and the watched folders
    /// sent as streams (see `stream`).
    #[serde(default)]
    pub streams: crate::stream::StreamSettings,
    /// What notifies on this device (see `notifications.rs`).
    #[serde(default)]
    pub notifications: crate::notifications::Notifications,
}

/// A device the user chose: the system's ID of it, and its name, shown
/// while it is not connected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallDevice {
    pub id: String,
    pub name: String,
}

/// Where this device's account lives.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountConfig {
    /// The coordination server, e.g. `https://sync.example.org`.
    pub server: String,
    /// GitHub login and numeric ID, once signed in. This and the rest
    /// below come from the server: kept in `state.redb` (see `state.rs`).
    #[serde(default, skip_serializing)]
    pub login: Option<String>,
    #[serde(default, skip_serializing)]
    pub id: Option<u64>,
    /// The account's device list arrived here at least once, so devices
    /// that appear from now on are new (and announced).
    #[serde(default, skip_serializing)]
    pub listed: bool,
    /// What this device may do with files: the role of the enrollment key
    /// that signed it in (from the account server).
    #[serde(default, skip_serializing)]
    pub role: Role,
    /// This device's key (hex), as the server lists it.
    #[serde(default, skip_serializing)]
    pub key: Option<String>,
    /// This device's capabilities, if it's a managed device, as the
    /// server signed them (see [`Config::my_caps`]).
    #[serde(default, skip_serializing)]
    pub caps: Option<caps::Signed>,
    /// The key the server signs capabilities with (hex): the first one
    /// it gave, kept.
    #[serde(default, skip_serializing)]
    pub caps_key: Option<String>,
    /// When the server last listed this device (Unix ms): its
    /// capabilities hold for [`caps::HOLD_MS`] after.
    #[serde(default, skip_serializing)]
    pub caps_confirmed_ms: i64,
}

fn yes() -> bool {
    true
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for Config {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let download_dir = dirs::download_dir().unwrap_or_else(|| home.join("Downloads"));
        // A host device's account on Windows is shared with services of the
        // system's: its profile is not RemoteSync's to share.
        #[cfg(windows)]
        let shares = !crate::winservice::host::is();
        #[cfg(not(windows))]
        let shares = true;
        let home = shares.then_some(home);
        Config {
            name: default_device_name(),
            port: DEFAULT_PORT,
            download_dir,
            close_to_tray: true,
            read_receipts: true,
            chat_keep_days: 0,
            transport: Default::default(),
            respect_gitignore: true,
            shares: home
                .map(|path| Share {
                    name: "Home".into(),
                    path,
                    writable: true,
                })
                .into_iter()
                .collect(),
            peers: Vec::new(),
            people: Vec::new(),
            account: None,
            keyboard_mouse: Default::default(),
            remote_desktop: Default::default(),
            calls: Default::default(),
            tunnel: Default::default(),
            streams: Default::default(),
            notifications: Default::default(),
        }
    }
}

pub fn default_device_name() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .map(|h| h.trim_end_matches(".local").to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "remotesync-device".into())
}

/// The app's home directory: `$REMOTESYNC_HOME`, or the OS config directory
/// (`~/.config/remotesync`, `~/Library/Application Support/remotesync`,
/// `%APPDATA%\remotesync`).
pub fn home_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("REMOTESYNC_HOME") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("remotesync")
}

impl Config {
    pub fn load(home: &Path) -> Result<Config> {
        #[allow(unused_mut)]
        let mut cfg = Self::read(home)?;
        // A host device's unit says where received files go.
        #[cfg(target_os = "linux")]
        if let Some(place) = crate::received::place() {
            cfg.download_dir = place.folder;
        }
        #[cfg(windows)]
        if crate::winservice::host::is() {
            cfg.download_dir = crate::winservice::host::downloads();
        }
        Ok(cfg)
    }

    fn read(home: &Path) -> Result<Config> {
        let path = home.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut cfg: Config =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                let older = !cfg.peers.is_empty()
                    || !cfg.people.is_empty()
                    || cfg.account.as_ref().is_some_and(|a| a.id.is_some());
                // Lists from before state.redb: moved there, and out of
                // config.toml.
                if !crate::state::load(home, &mut cfg)? && older {
                    cfg.save(home)?;
                }
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                cfg.save(home)?;
                Ok(cfg)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Writes atomically (temp file + rename) so a crash mid-write can
    /// never leave a truncated config, which would lose every pairing.
    pub fn save(&self, home: &Path) -> Result<()> {
        std::fs::create_dir_all(home)?;
        let text = toml::to_string_pretty(self)?;
        let tmp = home.join(format!("{CONFIG_FILE}.tmp"));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, home.join(CONFIG_FILE))?;
        crate::state::save(home, self)
    }

    pub fn peer(&self, id: &str) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn peer_mut(&mut self, id: &str) -> Option<&mut Peer> {
        self.peers.iter_mut().find(|p| p.id == id)
    }

    pub fn person_of(&self, device: &str) -> Option<&Person> {
        self.people
            .iter()
            .find(|p| p.devices.iter().any(|d| d == device))
    }

    /// The conversation `device`'s messages belong to, as the app keys it
    /// (`person:<account ID>`, or the device's ID), and whether it is the
    /// conversation of the account's own devices.
    pub fn convo_of(&self, device: &str) -> (String, bool) {
        let key = match self.person_of(device) {
            Some(p) => format!("person:{}", p.id),
            None => device.to_string(),
        };
        (key, self.is_own_device(device))
    }

    /// The GitHub login of the person who uses `device`; none for a managed
    /// device, which nobody signs in on.
    pub fn person_behind(&self, device: &str) -> Option<String> {
        if !self.caller(device)?.user {
            return None;
        }
        if self.is_own_device(device) {
            return self.account.as_ref()?.login.clone();
        }
        self.person_of(device).map(|p| p.name.clone())
    }

    pub fn share(&self, name: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.name == name)
    }
}

#[cfg(test)]
mod relation_tests;
#[cfg(test)]
mod tests;
