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

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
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
    #[serde(default)]
    pub peers: Vec<Peer>,
    /// This account and each collaborator, with their devices.
    #[serde(default)]
    pub people: Vec<Person>,
    /// The account this device is signed in to, if any. The session token
    /// lives apart, in `session.token`.
    #[serde(default)]
    pub account: Option<AccountConfig>,
}

/// Where this device's account lives.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountConfig {
    /// The coordination server, e.g. `https://sync.example.org`.
    pub server: String,
    /// GitHub login and numeric ID, once signed in.
    #[serde(default)]
    pub login: Option<String>,
    #[serde(default)]
    pub id: Option<u64>,
    /// The account's device list arrived here at least once, so devices
    /// that appear from now on are new (and announced).
    #[serde(default)]
    pub listed: bool,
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
        Config {
            name: default_device_name(),
            port: DEFAULT_PORT,
            download_dir,
            close_to_tray: true,
            read_receipts: true,
            chat_keep_days: 0,
            transport: Default::default(),
            respect_gitignore: true,
            shares: vec![Share {
                name: "Home".into(),
                path: home,
                writable: true,
            }],
            peers: Vec::new(),
            people: Vec::new(),
            account: None,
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
        let path = home.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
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
        Ok(())
    }

    pub fn peer(&self, id: &str) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn peer_mut(&mut self, id: &str) -> Option<&mut Peer> {
        self.peers.iter_mut().find(|p| p.id == id)
    }

    /// The relation with a paired device; `None` if it isn't paired.
    pub fn relation(&self, id: &str) -> Option<Relation> {
        self.peer(id).map(|p| p.relation)
    }

    /// One of this account's other devices (full access).
    pub fn is_own_device(&self, id: &str) -> bool {
        self.relation(id) == Some(Relation::Device)
    }

    /// The person a device belongs to.
    pub fn person_of(&self, device: &str) -> Option<&Person> {
        self.people
            .iter()
            .find(|p| p.devices.iter().any(|d| d == device))
    }

    pub fn share(&self, name: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.name == name)
    }
}

#[cfg(test)]
mod relation_tests {
    use super::*;

    #[test]
    fn peers_load_and_relations_order() {
        let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [[peers]]
            id = "ab"
            name = "bravo"
            account = 7
            [[people]]
            id = "7"
            name = "ann"
            devices = ["ab"]
        "#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.relation("ab"), Some(Relation::Device));
        assert!(cfg.is_own_device("ab"));
        assert_eq!(cfg.relation("zz"), None);
        assert_eq!(cfg.person_of("ab").unwrap().name, "ann");
        assert!(Relation::Contact < Relation::Device);
    }
}
