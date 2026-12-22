//! Reaching other devices: addresses, connecting, browsing, and the
//! periodic sync that also tells who is reachable.

use crate::Locked;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};

use crate::identity::{self};
use crate::protocol::{DirEntry, Msg, PROTOCOL, Request, SyncState, expect_msg, write_msg};
use crate::transport::Stream;

use super::*;

/// How long a connection over the local path of the iroh endpoint may take
/// before the other paths are tried.
const LOCAL_ATTEMPT: Duration = Duration::from_secs(3);

impl Node {
    pub(crate) async fn candidates(&self, target: &Target) -> Result<Vec<SocketAddr>> {
        let mut out: Vec<SocketAddr> = Vec::new();
        let Target::Device(id) = target else {
            bail!("connect to one device at a time");
        };
        if let Some(d) = self.discovered.locked().get(id) {
            out.extend(d.addrs.iter().copied());
        }
        if let Some(p) = self.config.locked().peer(id) {
            out.extend(p.last_addrs.iter().copied());
        }
        // IPv4 first: link-local IPv6 from mDNS often lacks a usable scope.
        out.sort_by_key(|a| a.is_ipv6());
        out.dedup();
        if out.is_empty() {
            // Not seen on the network and no address on record.
            bail!("{} is offline", self.target_label(target));
        }
        Ok(out)
    }

    /// Connects and authenticates: over the iroh endpoint (a local path
    /// first when the device may be on this network, then a punched path or
    /// iroh's own, or the relay), then TCP to its addresses where UDP doesn't
    /// get through. For a `Target::Device` the peer must present exactly that
    /// certificate fingerprint.
    ///
    /// Failures are reported as one plain sentence ("bravo is offline");
    /// the per-path details go to the debug log.
    pub async fn connect(&self, target: &Target) -> Result<Stream> {
        let pref = self.config.locked().transport;
        let label = self.target_label(target);
        let mut failure = ConnectFailure::Other;
        let Target::Device(id) = target else {
            bail!("connect to one device at a time");
        };
        let lan_seen = self.discovered.locked().contains_key(id);
        if self.device_asleep(id) {
            bail!("{label} is asleep");
        }
        let key = self.remote_key(id);
        let online = key.is_some() && self.online_via_account(id);
        let addrs = match self.candidates(target).await {
            Ok(a) => a,
            Err(e) if !online => return Err(e),
            Err(_) => Vec::new(),
        };
        if pref != transport::Preference::Tcp
            && let Some(key) = &key
            && self.remote().is_some()
        {
            // On this network, or once was: the local path, briefly, so that
            // one that doesn't answer (a firewall) leaves time for the rest.
            self.local_path_for(id);
            if self.local_path_key(id).is_some() {
                match tokio::time::timeout(LOCAL_ATTEMPT, self.connect_remote(key)).await {
                    Ok(Ok(s)) => return self.connected(target, s),
                    Ok(Err(e)) => {
                        log::debug!("no local path to {label}: {e:#}");
                        failure = failure.max(ConnectFailure::of(&e));
                    }
                    Err(_) => {
                        log::debug!("no local path to {label}: timed out");
                        failure = failure.max(ConnectFailure::Timeout);
                    }
                }
            }
            if online {
                // A punched path of our own (see `punched.rs`) is added to the
                // connection; the connection itself takes any path.
                if !lan_seen && let Some(node) = self.me.upgrade() {
                    match node.connect_punched(id, key).await {
                        Ok(s) => return self.connected(target, s),
                        Err(e) => log::debug!("no punched path to {label}: {e:#}"),
                    }
                }
                match self.connect_remote(key).await {
                    Ok(s) => return self.connected(target, s),
                    Err(e) => {
                        log::debug!("connecting to {label} through the account: {e:#}");
                        failure = failure.max(ConnectFailure::of(&e));
                    }
                }
            }
        }
        if pref != transport::Preference::Quic {
            for addr in addrs {
                match self.transports.connect(addr).await {
                    Ok(stream) => {
                        let stream = self.check_identity(target, stream)?;
                        log::debug!("connected to {addr} over TCP");
                        self.remember_addr(&stream.peer_id, addr);
                        return Ok(stream);
                    }
                    Err(e) => {
                        log::debug!("connecting to {label} at {addr} over TCP: {e:#}");
                        failure = failure.max(ConnectFailure::of(&e));
                    }
                }
            }
        }
        Err(match failure {
            ConnectFailure::Refused => anyhow!("{label} is offline"),
            ConnectFailure::Timeout => anyhow!("{label} is unreachable"),
            ConnectFailure::Other => anyhow!("Couldn't connect to {label}"),
            ConnectFailure::Version => anyhow!(
                "{label} runs a RemoteSync that can't talk to this one (this one speaks \
                 protocol {}, majors from {}): update the older of the two",
                PROTOCOL.current,
                PROTOCOL.min_major
            ),
        })
    }

    /// An iroh connection made: checked, and the address of its local path
    /// remembered (for when mDNS doesn't get through).
    fn connected(&self, target: &Target, stream: Stream) -> Result<Stream> {
        let stream = self.check_identity(target, stream)?;
        if stream.kind() == transport::Kind::Local {
            self.remember_addr(&stream.peer_id, stream.peer_addr);
        }
        Ok(stream)
    }

