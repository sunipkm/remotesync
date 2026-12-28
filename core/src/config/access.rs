//! What each device may do here, and where: roles, and the capabilities the
//! server signs.

use anyhow::{Result, bail};
use remotesync_coord::caps;
use remotesync_coord::caps::Caps;
use remotesync_coord::proto::Role;

use super::{Config, Relation};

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

impl Config {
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
    pub(super) fn caller<'a>(&self, peer: &'a str) -> Option<caps::Caller<'a>> {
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

    /// Whether `peer` can know this device, and so let it connect: always,
    /// except a collaborator's device when this one has capabilities that
    /// give the collaborator nothing (the server doesn't list it to them).
    pub fn is_shown_to(&self, peer: &str) -> bool {
        match (self.mine(), self.peer(peer)) {
            (Some((caps, _)), Some(p)) => {
                p.relation != Relation::Contact || caps.mentions(p.account)
            }
            _ => true,
        }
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
}
