//! What the endpoint knows of each device: its addresses on this network and
//! as the account server lists it, and the punched path to it, given to iroh
//! together.

use std::net::{SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};

use super::addr::endpoint_id;
use super::{CONNECT_TIMEOUT, PeerAddr, Remote, hex};
use crate::punch::path as punched;
use crate::{Locked, identity, local};

/// What a [`Remote`] knows of a device, from the endpoint layer and from
/// its connections.
#[derive(Default)]
pub(super) struct Known {
    /// Online through the account server, as it lists the device.
    pub(super) online: bool,
    /// Its address, as the account server lists it.
    addr: Option<PeerAddr>,
    /// Its addresses on this network as mDNS finds them, with its listening
    /// port.
    pub(super) found: Vec<SocketAddr>,
    /// The addresses it was last reached at.
    pub(super) remembered: Vec<SocketAddr>,
    /// The other device's address on a punched path.
    punched: Option<SocketAddr>,
    /// Its device ID, once a connection told it (for the log).
    pub(super) id: Option<String>,
}

impl Remote {
    /// Tells the endpoint where a device may be on this network (replacing
    /// what it knew before): the addresses mDNS finds for it and those it was
    /// last reached at, each with its listening port. The IPv4 ones on a
    /// local network are its local paths, at once on a connection open to it
    /// (when this device opened it); all of them are tried over TCP when UDP
    /// doesn't get through.
    pub fn set_lan(
        &self,
        key: &[u8; 32],
        found: Vec<SocketAddr>,
        remembered: Vec<SocketAddr>,
    ) -> Result<()> {
        let id = endpoint_id(key)?;
        let relay = self.relay.locked().clone();
        let added: Vec<TransportAddr> = {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            if known.found == found && known.remembered == remembered {
                return Ok(());
            }
            let before = known.local_paths();
            known.found = found;
            known.remembered = remembered;
            self.lookup.set_endpoint_info(merged(id, known, relay)?);
            known
                .local_paths()
                .into_iter()
                .filter(|a| !before.contains(a))
                .map(|a| TransportAddr::Custom(local::addr(a)))
                .collect()
        };
        self.open_now(id, added);
        Ok(())
    }

    /// Tells the endpoint about a device the account server lists: whether it
    /// is online, and its address (none before it said where it is: every
    /// device attaches to the server's relay, so the key and that relay are
    /// enough to reach it).
    pub fn set_listed(&self, key: &[u8; 32], online: bool, addr: Option<PeerAddr>) -> Result<()> {
        let id = endpoint_id(key)?;
        let relay = self.relay.locked().clone();
        let at = match (&addr, online) {
            (Some(a), true) => format!("{:?} {:?}", a.relay, a.direct),
            _ => "offline".to_string(),
        };
        let added: Vec<TransportAddr> = {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            let before = known.local_paths();
            // Listed offline after being online: it may have quit or
            // restarted, and an idle connection kept to it is closed, for the
            // next operation to connect afresh. It may as well have lost the
            // server only, or gone to sleep: whatever runs carries on.
            if known.online && !online {
                self.close_idle(key);
            }
            known.online = online;
            known.addr = addr;
            self.lookup.set_endpoint_info(merged(id, known, relay)?);
            known
                .local_paths()
                .into_iter()
                .filter(|a| !before.contains(a))
                .map(|a| TransportAddr::Custom(local::addr(a)))
                .collect()
        };
        self.punch_seen(key, at);
        self.open_now(id, added);
        self.relay_too(key);
        Ok(())
    }

    /// Local paths learnt now: paths of the connections already open to
    /// the device too.
    fn open_now(&self, id: EndpointId, added: Vec<TransportAddr>) {
        if self.local.is_none() || added.is_empty() {
            return;
        }
        self.add_now(EndpointAddr::from_parts(id, added));
    }

    /// Gives the connection this device opened to the device with this key the
    /// relay to fall back to, if it has none: it may have formed on the local
    /// network before this device signed in, or before the account server
    /// listed the other one. (iroh leaves a path alone that is open already.)
    pub(super) fn relay_too(&self, key: &[u8; 32]) {
        let Some(relay) = self.relay.locked().clone() else {
            return;
        };
        if !self.listed_online(key) || !self.pool.locked().contains_key(key) {
            return;
        }
        if let Ok(id) = endpoint_id(key) {
            self.add_now(EndpointAddr::from_parts(id, [TransportAddr::Relay(relay)]));
        }
    }

    /// Gives iroh more addresses of a device: paths of the connections already
    /// open to it, too.
    fn add_now(&self, addr: EndpointAddr) {
        let ep = self.ep.clone();
        self.rt.spawn(async move {
            let _ = tokio::time::timeout(CONNECT_TIMEOUT, ep.add_remote_addrs(addr)).await;
        });
    }

    /// Whether the account server lists the device with this key online.
    pub(super) fn listed_online(&self, key: &[u8; 32]) -> bool {
        self.peers.locked().get(key).is_some_and(|k| k.online)
    }

    /// The device with this key, for the log: its device ID once known.
    pub(super) fn label(&self, key: &[u8; 32]) -> String {
        match self.peers.locked().get(key).and_then(|k| k.id.clone()) {
            Some(id) => identity::short_id(&id),
            None => hex(key).get(..8).unwrap_or_default().to_string(),
        }
    }

    /// Whether this endpoint carries punched paths on its connections.
    pub fn carries_punched(&self) -> bool {
        self.punched.is_some()
    }

