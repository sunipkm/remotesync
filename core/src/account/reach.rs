//! Reaching devices through the account: the relay, presence and
//! introductions, and which of its devices are online.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use remotesync_coord::ids;
use remotesync_coord::proto::{ClientMsg, DeviceInfo, ServerInfo};
use remotesync_net::remote::{PeerAddr, hex, parse_key};

use super::read_session;
use crate::Locked;
use crate::node::Node;
use crate::transport::Stream;

impl Node {
    /// Gives the endpoint the account's relay once signed in, and keeps the
    /// server told where this device can be reached.
    pub(super) async fn ensure_remote(self: &Arc<Self>, info: &ServerInfo) -> Result<()> {
        let held = self.account.locked().remote.clone();
        if let Some(remote) = held {
            // Signed in again: attempts that failed while the server didn't
            // pass their offers on may work now.
            remote.punch_reset();
            return Ok(());
        }
        let remote = self.bind_endpoint().await?;
        match &info.relay_url {
            Some(url) => {
                remote
                    .set_relay(url, read_session(&self.home), info.relay_quic_port)
                    .await?
            }
            None => remote.clear_relay().await,
        }
        let endpoint = {
            let mut st = self.account.locked();
            st.remote = Some(remote.clone());
            st.endpoints += 1;
            st.endpoints
        };
        self.local_paths();

        if self.account.locked().passive {
            return Ok(());
        }

        // Presence: at once (the server introduces devices only once it has
        // it), again once on the relay, and whenever the address changes.
        let node = self.clone();
        self.rt.spawn(async move {
            if node.publish_presence(remote.addr()).is_err() {
                return;
            }
            if !remote.online(Duration::from_secs(10)).await {
                log::info!("relay not reachable yet; direct connections only for now");
            }
            let mut at = remote.addr().ips();
            loop {
                let addr = remote.addr();
                let now = addr.ips();
                if now != at {
                    // Another network (not only another port): attempts that
                    // failed on the one before may work on this one.
                    log::info!("this device's addresses changed: {} now", now.len());
                    at = now;
                    remote.punch_reset();
                }
                if node.publish_presence(addr).is_err() {
                    return;
                }
                tokio::select! {
                    _ = remote.addr_changed() => {
                        // A new network: on its LAN at once, too; and the
                        // connection to the server may have died with the
                        // old one, so the server (which tells the other
                        // devices where this one is) is checked at once.
                        crate::discovery::refresh(&node);
                        node.check_server_connection();
                    }
                    // Re-announce now and then (the server forgets on reconnect).
                    _ = tokio::time::sleep(Duration::from_secs(300)) => {}
                }
                // Signed out, perhaps in again since (another loop for that).
                // Not when only the connection to the server is a new one:
                // the endpoint, and this loop with it, outlasts those.
                let st = node.account.locked();
                if st.remote.is_none() || st.endpoints != endpoint {
                    return;
                }
            }
        });
        Ok(())
    }

    pub(super) fn update_allow(&self) {
        let st = self.account.locked();
        let keys: HashSet<[u8; 32]> = st
            .devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .filter_map(|d| parse_key(&d.key).ok())
            .collect();
        *self.allow.locked() = keys;
        // The transport, told what the server lists: who is online, and where.
        if let Some(r) = self.remote() {
            for d in st
                .devices
                .iter()
                .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            {
                if let Ok(k) = parse_key(&d.key) {
                    let _ = r.set_listed(&k, d.online, d.addr.clone().filter(|_| d.online));
                }
            }
        }
    }