    /// The peer must present exactly the certificate the account lists for
    /// it: a different one is refused, like a changed SSH host key.
    pub(crate) fn check_identity(&self, target: &Target, stream: Stream) -> Result<Stream> {
        if let Target::Device(want) = target
            && *want != stream.peer_id
        {
            bail!(
                "WARNING: {} answered with a different identity ({}) than the account lists ({}). \
                 Someone may be impersonating it.",
                self.target_label(target),
                identity::short_id(&stream.peer_id),
                identity::short_id(want)
            );
        }
        self.paths
            .locked()
            .insert(stream.peer_id.clone(), stream.probe());
        Ok(stream)
    }

    /// How device `id` was last reached, either way: `local` (a private
    /// address, a VPN's included), `internet` (a public one) or `relay`.
    /// None if it hasn't been.
    pub fn path_to(&self, id: &str) -> Option<&'static str> {
        use remotesync_net::transport::Reach;
        Some(match self.paths.locked().get(id)?.reach() {
            Reach::Local => "local",
            Reach::Internet => "internet",
            Reach::Relay => "relay",
        })
    }

    fn remember_addr(&self, id: &str, addr: SocketAddr) {
        let changed = {
            let mut cfg = self.config.locked();
            match cfg.peer_mut(id) {
                Some(p) if p.last_addrs.first() != Some(&addr) => {
                    p.last_addrs.retain(|a| *a != addr);
                    p.last_addrs.insert(0, addr);
                    p.last_addrs.truncate(4);
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.save_config();
        }
    }

    pub async fn hello(&self, target: &Target) -> Result<(String, String)> {
        let mut tls = self.connect(target).await?;
        let id = tls.peer_id.clone();
        write_msg(
            &mut tls,
            &Msg::Request(Request::Hello { name: self.name() }),
        )
        .await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::Hello { name, .. } => Ok((id, name)),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    pub async fn list(&self, peer_id: &str, path: &str) -> Result<Vec<DirEntry>> {
        let mut tls = self.connect(&Target::Device(peer_id.to_string())).await?;
        write_msg(
            &mut tls,
            &Msg::Request(Request::List {
                path: path.to_string(),
            }),
        )
        .await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::Listing(l) => Ok(l),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    pub async fn search(
        &self,
        peer_id: &str,
        path: &str,
        query: &str,
        include_hidden: bool,
    ) -> Result<(Vec<crate::protocol::SearchHit>, bool)> {
        let mut tls = self.connect(&Target::Device(peer_id.to_string())).await?;
        let req = Request::Search {
            path: path.to_string(),
            query: query.to_string(),
            include_hidden,
        };
        write_msg(&mut tls, &Msg::Request(req)).await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::SearchResults { hits, truncated } => Ok((hits, truncated)),
            other => bail!("unexpected reply {other:?}"),
        }
    }
}

/// How often every paired device is synced with (see `Node::sync_all`).
pub(super) const SYNC_EVERY: Duration = Duration::from_secs(60);
/// A device that answered a sync this recently counts as online.
const REACHABLE_FOR: Duration = Duration::from_secs(150);

impl Node {
    /// Answered a sync exchange recently (online even without mDNS).
    pub fn is_reachable(&self, id: &str) -> bool {
        self.reachable
            .locked()
            .get(id)
            .is_some_and(|t| t.elapsed() < REACHABLE_FOR)
    }

    pub(super) fn mark_reachable(&self, id: &str) {
        let was = self.is_reachable(id);
        self.reachable
            .locked()
            .insert(id.to_string(), std::time::Instant::now());
        if !was {
            self.notify();
        }
    }

    /// One sync exchange with a known device (see `Request::Sync`).
    pub async fn sync_with(self: &Arc<Self>, peer: &str) -> Result<()> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
        write_msg(&mut s, &Msg::Request(Request::Sync(SyncState::default()))).await?;
        match expect_msg(&mut s).await? {
            Msg::Sync(_) => {}
            other => bail!("unexpected reply {other:?}"),
        }
        s.finish().await;
        self.mark_reachable(peer);
        if self.config.locked().is_own_device(peer)
            && self.config.locked().my_caps().is_none()
            && !self.config.locked().is_managed(peer)
            && !self.account.locked().passive
            && let Err(e) = self.catch_up_chat(peer).await
        {
            log::debug!("chat catch-up with {}: {e:#}", identity::short_id(peer));
        }
        Ok(())
    }

    /// Syncs with every paired device at once; returns (reachable, total).
    /// Undelivered chat messages to the ones that answered are retried.
    pub async fn sync_all(self: &Arc<Self>) -> (usize, usize) {
        self.chat_apply_retention();
        let peers: Vec<String> = self
            .config
            .locked()
            .peers
            .iter()
            .map(|p| p.id.clone())
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for peer in peers.clone() {
            let node = self.clone();
            set.spawn(async move {
                let res = node.sync_with(&peer).await;
                if let Err(e) = &res {
                    log::debug!("sync with {}: {e:#}", identity::short_id(&peer));
                } else {
                    node.chat_retry_failed(&peer);
                }
                res.is_ok()
            });
        }
        let mut ok = 0;
        while let Some(r) = set.join_next().await {
            if matches!(r, Ok(true)) {
                ok += 1;
            }
        }
        (ok, peers.len())
    }
}
