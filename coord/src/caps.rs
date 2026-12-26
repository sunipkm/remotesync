//! What may be done with a managed device (docs/CAPABILITIES.md): its
//! capabilities, set by its sponsor (the account it's on) or an admin,
//! held and signed by the server. Each device checks the capabilities of
//! the device reaching it, and its own, from the signed copy.
//!
//! The server signs the exact JSON text of [`Signed::body`]; a device
//! checks that text against the server's key ([`crate::proto::ServerInfo`])
//! before reading it, so a newer server's extra fields don't break the
//! check.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::proto::Role;

/// How long a device's capabilities hold without the server confirming
/// them: then it takes no one in (SSH included) until it hears again.
pub const HOLD_MS: i64 = 7 * 24 * 3600 * 1000;

/// What the server signs, ahead of the body.
pub const CONTEXT: &[u8] = b"remotesync-caps-v1\0";

/// A range of ports, both ends included.
pub type Ports = (u16, u16);

/// Fields this version does not know, by name (see [`Caps::extra`]).
pub type Extra = std::collections::BTreeMap<String, serde_json::Value>;

/// Which devices: none, any, or these (device IDs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Devices {
    #[default]
    None,
    Any,
    Only(Vec<String>),
}

impl Devices {
    pub fn includes(&self, id: &str) -> bool {
        match self {
            Devices::None => false,
            Devices::Any => true,
            Devices::Only(ids) => ids.iter().any(|d| d == id),
        }
    }
}

/// Names, or prefixes of names: none, all, or these (protocol 1.4).
/// Topics and commands are matched by prefix (`gps/` covers `gps/fix`),
/// services by their whole name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Names {
    #[default]
    None,
    Any,
    Only(Vec<String>),
}

/// Remote Desktop: what callers may do with the device's screen
/// (docs/proposals/remotesync/host-device.md). Ordered: more is greater.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Desktop {
    #[default]
    None,
    /// The picture only.
    View,
    /// The picture and input.
    Control,
}

impl Desktop {
    fn is_none(&self) -> bool {
        *self == Desktop::None
    }
}

/// Longest name or prefix, and most of them in one list.
pub const NAME_MAX: usize = 64;
pub const NAMES_MAX: usize = 64;

impl Names {
    /// Whether `name` is one of these, whole.
    pub fn includes(&self, name: &str) -> bool {
        match self {
            Names::None => false,
            Names::Any => true,
            Names::Only(ns) => ns.iter().any(|n| n == name),
        }
    }

    /// Whether one of these is a prefix of `name`.
    pub fn covers(&self, name: &str) -> bool {
        match self {
            Names::None => false,
            Names::Any => true,
            Names::Only(ns) => ns.iter().any(|n| name.starts_with(n.as_str())),
        }
    }

    /// What both allow; `prefix`: matched by prefix (else whole names).
    pub fn intersect(&self, other: &Names, prefix: bool) -> Names {
        match (self, other) {
            (Names::None, _) | (_, Names::None) => Names::None,
            (Names::Any, n) | (n, Names::Any) => n.clone(),
            (Names::Only(a), Names::Only(b)) => {
                let mut out: Vec<String> = Vec::new();
                let within = |n: &String, of: &Names| {
                    if prefix { of.covers(n) } else { of.includes(n) }
                };
                for n in a.iter().filter(|n| within(n, other)) {
                    out.push(n.clone());
                }
                for n in b.iter().filter(|n| within(n, self)) {
                    if !out.contains(n) {
                        out.push(n.clone());
                    }
                }
                if out.is_empty() {
                    Names::None
                } else {
                    Names::Only(out)
                }
            }
        }
    }

    fn check(&self) -> Result<()> {
        if let Names::Only(ns) = self {
            if ns.len() > NAMES_MAX {
                bail!("too many names");
            }
            for n in ns {
                if n.is_empty()
                    || n.len() > NAME_MAX
                    || n.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    bail!("name {n:?}");
                }
            }
        }
        Ok(())
    }
}

