//! Managing the account: its devices, enrollment keys and collaborators.

use anyhow::{Result, anyhow, bail};
use remotesync_coord::proto::{ClientMsg, Role};
use remotesync_net::remote::hex;

use crate::Locked;
use crate::node::Node;

impl Node {
    /// Tells the account server this device's name (its own; the server
    /// only takes a device's name from the device itself). Nothing to do
    /// when not signed in.
    pub fn publish_name(&self, name: &str) {
        let key = hex(&self.identity.public_key());
        if let Err(e) = self.send_server(ClientMsg::Rename {
            key,
            name: clean_name(name),
        }) {
            log::debug!("publishing this device's name: {e:#}");
        }
    }

    /// Approves a device waiting to join the account (it signed in with a
    /// GitHub code or token).
    pub fn approve_account_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::Approve { key: key.into() })
    }

    pub fn remove_account_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::Remove { key: key.into() })
    }

    pub fn invite_contact(&self, login: &str) -> Result<()> {
        self.send_server(ClientMsg::Invite {
            login: login.into(),
        })
    }

    pub fn answer_invite(&self, account: u64, accept: bool) -> Result<()> {
        self.send_server(ClientMsg::Answer { account, accept })
    }

    /// Creates an enrollment key for one device, valid for `hours` (0:
    /// until used or revoked). This device makes the secret and sends the
    /// server only its hash; once the server confirms, the key is in
    /// `State::new_key`.
    pub fn create_enroll_key(
        &self,
        name: &str,
        hours: u32,
        role: Role,
        caps: Option<remotesync_coord::caps::Caps>,
    ) -> Result<()> {
        if caps.as_ref().is_some_and(|c| c.is_empty()) {
            bail!("Capabilities required");
        }
        use remotesync_coord::keys;
        let name = keys::name(name).map_err(|e| anyhow!(e))?;
        let (id, secret) = {
            let mut st = self.account.locked();
            if keys::name_taken(&name, st.keys.iter().map(|k| k.label.as_str())) {
                bail!("you already have a key named “{name}”");
            }
            st.new_key = None;
            let id = hex(&rand::random::<[u8; 4]>());
            let secret = hex(&rand::random::<[u8; 24]>());
            st.pending_keys
                .insert(id.clone(), (secret.clone(), name.clone()));
            (id, secret)
        };
        self.send_server(ClientMsg::CreateKey {
            hash: keys::hash(&secret),
            id,
            label: name,
            hours,
            role,
            caps,
        })
    }

    /// Takes a managed device over, as an owner: it moves to this account.
    pub fn take_over_device(&self, key: &str) -> Result<()> {
        self.send_server(ClientMsg::TakeOver { key: key.into() })
    }

    /// Sets a managed device's capabilities (as its sponsor; see
    /// docs/CAPABILITIES.md). `key`: the device's key on the account.
    pub fn set_device_caps(&self, key: &str, caps: remotesync_coord::caps::Caps) -> Result<()> {
        caps.check()?;
        self.send_server(ClientMsg::SetCaps {
            key: key.into(),
            caps,
        })
    }

    pub fn revoke_enroll_key(&self, id: &str) -> Result<()> {
        self.send_server(ClientMsg::RevokeKey { id: id.into() })
    }

    pub fn remove_contact_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::RemoveContact { account })
    }

    /// Ends any collaboration or request with `account`, and drops its
    /// requests from now on (it isn't told it's blocked).
    pub fn block_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::Block { account })
    }

    pub fn unblock_account(&self, account: u64) -> Result<()> {
        self.send_server(ClientMsg::Unblock { account })
    }
}

/// A device name as the account server keeps it: no control characters, at
/// most 64 characters, trimmed (`device` if nothing's left).
pub fn clean_name(name: &str) -> String {
    let n: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if n.is_empty() { "device".into() } else { n }
}
