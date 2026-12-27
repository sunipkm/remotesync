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

use anyhow::{Context, Result, bail};
use remotesync_coord::caps::{self, Caps};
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

/// What a device may do here, by this device's Accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// This device has no capabilities: the usual rules.
    Usual,
    /// Not accepted: nothing at all.
    Refused,
    /// Accepted, with this part.
    Gets(caps::Gets),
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

/// Remote desktop, to this device and from it, in `config.toml`
/// (`[remote_desktop]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteDesktop {
    /// The account's other devices may view and control this screen.
    #[serde(default = "yes")]
    pub allow: bool,
    /// The screen locks when the last session that controlled it ends.
    #[serde(default = "yes")]
    pub lock_on_disconnect: bool,
    /// What this device asks of the ones it views: the picture's and the
    /// sound's bitrate, in kbit/s.
    #[serde(default = "default_video_kbps")]
    pub video_kbps: u32,
    #[serde(default = "default_audio_kbps")]
    pub audio_kbps: u32,
    /// Frames per second, at most, asked of them.
    #[serde(default = "default_fps")]
    pub fps: u32,
}

fn default_video_kbps() -> u32 {
    20_000
}

fn default_audio_kbps() -> u32 {
    128
}

fn default_fps() -> u32 {
    30
}

impl RemoteDesktop {
    /// The frame rates that can be set.
    pub const FPS: std::ops::RangeInclusive<u32> = 10..=120;
    /// The bitrates that can be set, in kbit/s.
    pub const VIDEO_KBPS: std::ops::RangeInclusive<u32> = 500..=50_000;
    pub const AUDIO_KBPS: std::ops::RangeInclusive<u32> = 32..=256;

    /// The settings in `home`, for a program that isn't the node (remote
    /// desktop's viewer): only read, and the defaults if they can't be.
    pub fn read(home: &Path) -> RemoteDesktop {
        #[derive(Default, Deserialize)]
        struct File {
            #[serde(default)]
            remote_desktop: RemoteDesktop,
        }
        std::fs::read_to_string(home.join(CONFIG_FILE))
            .ok()
            .and_then(|text| toml::from_str::<File>(&text).ok())
            .unwrap_or_default()
            .remote_desktop
    }
}

impl Default for RemoteDesktop {
    fn default() -> Self {
        RemoteDesktop {
            allow: true,
            lock_on_disconnect: true,
            video_kbps: default_video_kbps(),
            audio_kbps: default_audio_kbps(),
            fps: default_fps(),
        }
    }
}

/// The microphone, speakers and camera of calls, in `config.toml`
/// (`[calls]`); none: the system's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<CallDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speakers: Option<CallDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<CallDevice>,
}

/// A device the user chose: the system's ID of it, and its name, shown
/// while it is not connected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallDevice {
    pub id: String,
    pub name: String,
}