/// What the device can do at most; who gets which of it is [`Accept`],
/// and SSH is apart ([`Caps::ssh_in`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// Takes files in (pushes, accepted offers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub receive: bool,
    /// Sends files out (pushes, offers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub send: bool,
    /// Its shares can be listed and read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub browse: bool,
    /// Listening Ports: ports others may connect to on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tunnel: Vec<Ports>,
    /// Incoming Ports: ports others may open on it, leading back to theirs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<Ports>,
    /// The devices it may SSH into.
    #[serde(default, skip_serializing_if = "is_none")]
    pub ssh_out: Devices,
    /// Who gets which of the above.
    #[serde(default, skip_serializing_if = "is_any")]
    pub accept: Accept,
    /// Collaborators (accounts) who may SSH into it, besides its sponsor
    /// (who always may), whatever `accept` says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_in: Vec<u64>,
    /// Stream In: streams may be opened to it (protocol 1.4).
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream_in: bool,
    /// Services: application services others may open streams to
    /// (protocol 1.4).
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub services: Names,
    /// Topics: bus topics others may subscribe to, by prefix (protocol 1.4).
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub topics: Names,
    /// Commands: bus commands others may call, by prefix (protocol 1.4).
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub commands: Names,
    /// Manage: it enrolls and configures a fleet of devices (protocol
    /// 1.4). The device's own, never given to callers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub manage: bool,
    /// Remote Desktop: its screen may be viewed, or controlled (protocol
    /// 1.8). Its sponsor's user devices control it whatever this says
    /// ([`Caps::desktop_for`]).
    #[serde(default, skip_serializing_if = "Desktop::is_none")]
    pub desktop: Desktop,
    /// Fields of a later version, kept as they are, so that saving these
    /// capabilities on a device that does not know them keeps them.
    #[serde(flatten, default, skip_serializing_if = "Extra::is_empty")]
    pub extra: Extra,
}

/// Who may reach the device, and with what.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accept {
    /// The sponsor's user devices, with everything.
    #[default]
    Any,
    /// These, each with its own part; no one else.
    Selection(Vec<Entry>),
}

/// One of [`Accept::Selection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub who: Who,
    /// Its part (within the device's own capabilities). Nothing set: a
    /// hello, the reachability check-in and the tests only.
    #[serde(default)]
    pub gets: Gets,
    /// Fields of a later version, kept as they are, so that saving these
    /// capabilities on a device that does not know them keeps them.
    #[serde(flatten, default, skip_serializing_if = "Extra::is_empty")]
    pub extra: Extra,
}

impl Entry {
    pub fn new(who: Who, gets: Gets) -> Entry {
        Entry {
            who,
            gets,
            extra: Extra::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    /// A person's user devices, including ones added later (the sponsor
    /// too).
    Person(u64),
    /// One of the sponsor's managed devices (its ID).
    Device(String),
}

/// What an entry gets; checked together with the device's [`Caps`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gets {
    #[serde(default, skip_serializing_if = "is_false")]
    pub receive: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub send: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub browse: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tunnel: Vec<Ports>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<Ports>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream_in: bool,
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub services: Names,
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub topics: Names,
    #[serde(default, skip_serializing_if = "Names::is_none")]
    pub commands: Names,
    #[serde(default, skip_serializing_if = "Desktop::is_none")]
    pub desktop: Desktop,
    /// Fields of a later version, kept as they are, so that saving these
    /// capabilities on a device that does not know them keeps them.
    #[serde(flatten, default, skip_serializing_if = "Extra::is_empty")]
    pub extra: Extra,
}

impl Names {
    fn is_none(&self) -> bool {
        *self == Names::None
    }
}

/// A device reaching one with capabilities, as the server lists it (never
/// as the caller says).
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub id: &'a str,
    pub account: u64,
    /// One of its person's own devices: signed in through GitHub, without
    /// capabilities. Otherwise a managed device (signed in with a key).
    pub user: bool,
}