    /// Adds the socket a punch to the device with this key won, met at its
    /// address `to`: a path of the connection to it, at once if one is open
    /// (when this device opened it), and of the next one otherwise.
    pub fn add_punched(
        &self,
        key: &[u8; 32],
        sock: Arc<tokio::net::UdpSocket>,
        to: SocketAddr,
    ) -> Result<()> {
        let Some(p) = &self.punched else {
            bail!("this endpoint carries no punched paths");
        };
        let id = endpoint_id(key)?;
        p.add(sock, to);
        let relay = self.relay.locked().clone();
        let mut addr = {
            let mut peers = self.peers.locked();
            let known = peers.entry(*key).or_default();
            // One punched path per device: a newer punch replaces the
            // earlier one (two at once, each way, make two).
            if let Some(before) = known.punched.filter(|b| *b != to) {
                p.remove(before);
            }
            known.punched = Some(to);
            let addr = merged(id, known, relay.clone())?;
            self.lookup.set_endpoint_info(addr.clone());
            addr
        };
        // With the relay, which every device attaches to, listed yet or not: a
        // connection that forms over the punched path before iroh has looked
        // the rest up would have nothing to fall back to.
        if addr.relay_urls().next().is_none() {
            addr.addrs.extend(relay.map(TransportAddr::Relay));
        }
        let ours = self.pool.locked().contains_key(key);
        let theirs = self.accepted.locked().contains_key(key);
        log::info!(
            "punched path to {to}: {}",
            match (ours, theirs) {
                (true, _) => "opening it on the connection this device opened",
                (false, true) => "the other device opens it on the connection it opened",
                (false, false) => "no connection yet: the next one takes it",
            }
        );
        self.add_now(addr);
        Ok(())
    }

    /// The other device's address on the punched path to it, if one was
    /// added.
    pub fn punched_to(&self, key: &[u8; 32]) -> Option<SocketAddr> {
        self.peers.locked().get(key).and_then(|k| k.punched)
    }

    /// Whether a punched path to the device with this key was added only now,
    /// or has heard from it lately: no new punch is needed.
    pub fn punched_fresh(&self, key: &[u8; 32]) -> bool {
        let Some(p) = &self.punched else {
            return false;
        };
        self.peers
            .locked()
            .get(key)
            .and_then(|k| k.punched)
            .is_some_and(|to| p.fresh(to))
    }

    /// Whether a punched path to the device with this key is held, and has
    /// heard from it lately.
    pub fn has_punched(&self, key: &[u8; 32]) -> bool {
        let Some(p) = &self.punched else {
            return false;
        };
        self.peers
            .locked()
            .get(key)
            .and_then(|k| k.punched)
            .is_some_and(|to| p.has(to))
    }

    /// The connection to the device with this key runs over the relay: the
    /// punched path held no longer counts as working, if it has been silent
    /// for `silent` (see [`punched::Punched::lose`]).
    pub(super) fn punched_lost(&self, key: &[u8; 32], silent: Duration) {
        if let (Some(p), Some(to)) = (&self.punched, self.punched_to(key)) {
            p.lose(to, silent);
        }
    }

    /// The connection to the device with this key runs over the punched path.
    pub(super) fn punched_in_use(&self, key: &[u8; 32]) {
        if let (Some(p), Some(to)) = (&self.punched, self.punched_to(key)) {
            p.regain(to);
        }
    }

    /// Whether a local address of the device with this key is known.
    pub fn has_local(&self, key: &[u8; 32]) -> bool {
        self.peers
            .locked()
            .get(key)
            .is_some_and(|k| !k.local_paths().is_empty())
    }

    /// Tells the endpoint where a peer can be reached (replacing what it
    /// knew before).
    pub fn add_peer(&self, addr: &PeerAddr) -> Result<()> {
        self.set_listed(&addr.key_bytes()?, true, Some(addr.clone()))
    }

    pub fn remove_peer(&self, key: &[u8; 32]) {
        self.peers.locked().remove(key);
        if let Ok(id) = endpoint_id(key) {
            self.lookup.remove_endpoint_info(id);
        }
    }
}

impl Known {
    /// Its local paths: from mDNS and memory, and as the server lists it.
    fn local_paths(&self) -> Vec<SocketAddrV4> {
        let mut out = Vec::new();
        for a in self.found.iter().chain(&self.remembered) {
            if let SocketAddr::V4(v4) = a
                && crate::transport::is_local_ip(a.ip())
                && !out.contains(v4)
            {
                out.push(*v4);
            }
        }
        for a in self.addr.iter().flat_map(PeerAddr::local_paths) {
            if !out.contains(&a) {
                out.push(a);
            }
        }
        out
    }
}

/// A device's addresses for iroh: those from the account server (or, online
/// but not yet located, the relay: every device attaches to it), its local
/// paths and its punched path.
fn merged(id: EndpointId, known: &Known, relay: Option<RelayUrl>) -> Result<EndpointAddr> {
    let mut addrs: Vec<TransportAddr> = match (&known.addr, relay) {
        (Some(a), _) => a.to_iroh()?.addrs.into_iter().collect(),
        (None, Some(r)) if known.online => vec![TransportAddr::Relay(r)],
        (None, _) => Vec::new(),
    };
    addrs.extend(
        known
            .local_paths()
            .into_iter()
            .map(|a| TransportAddr::Custom(local::addr(a))),
    );
    addrs.extend(
        known
            .punched
            .map(|a| TransportAddr::Custom(punched::addr(a))),
    );
    Ok(EndpointAddr::from_parts(id, addrs))
}