impl Calls {
    /// The settings in `home`, for a program that isn't the node (the one
    /// that holds the call): only read; `None` if they can't be.
    pub fn read(home: &Path) -> Option<Calls> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            calls: Calls,
        }
        let text = std::fs::read_to_string(home.join(CONFIG_FILE)).ok()?;
        Some(toml::from_str::<File>(&text).ok()?.calls)
    }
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

    /// The relation with a paired device; `None` if it isn't paired.
    pub fn relation(&self, id: &str) -> Option<Relation> {
        self.peer(id).map(|p| p.relation)
    }

    /// This device's role.
    pub fn my_role(&self) -> Role {
        self.account.as_ref().map_or(Role::Both, |a| a.role)
    }

    /// A known device's role.
    pub fn role_of(&self, id: &str) -> Role {
        self.peer(id).map_or(Role::Both, |p| p.role)
    }

    /// Files may go from this device to `peer`: this one sends, it receives.
    pub fn may_send_to(&self, peer: &str) -> Result<()> {
        if !self.my_caps().map_or(self.my_role().sends(), |c| c.send) {
            bail!("this device does not send files");
        }
        if !self
            .caps_of(peer)
            .map_or(self.role_of(peer).receives(), |c| c.receive)
        {
            bail!("that device does not receive files");
        }
        Ok(())
    }

    /// Files may come from `peer` to this device: it sends, this one
    /// receives.
    pub fn may_take_from(&self, peer: &str) -> Result<()> {
        if !self
            .my_caps()
            .map_or(self.my_role().receives(), |c| c.receive)
        {
            bail!("this device does not receive files");
        }
        if !self
            .caps_of(peer)
            .map_or(self.role_of(peer).sends(), |c| c.send)
        {
            bail!("that device does not send files");
        }
        Ok(())
    }

    /// The server's key for capabilities.
    fn caps_key(&self) -> Option<[u8; 32]> {
        let hex = self.account.as_ref()?.caps_key.as_deref()?;
        remotesync_coord::ids::parse_hex(hex).ok()?.try_into().ok()
    }

    /// Signed capabilities, checked: the server's signature, for `device`
    /// (its key). Listed but not checkable: nothing allowed.
    /// Signed capabilities and the account they're for, checked: the
    /// server's signature, for `device` (its key). Listed but not
    /// checkable: nothing allowed, for no one (account 0).
    fn checked(&self, signed: Option<&caps::Signed>, device: Option<&str>) -> Option<(Caps, u64)> {
        let signed = signed?;
        let body = self
            .caps_key()
            .and_then(|k| signed.open(&k).ok())
            .filter(|b| Some(b.device.as_str()) == device);
        Some(body.map_or_else(
            || {
                (
                    Caps {
                        accept: caps::Accept::Selection(Vec::new()),
                        ..Caps::default()
                    },
                    0,
                )
            },
            |b| (b.caps, b.account),
        ))
    }

    /// Signed capabilities of device `key`, checked against the server's
    /// key; `None` if they don't check.
    pub fn verify_caps(&self, signed: &caps::Signed, key: &str) -> Option<Caps> {
        let body = signed.open(&self.caps_key()?).ok()?;
        (body.device == key).then_some(body.caps)
    }

    /// This device's capabilities and its sponsor (the account it's on),
    /// if it has any (a managed device).
    fn mine(&self) -> Option<(Caps, u64)> {
        let a = self.account.as_ref()?;
        let (caps, sponsor) = self.checked(a.caps.as_ref(), a.key.as_deref())?;
        // Not confirmed by the server for too long: no one at all.
        if crate::chat::now_ms() - a.caps_confirmed_ms > caps::HOLD_MS {
            return Some((
                Caps {
                    accept: caps::Accept::Selection(Vec::new()),
                    ..Caps::default()
                },
                0,
            ));
        }
        Some((caps, sponsor))
    }

    /// This device's capabilities, if it has any (a managed device);
    /// user devices have none and follow the usual rules.
    pub fn my_caps(&self) -> Option<Caps> {
        self.mine().map(|(c, _)| c)
    }

    /// A known device's capabilities, if it has any.
    pub fn caps_of(&self, id: &str) -> Option<Caps> {
        let p = self.peer(id)?;
        self.checked(p.caps.as_ref(), p.key.as_deref())
            .map(|(c, _)| c)
    }

    /// `peer` as its record here says: its account, and whether it's a
    /// managed device.
    fn caller<'a>(&self, peer: &'a str) -> Option<caps::Caller<'a>> {
        let p = self.peer(peer)?;
        Some(caps::Caller {
            id: peer,
            account: p.account,
            user: p.user && p.caps.is_none(),
        })
    }

    /// Whether `peer` is a managed device (signed capabilities listed for
    /// it): on a device without capabilities, it may not browse, chat or
    /// use the desktop's services (docs/CAPABILITIES.md).
    pub fn is_managed(&self, peer: &str) -> bool {
        self.peer(peer).is_some_and(|p| p.caps.is_some())
    }

    /// Whether `peer`'s capabilities are listed but fail the server's
    /// signature check (shown, never edited).
    pub fn caps_unverified(&self, peer: &str) -> bool {
        self.peer(peer).is_some_and(|p| {
            p.caps.as_ref().is_some_and(|s| {
                self.caps_key()
                    .and_then(|k| s.open(&k).ok())
                    .filter(|b| Some(b.device.as_str()) == p.key.as_deref())
                    .is_none()
            })
        })
    }

    /// Whether `peer` is on this device's sponsor's account (this device
    /// having capabilities).
    pub fn is_sponsors(&self, peer: &str) -> bool {
        match (self.mine(), self.peer(peer)) {
            (Some((_, sponsor)), Some(p)) => sponsor != 0 && p.account == sponsor,
            _ => false,
        }
    }

    /// What `peer` gets here, by this device's Accept (see
    /// docs/CAPABILITIES.md).
    pub fn grant(&self, peer: &str) -> Grant {
        let Some((caps, sponsor)) = self.mine() else {
            return Grant::Usual;
        };
        match self.caller(peer).and_then(|c| caps.granted(sponsor, c)) {
            Some(g) => Grant::Gets(g),
            None => Grant::Refused,
        }
    }

    /// What `peer` may do with this device's screen, if this device has
    /// capabilities (a host device): its sponsor's user devices control
    /// it, others get what Accept gives them.
    pub fn desktop(&self, peer: &str) -> Option<caps::Desktop> {
        let (caps, sponsor) = self.mine()?;
        Some(
            self.caller(peer)
                .map_or(caps::Desktop::None, |c| caps.desktop_for(sponsor, c)),
        )
    }

    /// Whether `peer` may SSH in, if this device has capabilities: its
    /// sponsor's devices always, the collaborators SSH In names.
    pub fn ssh_allowed(&self, peer: &str) -> Option<bool> {
        let (caps, sponsor) = self.mine()?;
        Some(
            self.caller(peer)
                .is_some_and(|c| caps.ssh_allowed(sponsor, c)),
        )
    }

    /// The device `query` names: an ID (4+ characters of it), the name of
    /// one of this account's devices, or `name@sponsor` for a
    /// collaborator's (or this account's, with its own login). A bare name
    /// never reaches a collaborator's device: theirs may share it.
    pub fn find_device(&self, query: &str) -> Option<String> {
        use remotesync_coord::names;
        let mine = self.account.as_ref().and_then(|a| a.login.clone());
        let (name, sponsor) = match names::split(query) {
            Some((n, s)) => (n, Some(s)),
            None => (query, None),
        };
        let alias = names::alias(name);
        let own =
            sponsor.is_none_or(|s| mine.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(s)));
        // A collaborator's device that lets this one in nowhere has no
        // name here (the server withholds it).
        let by_name = self.peers.iter().find(|p| {
            !p.name.is_empty()
                && names::alias(&p.name) == alias
                && if own {
                    p.relation == Relation::Device
                } else {
                    p.relation == Relation::Contact
                        && self.person_of(&p.id).is_some_and(|x| {
                            sponsor.is_some_and(|s| x.name.eq_ignore_ascii_case(s))
                        })
                }
        });
        if let Some(p) = by_name {
            return Some(p.id.clone());
        }
        // An ID, by its start (the short form's dash ignored).
        let q = query.to_lowercase().replace('-', "");
        (sponsor.is_none() && q.len() >= 4)
            .then(|| self.peers.iter().find(|p| p.id.starts_with(&q)))
            .flatten()
            .map(|p| p.id.clone())
    }

    /// One of this account's other devices (full access).
    pub fn is_own_device(&self, id: &str) -> bool {
        self.relation(id) == Some(Relation::Device)
    }

    /// The person a device belongs to.
    /// What this device's person may reach over SSH or tunnels on the
    /// collaborator's device `id`: on a managed device, what its
    /// capabilities give them (SSH In, listening ports in their Accept
    /// entry); on a user device, what it says it lets them reach. `None`:
    /// nothing, or not a collaborator's device.
    pub fn collaborator_access(&self, id: &str) -> Option<remotesync_coord::proto::Access> {
        let p = self.peer(id).filter(|p| p.relation == Relation::Contact)?;
        let me = self.account.as_ref().and_then(|a| a.id)?;
        let access = match self.caps_of(id) {
            Some(caps) => {
                let ports = caps
                    .granted(
                        p.account,
                        caps::Caller {
                            id: "",
                            account: me,
                            user: self.my_caps().is_none(),
                        },
                    )
                    .map(|g| g.tunnel)
                    .unwrap_or_default();
                remotesync_coord::proto::Access {
                    ssh: caps.ssh_in.contains(&me),
                    ports: ports
                        .iter()
                        .map(|(a, b)| {
                            if a == b {
                                a.to_string()
                            } else {
                                format!("{a}-{b}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                }
            }
            None => p.access.clone()?,
        };
        (access.ssh || !access.ports.is_empty()).then_some(access)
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

    #[test]
    fn roles_decide_which_way_files_go() {
        let text = r#"
            name = "nas"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://sync.example.org"
            role = "receiver"
            [[peers]]
            id = "inst"
            name = "spectrometer"
            role = "sender"
            [[peers]]
            id = "lab"
            name = "laptop"
        "#;
        let mut cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.my_role(), Role::Receiver);
        assert_eq!(cfg.role_of("lab"), Role::Both, "no role: both");
        // The instrument sends here; nothing goes back to it.
        assert!(cfg.may_take_from("inst").is_ok());
        assert!(cfg.may_send_to("inst").is_err());
        // A receiver gives nothing out, even to a device that does both.
        let why = cfg.may_send_to("lab").unwrap_err().to_string();
        assert!(why.contains("does not send"), "{why}");
        assert!(cfg.may_take_from("lab").is_ok());
        // As a sender itself: only out, and never to another sender.
        if let Some(a) = cfg.account.as_mut() {
            a.role = Role::Sender;
        }
        assert!(cfg.may_send_to("lab").is_ok());
        assert!(cfg.may_send_to("inst").is_err());
        assert!(cfg.may_take_from("lab").is_err());
    }

    #[test]
    fn a_collaborators_device_is_reached_only_where_it_lets_one_in() {
        let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://s"
            login = "ann"
            id = 7
            [[peers]]
            id = "cc33cc33"
            name = "bob-desktop"
            relation = "contact"
            account = 9
            user = true
            access = { ssh = true, ports = "5432" }
            [[peers]]
            id = "dd44dd44"
            name = ""
            relation = "contact"
            account = 9
            user = true
            [[people]]
            id = "9"
            name = "bob"
            devices = ["cc33cc33", "dd44dd44"]
        "#;
        let cfg: Config = toml::from_str(text).unwrap();
        let a = cfg.collaborator_access("cc33cc33").unwrap();
        assert!(a.ssh && a.ports == "5432");
        assert_eq!(cfg.collaborator_access("dd44dd44"), None);
        assert_eq!(
            cfg.find_device("bob-desktop@bob").as_deref(),
            Some("cc33cc33")
        );
        // Unnamed: no name, not even an empty one, reaches it.
        assert_eq!(cfg.find_device("@bob"), None);
        assert_eq!(cfg.find_device("-@bob"), None);
    }

    #[test]
    fn a_collaborators_device_is_name_at_sponsor() {
        let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://s"
            login = "ann"
            id = 7
            [[peers]]
            id = "aa11aa11"
            name = "lab-nas"
            account = 7
            [[peers]]
            id = "bb22bb22"
            name = "Lab NAS"
            account = 9
            relation = "contact"
            [[peers]]
            id = "cc33cc33"
            name = "scope"
            account = 9
            relation = "contact"
            [[people]]
            id = "7"
            name = "ann"
            devices = ["aa11aa11"]
            [[people]]
            id = "9"
            name = "bob"
            devices = ["bb22bb22", "cc33cc33"]
        "#;
        let cfg: Config = toml::from_str(text).unwrap();
        // A bare name: this account's devices only.
        assert_eq!(cfg.find_device("lab-nas").as_deref(), Some("aa11aa11"));
        assert_eq!(cfg.find_device("scope"), None);
        // name@sponsor: theirs (names compared as host labels); this
        // account's with its own login.
        assert_eq!(cfg.find_device("lab-nas@bob").as_deref(), Some("bb22bb22"));
        assert_eq!(cfg.find_device("scope@Bob").as_deref(), Some("cc33cc33"));
        assert_eq!(cfg.find_device("lab-nas@ann").as_deref(), Some("aa11aa11"));
        assert_eq!(cfg.find_device("scope@carol"), None);
        // IDs, by their start.
        assert_eq!(cfg.find_device("cc33").as_deref(), Some("cc33cc33"));
        assert_eq!(crate::tunnel::device_host("Lab NAS@Bob"), "lab-nas.bob");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calls_devices_are_kept_and_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Calls {
            speakers: Some(CallDevice {
                id: "{0.0.0}.{abc}".into(),
                name: "Headset \"Two\"".into(),
            }),
            ..Default::default()
        };
        let cfg = Config {
            calls: calls.clone(),
            ..Default::default()
        };
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            toml::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();
        assert_eq!(Calls::read(dir.path()), Some(calls));
        std::fs::write(dir.path().join(CONFIG_FILE), "name = \"studio\"\n").unwrap();
        assert_eq!(Calls::read(dir.path()), Some(Calls::default()));
    }

    #[test]
    fn remote_desktops_settings_are_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(RemoteDesktop::read(dir.path()), RemoteDesktop::default());
        // Written before the bitrates were settings, among others.
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "name = \"studio\"\n[remote_desktop]\nallow = false\nvideo_kbps = 5000\n",
        )
        .unwrap();
        let r = RemoteDesktop::read(dir.path());
        assert_eq!((r.allow, r.lock_on_disconnect), (false, true));
        assert_eq!((r.video_kbps, r.audio_kbps, r.fps), (5000, 128, 30));
    }
}