impl Gets {
    /// Nothing given: for a collaborator, not even a hello.
    pub fn is_empty(&self) -> bool {
        *self == Gets::default()
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_none(d: &Devices) -> bool {
    *d == Devices::None
}

fn is_any(a: &Accept) -> bool {
    *a == Accept::Any
}

pub fn covers(ranges: &[Ports], port: u16) -> bool {
    ranges.iter().any(|&(a, b)| (a..=b).contains(&port))
}

impl Caps {
    /// A role's capabilities: what devices signed in before capabilities
    /// had (`both`: receive, send, browse).
    pub fn preset(role: Role) -> Caps {
        Caps {
            receive: role.receives(),
            send: role.sends(),
            browse: role == Role::Both,
            ..Caps::default()
        }
    }

    /// The nearest role, for apps that know only roles (1.1): sends and
    /// receives is `both`; a device that does neither shows as a sender
    /// (its own checks refuse the rest).
    pub fn role(&self) -> Role {
        match (self.send, self.receive) {
            (true, true) => Role::Both,
            (false, true) => Role::Receiver,
            _ => Role::Sender,
        }
    }

    /// What `caller` gets on the device (whose sponsor is `sponsor`):
    /// `None` if it isn't accepted at all. Within the device's own
    /// capabilities.
    pub fn granted(&self, sponsor: u64, caller: Caller) -> Option<Gets> {
        let gets = match &self.accept {
            // The sponsor's user devices, with everything.
            Accept::Any => (caller.account == sponsor && caller.user).then(|| Gets {
                receive: true,
                send: true,
                browse: true,
                tunnel: vec![(1, u16::MAX)],
                listen: vec![(1, u16::MAX)],
                stream_in: true,
                services: Names::Any,
                topics: Names::Any,
                commands: Names::Any,
                desktop: Desktop::Control,
                extra: Extra::new(),
            })?,
            Accept::Selection(entries) => entries
                .iter()
                .find(|e| match &e.who {
                    // A person: their own devices. A collaborator only
                    // with something given: not even a hello otherwise.
                    Who::Person(a) => {
                        *a == caller.account && caller.user && (*a == sponsor || !e.gets.is_empty())
                    }
                    // One of the sponsor's managed devices.
                    Who::Device(id) => id == caller.id && !caller.user && caller.account == sponsor,
                })?
                .gets
                .clone(),
        };
        Some(self.within(&gets))
    }

    /// `gets`, cut to what the device has.
    fn within(&self, gets: &Gets) -> Gets {
        Gets {
            receive: gets.receive && self.receive,
            send: gets.send && self.send,
            browse: gets.browse && self.browse,
            tunnel: intersect(&gets.tunnel, &self.tunnel),
            listen: intersect(&gets.listen, &self.listen),
            stream_in: gets.stream_in && self.stream_in,
            services: gets.services.intersect(&self.services, false),
            topics: gets.topics.intersect(&self.topics, true),
            commands: gets.commands.intersect(&self.commands, true),
            desktop: gets.desktop.min(self.desktop),
            extra: Extra::new(),
        }
    }

    /// What `caller` may do with the device's screen: its sponsor's user
    /// devices control it always, as SSH; others what Accept gives them,
    /// within the device's own. Nothing for a device that doesn't know its
    /// sponsor (0).
    pub fn desktop_for(&self, sponsor: u64, caller: Caller) -> Desktop {
        if sponsor == 0 {
            Desktop::None
        } else if caller.account == sponsor && caller.user {
            Desktop::Control
        } else {
            self.granted(sponsor, caller)
                .map_or(Desktop::None, |g| g.desktop)
        }
    }

    /// Whether `caller` may SSH in: the sponsor's devices always; the
    /// collaborators in `ssh_in`, from their own devices. No one, for a
    /// device that doesn't know its sponsor (0).
    pub fn ssh_allowed(&self, sponsor: u64, caller: Caller) -> bool {
        sponsor != 0
            && (caller.account == sponsor || (caller.user && self.ssh_in.contains(&caller.account)))
    }

    /// Whether the account `person` has anything here (to be shown the
    /// device): an entry, or SSH.
    pub fn mentions(&self, person: u64) -> bool {
        self.ssh_in.contains(&person) || self.entry_for(person).is_some()
    }

    /// `person`'s entry, if it gives them something.
    fn entry_for(&self, person: u64) -> Option<&Entry> {
        match &self.accept {
            Accept::Any => None,
            Accept::Selection(es) => es
                .iter()
                .find(|e| e.who == Who::Person(person) && !e.gets.is_empty()),
        }
    }

    /// The part collaborator `person` may know: what their entry gives
    /// them (within the device's own), whether they may SSH in, and which
    /// of their devices (`theirs`, IDs) it may SSH into. Nothing of anyone
    /// else's, nor the rest of the device's.
    pub fn for_person(&self, person: u64, theirs: &[String]) -> Caps {
        let gets = self.entry_for(person).map(|e| self.within(&e.gets));
        let g = gets.clone().unwrap_or_default();
        Caps {
            receive: g.receive,
            send: g.send,
            browse: g.browse,
            tunnel: g.tunnel.clone(),
            listen: g.listen.clone(),
            stream_in: g.stream_in,
            services: g.services.clone(),
            topics: g.topics.clone(),
            commands: g.commands.clone(),
            desktop: g.desktop,
            manage: false,
            extra: Extra::new(),
            ssh_out: match &self.ssh_out {
                Devices::None => Devices::None,
                out => {
                    let ids: Vec<String> = theirs
                        .iter()
                        .filter(|id| out.includes(id))
                        .cloned()
                        .collect();
                    if ids.is_empty() {
                        Devices::None
                    } else {
                        Devices::Only(ids)
                    }
                }
            },
            accept: Accept::Selection(
                gets.map(|gets| Entry {
                    who: Who::Person(person),
                    gets,
                    extra: Extra::new(),
                })
                .into_iter()
                .collect(),
            ),
            ssh_in: self
                .ssh_in
                .iter()
                .copied()
                .filter(|a| *a == person)
                .collect(),
        }
    }

    /// Whether nothing is given: no capability, and no SSH for
    /// collaborators (Accept alone gives nothing).
    pub fn is_empty(&self) -> bool {
        Caps {
            accept: Accept::Any,
            ..self.clone()
        } == Caps::default()
    }

    /// The fields this version does not know (see [`Caps::extra`]), with
    /// where they are: `manage2`, `accept[0].gets.x`.
    pub fn unknown(&self) -> Vec<String> {
        let mut out: Vec<String> = self.extra.keys().cloned().collect();
        if let Accept::Selection(es) = &self.accept {
            for (i, e) in es.iter().enumerate() {
                out.extend(e.extra.keys().map(|k| format!("accept[{i}].{k}")));
                out.extend(e.gets.extra.keys().map(|k| format!("accept[{i}].gets.{k}")));
            }
        }
        out
    }

    /// Ranges in order, each port once; an empty or backwards range is a
    /// mistake.
    pub fn check(&self) -> Result<()> {
        let entries = match &self.accept {
            Accept::Any => &[][..],
            Accept::Selection(es) => es,
        };
        let all = self.tunnel.iter().chain(&self.listen).chain(
            entries
                .iter()
                .flat_map(|e| e.gets.tunnel.iter().chain(&e.gets.listen)),
        );
        for &(a, b) in all {
            if a == 0 || a > b {
                bail!("port range {a}-{b}");
            }
        }
        let gets = entries.iter().map(|e| &e.gets);
        for n in [&self.services, &self.topics, &self.commands]
            .into_iter()
            .chain(gets.flat_map(|g| [&g.services, &g.topics, &g.commands]))
        {
            n.check()?;
        }
        Ok(())
    }
}

/// The ports in both lists.
fn intersect(a: &[Ports], b: &[Ports]) -> Vec<Ports> {
    let mut out = Vec::new();
    for &(a0, a1) in a {
        for &(b0, b1) in b {
            let (lo, hi) = (a0.max(b0), a1.min(b1));
            if lo <= hi {
                out.push((lo, hi));
            }
        }
    }
    out
}

/// What the server's previous key signs to vouch for its new one.
pub const HANDOVER_CONTEXT: &[u8] = b"remotesync-caps-key-handover-v1\0";

/// The server's previous signing key vouching for its current one: a
/// device that kept the previous key follows it to the new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handover {
    /// The previous key (hex).
    pub prev: String,
    /// Hex Ed25519 signature by `prev` over [`HANDOVER_CONTEXT`] + the new
    /// key's 32 bytes.
    pub sig: String,
}

impl Handover {
    pub fn new(prev: [u8; 32], new: &[u8; 32], sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Handover {
        Handover {
            prev: remotesync_net::remote::hex(&prev),
            sig: remotesync_net::remote::hex(&sign(&[HANDOVER_CONTEXT, new].concat())),
        }
    }

    /// Whether `pinned` (the key a device kept) vouches for `new`.
    pub fn vouches(&self, pinned: &[u8; 32], new: &[u8; 32]) -> bool {
        if self.prev != remotesync_net::remote::hex(pinned) {
            return false;
        }
        let Some(sig) = crate::ids::parse_hex(&self.sig)
            .ok()
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
        else {
            return false;
        };
        remotesync_net::identity::verify(pinned, &[HANDOVER_CONTEXT, new].concat(), &sig)
    }
}

/// The key a device should hold after following `chain` (oldest first)
/// from `pinned` to the server's `current` key: `current` when it is
/// `pinned`, or when every handover from `pinned` onwards verifies, each
/// vouching for the next one's `prev` and the last for `current`.
/// `None` when nothing vouches for `current`.
pub fn follow(pinned: &[u8; 32], current: &[u8; 32], chain: &[Handover]) -> Option<[u8; 32]> {
    if pinned == current {
        return Some(*current);
    }
    let start = chain
        .iter()
        .position(|h| h.prev == remotesync_net::remote::hex(pinned))?;
    let mut held = *pinned;
    for (i, h) in chain.iter().enumerate().skip(start) {
        let next: [u8; 32] = match chain.get(i + 1) {
            Some(n) => crate::ids::parse_hex(&n.prev).ok()?.try_into().ok()?,
            None => *current,
        };
        if !h.vouches(&held, &next) {
            return None;
        }
        held = next;
    }
    (held == *current).then_some(held)
}

/// A device's capabilities as the server signed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    /// JSON of [`Body`], exactly as signed.
    pub body: String,
    /// Hex Ed25519 signature over [`CONTEXT`] + `body`.
    pub sig: String,
}

/// What the server signs: whose capabilities, which, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    /// The device's key (hex).
    pub device: String,
    /// The account it's on: its sponsor.
    #[serde(default)]
    pub account: u64,
    pub caps: Caps,
    /// When signed (Unix milliseconds): the newest wins.
    pub issued_ms: i64,
}