    /// The iroh key of a device, if it can be reached through the account.
    pub(crate) fn remote_key(&self, id: &str) -> Option<String> {
        if let Some(k) = self.config.locked().peer(id).and_then(|p| p.key.clone()) {
            return Some(k);
        }
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| ids::device_id(d).is_ok_and(|x| x == id))
            .map(|d| d.key.clone())
    }

    /// Device `id` as the server lists it: one of the account's, or a
    /// contact's.
    fn listed_device(&self, id: &str) -> Option<DeviceInfo> {
        let key = self.remote_key(id)?;
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .find(|d| d.key == key)
            .cloned()
    }

    /// Whether device `id`'s user is away (see `away.rs`).
    pub fn device_away(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.away)
    }

    /// Whether device `id` is headless (`remotesync-cli`).
    pub fn device_cli(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.cli)
    }

    /// Whether device `id` is a host device (`remotesync-host`).
    pub fn device_host(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.host)
    }

    /// Whether device `id` said it's asleep (see `sleep/`).
    pub fn device_asleep(&self, id: &str) -> bool {
        self.listed_device(id).is_some_and(|d| d.asleep)
    }

    pub fn online_via_account(&self, id: &str) -> bool {
        let Some(key) = self.remote_key(id) else {
            return false;
        };
        let st = self.account.locked();
        st.devices
            .iter()
            .chain(st.contacts.accepted.iter().flat_map(|c| c.devices.iter()))
            .any(|d| d.key == key && d.online)
    }

    /// Tells the transport where device `id` may be on this network: the
    /// addresses mDNS finds for it, and those it was last reached at (where
    /// mDNS doesn't get through), each with its listening port.
    pub(crate) fn local_path_for(&self, id: &str) {
        let Some(remote) = self.remote() else {
            return;
        };
        let Some(key) = self.remote_key(id).and_then(|k| parse_key(&k).ok()) else {
            return;
        };
        let found = self
            .discovered
            .locked()
            .get(id)
            .map(|d| d.addrs.clone())
            .unwrap_or_default();
        let remembered = self
            .config
            .locked()
            .peer(id)
            .map(|p| p.last_addrs.clone())
            .unwrap_or_default();
        if let Err(e) = remote.set_lan(&key, found, remembered) {
            log::debug!("addresses of {}: {e:#}", crate::identity::short_id(id));
        }
    }

    /// [`Node::local_path_for`] every device mDNS found, and every device
    /// with an address on record.
    pub(crate) fn local_paths(&self) {
        let mut ids: Vec<String> = self.discovered.locked().keys().cloned().collect();
        ids.extend(
            self.config
                .locked()
                .peers
                .iter()
                .filter(|p| !p.last_addrs.is_empty())
                .map(|p| p.id.clone()),
        );
        ids.sort();
        ids.dedup();
        for id in ids {
            self.local_path_for(&id);
        }
    }

    /// The key of device `id` if it may be reached over a local path: mDNS
    /// found it, or it has an address on record.
    pub(crate) fn local_path_key(&self, id: &str) -> Option<String> {
        let remote = self.remote()?;
        let key = self.remote_key(id)?;
        remote.has_local(&parse_key(&key).ok()?).then_some(key)
    }

    /// Asks the server to introduce this device and device `key`, so that
    /// both start iroh's hole punching (not from a one-off command).
    /// Held until this device's presence has gone to the server (which
    /// refuses introductions before it), and sent right after it.
    pub(crate) fn introduce(&self, key: String) {
        let client = {
            let mut st = self.account.locked();
            if st.passive {
                return;
            }
            if !st.presence_sent {
                if !st.held_introductions.contains(&key) {
                    st.held_introductions.push(key);
                }
                return;
            }
            st.client.clone()
        };
        if let Some(c) = client {
            c.send(ClientMsg::Connect { key });
        }
    }

    /// Tells the server where this device is, and sends the introductions
    /// held until it knew.
    fn publish_presence(&self, addr: PeerAddr) -> Result<()> {
        log::debug!(
            "presence: relay {:?}, {} direct address(es)",
            addr.relay,
            addr.direct.len()
        );
        self.send_server(ClientMsg::Presence { addr })?;
        let (client, held) = {
            let mut st = self.account.locked();
            st.presence_sent = true;
            (
                st.client.clone(),
                std::mem::take(&mut st.held_introductions),
            )
        };
        if let Some(c) = client {
            for key in held {
                c.send(ClientMsg::Connect { key });
            }
        }
        Ok(())
    }

    /// A stream to a device by key over the iroh connection, whatever its
    /// path (the transport asks the server to introduce both sides first).
    pub(crate) async fn connect_remote(&self, key: &str) -> Result<Stream> {
        let remote = self.remote().context("no endpoint yet")?;
        remote.connect(&parse_key(key)?).await
    }
}

/// This device's account key (hex).
pub(crate) fn my_key(node: &Node) -> String {
    hex(&node.identity.public_key())
}
