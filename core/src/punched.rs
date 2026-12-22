//! Punched paths, from the endpoint layer's side: the transport decides when
//! to punch and does it (`remotesync_net::remote`, its `punching` module);
//! this gives it the account server it needs for that ([`AccountSignal`]),
//! and passes it the offers the server brings.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{Context, Result};
use remotesync_coord::proto::ClientMsg;
use remotesync_net::punch::Offer;
use remotesync_net::remote::{Signal, hex, parse_key};
use remotesync_net::transport::Stream;

use crate::Locked;
use crate::node::Node;

/// The account server, for the transport's punches (see [`Signal`]).
pub(crate) struct AccountSignal(pub(crate) Weak<Node>);

impl Signal for AccountSignal {
    fn send_offer(&self, key: &[u8; 32], offer: Offer) -> Result<()> {
        let node = self.0.upgrade().context("shutting down")?;
        node.send_server(ClientMsg::Punch {
            key: hex(key),
            offer,
        })
    }

    fn introduce(&self, key: &[u8; 32]) {
        if let Some(node) = self.0.upgrade() {
            node.introduce(hex(key));
        }
    }

    fn punch_servers(&self) -> Pin<Box<dyn Future<Output = Option<Vec<SocketAddr>>> + Send>> {
        let node = self.0.upgrade();
        Box::pin(async move { node?.punch_servers().await })
    }

    fn session(&self) -> Option<u64> {
        let node = self.0.upgrade()?;
        let st = node.account.locked();
        (!st.passive && st.status == crate::account::Status::Online).then_some(st.signed_in)
    }
}

impl Node {
    /// The account server's address responders, if it runs them.
    async fn punch_servers(&self) -> Option<Vec<SocketAddr>> {
        let (server, ports) = {
            let st = self.account.locked();
            (st.server.clone()?, st.info.as_ref()?.punch_ports.clone())
        };
        if ports.is_empty() {
            return None;
        }
        // https://host[:port]/…
        let rest = server.split_once("://").map_or(server.as_str(), |(_, r)| r);
        let authority = rest.split('/').next()?;
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next()?,
            None => authority.split(':').next()?,
        };
        let ip = tokio::net::lookup_host((host, 0))
            .await
            .ok()?
            .find(|a| a.is_ipv4())?
            .ip();
        Some(ports.into_iter().map(|p| SocketAddr::new(ip, p)).collect())
    }

    /// Device `from_key`'s half of a punch, from the account server: for the
    /// transport.
    pub(crate) fn punch_offer(&self, from_key: String, offer: Offer) {
        let (Some(remote), Ok(from)) = (self.remote(), parse_key(&from_key)) else {
            return;
        };
        remote.offer(from, offer);
    }

    /// A stream to device `key` on a punched path of our own, made now if
    /// none is held (`remotesync probe`).
    pub(crate) async fn connect_punched(self: &Arc<Self>, key: &str) -> Result<Stream> {
        let remote = self.remote().context("no endpoint")?;
        let k = parse_key(key)?;
        remote.test_punch(&k).await?;
        remote.connect(&k).await
    }

    /// The connection test's step (see `conntest.rs`): the punched path held,
    /// or a new attempt now (whatever the back-off).
    pub(crate) async fn test_punched(&self, key: &str) -> crate::conntest::Step {
        use crate::conntest::{Outcome, Way, step};
        let t = Instant::now();
        let ms = |t: Instant| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (Some(remote), Ok(k)) = (self.remote(), parse_key(key)) else {
            return step(Way::Punched, Outcome::Unavailable, None, "no endpoint");
        };
        match remote.test_punch(&k).await {
            Ok((at, true)) => step(
                Way::Punched,
                Outcome::Works,
                Some(ms(t)),
                format!("{at}, held"),
            ),
            Ok((at, false)) => step(Way::Punched, Outcome::Works, Some(ms(t)), at.to_string()),
            Err(e) => step(Way::Punched, Outcome::Failed, None, format!("{e:#}")),
        }
    }

    /// Whether a punched path to device `id` is held now, and answers.
    pub fn has_punched(&self, id: &str) -> bool {
        let (Some(remote), Some(key)) = (self.remote(), self.remote_key(id)) else {
            return false;
        };
        parse_key(&key).is_ok_and(|k| remote.has_punched(&k))
    }
}
