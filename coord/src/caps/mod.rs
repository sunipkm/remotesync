//! What may be done with a managed device (docs/CAPABILITIES.md): its
//! capabilities, set by its sponsor (the account it's on) or an admin,
//! held and signed by the server. Each device checks the capabilities of
//! the device reaching it, and its own, from the signed copy.
//!
//! The server signs the exact JSON text of [`Signed::body`]; a device
//! checks that text against the server's key ([`crate::proto::ServerInfo`])
//! before reading it, so a newer server's extra fields don't break the
//! check.

mod names;
mod signed;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::proto::Role;

pub use names::{NAME_MAX, NAMES_MAX, Names};
pub use signed::{Body, CONTEXT, HANDOVER_CONTEXT, Handover, Signed, follow};

/// How long a device's capabilities hold without the server confirming
/// them: then it takes no one in (SSH included) until it hears again.
pub const HOLD_MS: i64 = 7 * 24 * 3600 * 1000;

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

#[cfg(test)]
mod tests;