impl Signed {
    /// Signs `body` with `sign` (the server's key).
    pub fn new(body: &Body, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Signed {
        let body = serde_json::to_string(body).unwrap_or_default();
        let sig = sign(&[CONTEXT, body.as_bytes()].concat());
        Signed {
            body,
            sig: remotesync_net::remote::hex(&sig),
        }
    }

    /// The body, if the server whose key is `server_key` signed it.
    pub fn open(&self, server_key: &[u8; 32]) -> Result<Body> {
        let sig: [u8; 64] = crate::ids::parse_hex(&self.sig)?
            .try_into()
            .map_err(|_| anyhow!("bad signature length"))?;
        let msg = [CONTEXT, self.body.as_bytes()].concat();
        if !remotesync_net::identity::verify(server_key, &msg, &sig) {
            bail!("capabilities not signed by this server");
        }
        Ok(serde_json::from_str(&self.body)?)
    }

    /// The body, unchecked (for showing; never for deciding).
    pub fn peek(&self) -> Option<Body> {
        serde_json::from_str(&self.body).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7; 32])
    }

    #[test]
    fn signed_capabilities_check_and_refuse_edits() {
        use ed25519_dalek::Signer;
        let k = key();
        let body = Body {
            device: "ab".into(),
            account: 1,
            caps: Caps {
                receive: true,
                tunnel: vec![(8080, 8080)],
                ssh_in: vec![9],
                ..Caps::default()
            },
            issued_ms: 1,
        };
        let s = Signed::new(&body, |m| k.sign(m).to_bytes());
        let public = k.verifying_key().to_bytes();
        assert_eq!(s.open(&public).unwrap(), body);
        // Edited: refused.
        let mut edited = s.clone();
        edited.body = edited.body.replace("8080", "22");
        assert!(edited.open(&public).is_err());
        // Another server's key: refused.
        assert!(s.open(&[9; 32]).is_err());
    }

    #[test]
    fn a_new_key_is_followed_only_with_the_old_ones_word() {
        use ed25519_dalek::Signer;
        let old = key();
        let new = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let (o, n) = (
            old.verifying_key().to_bytes(),
            new.verifying_key().to_bytes(),
        );
        let h = Handover::new(o, &n, |m| old.sign(m).to_bytes());
        assert!(h.vouches(&o, &n));
        // Not for another key, nor from a device that kept another.
        assert!(!h.vouches(&o, &[3; 32]));
        assert!(!h.vouches(&n, &n));
        // Signed by the new key itself: no.
        let forged = Handover::new(o, &n, |m| new.sign(m).to_bytes());
        assert!(!forged.vouches(&o, &n));
    }

    #[test]
    fn a_chain_of_new_keys_is_followed_from_any_kept_key() {
        use ed25519_dalek::Signer;
        let k: Vec<_> = (1..=3u8)
            .map(|i| ed25519_dalek::SigningKey::from_bytes(&[i; 32]))
            .collect();
        let p: Vec<[u8; 32]> = k.iter().map(|k| k.verifying_key().to_bytes()).collect();
        let chain = vec![
            Handover::new(p[0], &p[1], |m| k[0].sign(m).to_bytes()),
            Handover::new(p[1], &p[2], |m| k[1].sign(m).to_bytes()),
        ];
        // Kept the current key, or an older one: followed to the current.
        assert_eq!(follow(&p[2], &p[2], &chain), Some(p[2]));
        assert_eq!(follow(&p[1], &p[2], &chain), Some(p[2]));
        assert_eq!(follow(&p[0], &p[2], &chain), Some(p[2]));
        // A key the chain doesn't start from, or a current key it doesn't
        // reach: nothing vouches.
        assert_eq!(follow(&[9; 32], &p[2], &chain), None);
        assert_eq!(follow(&p[0], &[9; 32], &chain), None);
        // A broken link: refused.
        let mut broken = chain.clone();
        broken[1] = Handover::new(p[1], &p[2], |m| k[2].sign(m).to_bytes());
        assert_eq!(follow(&p[0], &p[2], &broken), None);
        assert_eq!(follow(&p[0], &p[2], &[]), None);
    }

    #[test]
    fn roles_and_presets() {
        for r in [Role::Both, Role::Sender, Role::Receiver] {
            assert_eq!(Caps::preset(r).role(), r);
        }
        assert!(Caps::preset(Role::Both).browse);
        assert!(!Caps::preset(Role::Receiver).browse);
        assert!(covers(&[(22, 22), (8000, 8100)], 8050));
        assert!(!covers(&[(22, 22), (8000, 8100)], 8101));
        assert!(Caps::default().is_empty());
        assert_eq!(serde_json::to_string(&Caps::default()).unwrap(), "{}");
    }

    const SPONSOR: u64 = 1;
    const ALICE: u64 = 2;

    fn app(account: u64) -> Caller<'static> {
        Caller {
            id: "app",
            account,
            user: true,
        }
    }

    fn cli<'a>(id: &'a str, account: u64) -> Caller<'a> {
        Caller {
            id,
            account,
            user: false,
        }
    }

    #[test]
    fn accept_any_is_the_sponsors_app_devices() {
        let caps = Caps {
            receive: true,
            tunnel: vec![(8080, 8080)],
            ..Caps::default()
        };
        let g = caps.granted(SPONSOR, app(SPONSOR)).unwrap();
        // Everything the device has, no more.
        assert!(g.receive && !g.send && !g.browse);
        assert_eq!(g.tunnel, vec![(8080, 8080)]);
        // Not collaborators, nor managed devices (the sponsor's too).
        assert!(caps.granted(SPONSOR, app(ALICE)).is_none());
        assert!(caps.granted(SPONSOR, cli("box", SPONSOR)).is_none());
    }

    #[test]
    fn fields_of_a_later_version_are_kept() {
        let text = r#"{"receive":true,"radio":{"band":"L1"},"accept":{"selection":[{"who":{"person":2},"gets":{"receive":true,"radio":true},"note":"x"}]}}"#;
        let caps: Caps = serde_json::from_str(text).unwrap();
        assert_eq!(
            caps.unknown(),
            ["radio", "accept[0].note", "accept[0].gets.radio"]
        );
        // Saved again, as by an app that doesn't know them: all kept.
        let again: serde_json::Value = serde_json::to_value(&caps).unwrap();
        assert_eq!(
            again,
            serde_json::from_str::<serde_json::Value>(text).unwrap()
        );
        // Not something a caller is given.
        let caller = Caller {
            id: "x",
            account: 2,
            user: true,
        };
        assert!(caps.granted(1, caller).unwrap().extra.is_empty());
        assert!(
            !Caps {
                extra: caps.extra.clone(),
                ..Caps::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn a_selection_gives_each_entry_its_part() {
        let entry = Entry::new;
        let mut caps = Caps {
            receive: true,
            send: true,
            browse: true,
            tunnel: vec![(8000, 8100)],
            ssh_out: Devices::Any,
            accept: Accept::Selection(vec![
                entry(
                    Who::Person(ALICE),
                    Gets {
                        browse: true,
                        tunnel: vec![(8090, 9000)],
                        ..Gets::default()
                    },
                ),
                entry(
                    Who::Device("inst".into()),
                    Gets {
                        receive: true,
                        tunnel: vec![(8050, 9000)],
                        ..Gets::default()
                    },
                ),
            ]),
            ..Caps::default()
        };
        // Alice: her part. The sponsor isn't listed: nothing.
        let g = caps.granted(SPONSOR, app(ALICE)).unwrap();
        assert!(g.browse && !g.receive);
        assert!(caps.granted(SPONSOR, app(SPONSOR)).is_none());
        // The sponsor's managed device: its part, within the device's.
        let g = caps.granted(SPONSOR, cli("inst", SPONSOR)).unwrap();
        assert!(g.receive && !g.send);
        assert_eq!(g.tunnel, vec![(8050, 8100)]);
        // The same ID on another account's managed device: no.
        assert!(caps.granted(SPONSOR, cli("inst", ALICE)).is_none());
        // Alice is sent only her part: her entry, the device cut to it, and
        // SSH Out to her devices only.
        assert!(caps.mentions(ALICE) && !caps.mentions(3));
        let hers = caps.for_person(ALICE, &["hers".into()]);
        assert!(hers.browse && !hers.receive && !hers.send);
        assert_eq!(hers.tunnel, vec![(8090, 8100)]);
        assert_eq!(hers.ssh_out, Devices::Only(vec!["hers".into()]));
        assert!(matches!(&hers.accept, Accept::Selection(es) if es.len() == 1));
        // An entry that gives a collaborator nothing: not even a hello,
        // nor shown the device. The sponsor's own: a hello.
        caps.accept = Accept::Selection(vec![
            entry(Who::Person(ALICE), Gets::default()),
            entry(Who::Person(SPONSOR), Gets::default()),
        ]);
        assert!(caps.granted(SPONSOR, app(ALICE)).is_none());
        assert!(!caps.mentions(ALICE));
        assert_eq!(caps.granted(SPONSOR, app(SPONSOR)), Some(Gets::default()));
    }

    #[test]
    fn names_match_and_intersect() {
        let only = |ns: &[&str]| Names::Only(ns.iter().map(|n| n.to_string()).collect());
        assert!(only(&["gps/"]).covers("gps/fix") && !only(&["gps/"]).includes("gps/fix"));
        assert!(!Names::None.covers("x") && Names::Any.covers("x"));
        // By prefix: the narrower of each pair.
        assert_eq!(
            only(&["gps/"]).intersect(&only(&["gps/fix", "temp/"]), true),
            only(&["gps/fix"])
        );
        assert_eq!(
            only(&["gps/fix"]).intersect(&only(&["gps/"]), true),
            only(&["gps/fix"])
        );
        assert_eq!(Names::Any.intersect(&only(&["a"]), true), only(&["a"]));
        assert_eq!(only(&["a"]).intersect(&only(&["b"]), false), Names::None);
        // Whole names: no prefixes.
        assert_eq!(
            only(&["nasd"]).intersect(&only(&["nasd-link"]), false),
            Names::None
        );
        assert!(only(&[""]).check().is_err() && only(&["a b"]).check().is_err());
    }

    #[test]
    fn new_capabilities_are_granted_within_the_devices() {
        let caps = Caps {
            stream_in: true,
            topics: Names::Only(vec!["gps/".into()]),
            manage: true,
            accept: Accept::Selection(vec![Entry {
                who: Who::Device("inst".into()),
                gets: Gets {
                    stream_in: true,
                    services: Names::Any,
                    topics: Names::Any,
                    commands: Names::Any,
                    ..Gets::default()
                },
                extra: Extra::new(),
            }]),
            ..Caps::default()
        };
        let g = caps.granted(SPONSOR, cli("inst", SPONSOR)).unwrap();
        assert!(g.stream_in);
        assert_eq!(g.topics, Names::Only(vec!["gps/".into()]));
        // The device has no services or commands: none given.
        assert_eq!(g.services, Names::None);
        assert_eq!(g.commands, Names::None);
        // Accept Any: the sponsor's user devices get all the device has.
        let any = Caps {
            accept: Accept::Any,
            ..caps.clone()
        };
        let g = any.granted(SPONSOR, app(SPONSOR)).unwrap();
        assert!(g.stream_in && g.topics == Names::Only(vec!["gps/".into()]));
        // Manage is never shown to a collaborator.
        assert!(!caps.for_person(ALICE, &[]).manage);
        // Older devices: the new fields are left out when unset.
        assert_eq!(serde_json::to_string(&Gets::default()).unwrap(), "{}");
    }

    #[test]
    fn ssh_is_the_sponsor_and_picked_collaborators_whatever_accept_says() {
        let caps = Caps {
            accept: Accept::Selection(vec![]),
            ssh_in: vec![ALICE],
            ..Caps::default()
        };
        assert!(caps.ssh_allowed(SPONSOR, app(SPONSOR)));
        assert!(caps.ssh_allowed(SPONSOR, cli("box", SPONSOR)));
        assert!(caps.ssh_allowed(SPONSOR, app(ALICE)));
        // Their user devices only.
        assert!(!caps.ssh_allowed(SPONSOR, cli("hers", ALICE)));
        assert!(!caps.ssh_allowed(SPONSOR, app(3)));
        // A device that can't tell its sponsor: no one.
        assert!(!caps.ssh_allowed(0, app(0)));
    }

    #[test]
    fn the_sponsor_controls_the_screen_and_others_get_what_accept_gives() {
        let sponsor = Caller {
            id: "s",
            account: 1,
            user: true,
        };
        let friend = Caller {
            id: "f",
            account: 2,
            user: true,
        };
        let managed = Caller {
            id: "m",
            account: 1,
            user: false,
        };
        // No capability at all: the sponsor's user devices still control.
        let none = Caps::default();
        assert_eq!(none.desktop_for(1, sponsor), Desktop::Control);
        assert_eq!(none.desktop_for(1, friend), Desktop::None);
        assert_eq!(none.desktop_for(1, managed), Desktop::None);
        // A device that doesn't know its sponsor: no one.
        assert_eq!(none.desktop_for(0, sponsor), Desktop::None);
        // A collaborator given Control, on a device that allows View only.
        let view = Caps {
            desktop: Desktop::View,
            accept: Accept::Selection(vec![Entry::new(
                Who::Person(2),
                Gets {
                    desktop: Desktop::Control,
                    ..Gets::default()
                },
            )]),
            ..Caps::default()
        };
        assert_eq!(view.desktop_for(1, friend), Desktop::View);
        assert_eq!(view.desktop_for(1, sponsor), Desktop::Control);
        // What the collaborator may know of it.
        assert_eq!(view.for_person(2, &[]).desktop, Desktop::View);
        // Written only when set, and read back.
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains("\"desktop\":\"view\""));
        assert_eq!(serde_json::from_str::<Caps>(&json).unwrap(), view);
        assert!(!serde_json::to_string(&none).unwrap().contains("desktop"));
    }
}
