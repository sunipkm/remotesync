//! Persistent per-device settings: this device's name and listening port,
//! the folders it exposes to paired devices ("shares"), and the list of
//! devices it has paired with.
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

/// How much a paired device may do here. Ordered: `Contact < Device`; a
/// pairing gets the lower of what the two sides chose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    /// Someone else's device: chat, and file offers this device's user
    /// accepts (and places) each time. No browsing, pulling or deleting.
    Contact,
    /// One of the user's own devices: browse, pull, push into folders,
    /// mirror. (Pairings from before contacts existed load as this.)
    #[default]
    Device,
}

/// A device this one has paired with. `id` is the hex BLAKE3 fingerprint
/// of the peer's TLS certificate: the connection is authenticated against
/// it on every connect, so a device on the network that merely claims the
/// same name is rejected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub relation: Relation,
    /// `host[:port]` entered by hand, for peers mDNS can't see (other
    /// subnets, VPNs, the public internet).
    #[serde(default)]
    pub manual_addr: Option<String>,
    /// Addresses this peer was last reached at, tried when it's not
    /// currently visible over mDNS.
    #[serde(default)]
    pub last_addrs: Vec<SocketAddr>,
    /// When this entry last changed (ms since the epoch), so the user's own
    /// devices can merge their contact books: the newest change wins.
    #[serde(default)]
    pub updated_ms: i64,
    /// The device's Ed25519 key (hex): its iroh endpoint ID, for reaching it
    /// outside the LAN. Known once it was seen through the account server
    /// or over iroh.
    #[serde(default)]
    pub key: Option<String>,
    /// Added through the account server (one of the account's devices, or
    /// a contact's), so the server's list decides whether it stays.
    #[serde(default)]
    pub via_account: bool,
    /// For contacts the server introduced: whether a pairing code was
    /// compared with this device (or another of that person's devices).
    /// Devices paired by code are verified.
    #[serde(default = "yes")]
    pub verified: bool,
}

/// A contact that was removed, remembered so syncing with the user's
/// other devices (or a contact re-introducing it) doesn't bring it back.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Removed {
    pub id: String,
    pub ms: i64,
}

/// A person: contact devices grouped under one name, purely on this
/// device. Their devices share one conversation, and messages to the
/// person go to all of them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Person {
    pub id: String,
    pub name: String,
    /// Device IDs (contacts); each device belongs to at most one person.
    #[serde(default)]
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Where incoming files land when the sender doesn't pick a
    /// destination (always the case for unpaired senders, whose transfers
    /// the user approves and may redirect in the accept prompt).
    pub download_dir: PathBuf,
    /// Let devices that aren't paired offer files. Each offer still needs
    /// to be accepted by hand; turning this off rejects them outright.
    #[serde(default = "yes")]
    pub accept_unpaired: bool,
    /// Hide to the tray instead of quitting when the window is closed.
    #[serde(default = "yes")]
    pub close_to_tray: bool,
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
    #[serde(default)]
    pub people: Vec<Person>,
    #[serde(default)]
    pub removed_contacts: Vec<Removed>,
    /// The account this device is signed in to, if any. The session token
    /// lives apart, in `session.token`.
    #[serde(default)]
    pub account: Option<AccountConfig>,
}

impl Default for Peer {
    fn default() -> Self {
        Peer {
            id: String::new(),
            name: String::new(),
            relation: Relation::default(),
            manual_addr: None,
            last_addrs: Vec::new(),
            updated_ms: 0,
            key: None,
            via_account: false,
            verified: true,
        }
    }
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
            accept_unpaired: true,
            close_to_tray: true,
            transport: Default::default(),
            respect_gitignore: true,
            shares: vec![Share {
                name: "Home".into(),
                path: home,
                writable: true,
            }],
            peers: Vec::new(),
            people: Vec::new(),
            removed_contacts: Vec::new(),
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

    /// Paired as one of the user's own devices (full access).
    pub fn is_own_device(&self, id: &str) -> bool {
        self.relation(id) == Some(Relation::Device)
    }

    /// Marks a contact entry as just changed (for syncing between the
    /// user's devices).
    pub fn touch(&mut self, id: &str) {
        let now = crate::chat::now_ms();
        if let Some(p) = self.peer_mut(id) {
            p.updated_ms = now;
        }
        self.removed_contacts.retain(|r| r.id != id);
    }

    /// Records a removed contact (see `Removed`).
    pub fn remember_removed(&mut self, id: &str, ms: i64) {
        match self.removed_contacts.iter_mut().find(|r| r.id == id) {
            Some(r) => r.ms = r.ms.max(ms),
            None => self.removed_contacts.push(Removed {
                id: id.to_string(),
                ms,
            }),
        }
    }

    pub fn removed_at(&self, id: &str) -> Option<i64> {
        self.removed_contacts
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.ms)
    }

    /// The person a device is grouped under, if any.
    pub fn person_of(&self, device: &str) -> Option<&Person> {
        self.people
            .iter()
            .find(|p| p.devices.iter().any(|d| d == device))
    }

    /// Groups `device` under the person called `name` (created if new;
    /// names match case-insensitively), or ungroups it (`None`). People
    /// left without devices are removed.
    pub fn set_person(&mut self, device: &str, name: Option<&str>) {
        for p in &mut self.people {
            p.devices.retain(|d| d != device);
        }
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            match self
                .people
                .iter_mut()
                .find(|p| p.name.eq_ignore_ascii_case(name))
            {
                Some(p) => p.devices.push(device.to_string()),
                None => self.people.push(Person {
                    id: crate::chat::new_id(),
                    name: name.to_string(),
                    devices: vec![device.to_string()],
                }),
            }
        }
        self.people.retain(|p| !p.devices.is_empty());
    }

    pub fn is_paired(&self, id: &str) -> bool {
        self.peer(id).is_some()
    }

    pub fn share(&self, name: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.name == name)
    }
}

#[cfg(test)]
mod relation_tests {
    use super::*;

    /// Pairings saved before contacts existed are the user's own devices;
    /// a pairing's relation is the lower of the two sides' choices.
    #[test]
    fn old_pairings_load_as_devices() {
        let old = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [[peers]]
            id = "ab"
            name = "bravo"
        "#;
        let cfg: Config = toml::from_str(old).unwrap();
        assert_eq!(cfg.relation("ab"), Some(Relation::Device));
        assert!(cfg.is_own_device("ab"));
        assert_eq!(cfg.relation("zz"), None);
        assert_eq!(Relation::Device.min(Relation::Contact), Relation::Contact);
        let saved = toml::to_string(&cfg).unwrap();
        assert!(saved.contains("relation = \"device\""));
    }

    #[test]
    fn people_group_devices() {
        let mut cfg = Config::default();
        cfg.set_person("laptop", Some("Maya"));
        cfg.set_person("phone", Some("maya")); // same person, any case
        cfg.set_person("tablet", Some("Sam"));
        assert_eq!(cfg.people.len(), 2);
        assert_eq!(cfg.person_of("phone").unwrap().devices, ["laptop", "phone"]);
        // Moving a device takes it out of its old person.
        cfg.set_person("tablet", Some("Maya"));
        assert_eq!(cfg.person_of("tablet").unwrap().name, "Maya");
        assert!(
            cfg.people.iter().all(|p| p.name != "Sam"),
            "empty person removed"
        );
        cfg.set_person("laptop", None);
        assert!(cfg.person_of("laptop").is_none());
        assert_eq!(cfg.person_of("phone").unwrap().devices, ["phone", "tablet"]);
    }
}
