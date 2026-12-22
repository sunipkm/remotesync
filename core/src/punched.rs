//! Direct paths of our own to the account's devices and collaborators',
//! where iroh's can't form (see `remotesync_net::punch`): on networks that
//! drop QUIC, or behind routers that change ports per destination.
//!
//! The asking device learns its router's behaviour from the account
//! server's address responder, sends its half (an [`Offer`]) through the
//! server, and both punch at once; the asked one answers the same way. The
//! socket that meets becomes a path of the two devices' iroh connection
//! (`remotesync_net::punch::path`), on both sides: a connection on the
//! relay moves to it in place, operations under way included. A failed
//! attempt isn't repeated for [`BACK_OFF`]: iroh (direct or relayed)
//! carries on meanwhile. One that got no answer (from the address responder
//! or the other device) says nothing about the path: it's repeated after
//! [`UNANSWERED`], twice as long each time in a row. An attempt that failed
//! only because the account server was unreachable doesn't count; nor do
//! attempts from before the other device's address changed, or before this
//! one signed in again. A connection that falls back from a direct path to
//! the relay brings a new attempt at once, and while one this device opened
//! stays on the relay, attempts go on in the background.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use remotesync_coord::proto::ClientMsg;
use remotesync_net::punch::{self, Offer};
use remotesync_net::transport::Stream;

use crate::Locked;
use crate::node::Node;

/// No new attempt to a device for this long after one failed.
const BACK_OFF: Duration = Duration::from_secs(300);
/// The same after one that got no answer, the first time.
const UNANSWERED: Duration = Duration::from_secs(5);
/// How long the other side has to answer an offer.
const ANSWER: Duration = Duration::from_secs(4);

/// A failed attempt to a device.
struct Failure {
    at: Instant,
    /// No new attempt for this long.
    wait: Duration,
    /// It got no answer (see [`Unanswered`]).
    unanswered: bool,
}

impl Failure {
    /// `before`: the failure this one follows, if any.
    fn after(e: &anyhow::Error, before: Option<&Failure>) -> Failure {
        let unanswered = e.downcast_ref::<Unanswered>().is_some();
        let wait = match before.filter(|b| b.unanswered) {
            _ if !unanswered => BACK_OFF,
            Some(b) => (b.wait * 2).min(BACK_OFF),
            None => UNANSWERED,
        };
        Failure {
            at: Instant::now(),
            wait,
            unanswered,
        }
    }

    fn holds(&self) -> bool {
        self.at.elapsed() < self.wait
    }
}

/// An attempt that got no answer, so the path itself wasn't tried.
#[derive(Debug)]
struct Unanswered(String);

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

#[derive(Default)]
pub(crate) struct State {
    /// Failed attempts, by the other device's key.
    failed: Mutex<HashMap<String, Failure>>,
    /// Where each device was last listed (by key), to notice it moving.
    seen: Mutex<HashMap<String, String>>,
    /// Asks waiting for their answer, by session.
    waiting: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Offer>>>,
    /// The sockets every attempt behind a hard NAT shares.
    pool: punch::Pool,
    /// One attempt per device at a time: operations starting together
    /// wait for it.
    attempts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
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

    /// This side's socket and offer: learns its public address and its
    /// router's behaviour first.
    async fn punch_half(&self, session: u64) -> Result<(tokio::net::UdpSocket, Offer)> {
        let servers = self
            .punch_servers()
            .await
            .ok_or_else(|| anyhow!("the account server has no address responder"))?;
        let (sock, nat) = punch::learn(&servers)
            .await
            .map_err(|e| Unanswered(format!("{e:#}")))?;
        let port = sock.local_addr()?.port();
        let mut addrs = vec![nat.public];
        if let Some(ip) = punch::local_ip_towards(servers[0])
            && SocketAddr::new(ip, port) != nat.public
        {
            addrs.push(SocketAddr::new(ip, port));
        }
        log::debug!(
            "punch: public {} ({})",
            nat.public,
            if nat.hard { "hard NAT" } else { "easy NAT" }
        );
        Ok((
            sock,
            Offer {
                session,
                addrs,
                hard: nat.hard,
                iroh: true,
            },
        ))
    }

    /// A stream to device `id` (key `key`) whose connection has a punched
    /// path of our own: the iroh connection, which runs on it while it
    /// answers.
    pub(crate) async fn connect_punched(self: &Arc<Self>, id: &str, key: &str) -> Result<Stream> {
        self.punched_path_to(id, key).await?;
        self.connect_remote(key).await
    }

    /// The other device's address on the punched path of the iroh connection
    /// to the device with key `key`, if one is held and answers.
    fn iroh_punched(&self, key: &str) -> Option<SocketAddr> {
        let remote = self.remote()?;
        let k = remotesync_net::remote::parse_key(key).ok()?;
        remote
            .has_punched(&k)
            .then(|| remote.punched_to(&k))
            .flatten()
    }

    /// A punched path to device `id`: the one held, or a new one.
    async fn punched_path_to(self: &Arc<Self>, id: &str, key: &str) -> Result<SocketAddr> {
        if let Some(at) = self.iroh_punched(key) {
            return Ok(at);
        }
        let attempt = self
            .punched
            .attempts
            .locked()
            .entry(id.to_string())
            .or_default()
            .clone();
        let _one = attempt.lock().await;
        // Made meanwhile, by the attempt this one waited for (its first
        // packet perhaps still on the way).
        if let Some(remote) = self.remote()
            && let Ok(k) = remotesync_net::remote::parse_key(key)
            && remote.punched_fresh(&k)
            && let Some(at) = remote.punched_to(&k)
        {
            return Ok(at);
        }
        if self
            .punched
            .failed
            .locked()
            .get(key)
            .is_some_and(Failure::holds)
        {
            bail!("no punched path lately");
        }
        let signed_in = self.account.locked().signed_in;
        let r = self.punch_to(id, key).await;
        match &r {
            Ok(_) => {
                self.punched.failed.locked().remove(key);
            }
            // The account server wasn't there to pass the offers: not the
            // path's fault, so the next operation tries again.
            Err(e) if self.server_gone(signed_in) => log::info!(
                "no punched path to {} for now: {e:#} (the account server was unreachable)",
                crate::identity::short_id(id)
            ),
            Err(e) => {
                let mut failed = self.punched.failed.locked();
                let failure = Failure::after(e, failed.get(key));
                log::info!(
                    "no punched path to {}: {e:#}; through iroh for {} s",
                    crate::identity::short_id(id),
                    failure.wait.as_secs()
                );
                failed.insert(key.to_string(), failure);
            }
        }
        r
    }

    /// Whether the account server connection dropped since it was the
    /// `signed_in`th one, or is down now.
    fn server_gone(&self, signed_in: u64) -> bool {
        let st = self.account.locked();
        st.signed_in != signed_in || st.status != crate::account::Status::Online
    }

    /// Device `key` is listed at `at` (its address, or offline): a device
    /// that moved gets new attempts at once.
    pub(crate) fn punch_seen(&self, key: &str, at: String) {
        let moved = {
            let mut seen = self.punched.seen.locked();
            let moved = seen.get(key).is_some_and(|before| *before != at);
            seen.insert(key.to_string(), at);
            moved
        };
        if moved {
            self.punched.failed.locked().remove(key);
        }
    }

    /// Signed in again: attempts that failed before may work now.
    pub(crate) fn punch_signed_in(&self) {
        self.punched.failed.locked().clear();
    }

    /// A connection to device `id` fell back from a direct path to the
    /// relay: tries a punched path now, which the connection moves to if one
    /// forms. (It isn't closed: `_close` is for transports that can't move.)
    pub(crate) fn relayed(self: &Arc<Self>, id: String, _close: Box<dyn FnOnce() + Send>) {
        let Some(key) = self.config.locked().peer(&id).and_then(|p| p.key.clone()) else {
            return;
        };
        self.punched.failed.locked().remove(&key);
        let node = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = node.punched_path_to(&id, &key).await {
                log::debug!("after the relay: {e:#}");
            }
        });
    }

    /// A connection this device opened to `id` still runs over the relay:
    /// tries a punched path, unless an attempt failed lately.
    pub(crate) fn still_relayed(self: &Arc<Self>, id: String) {
        if self.has_punched(&id)
            || self.discovered.locked().contains_key(&id)
            || self.account.locked().passive
            || !self.online_via_account(&id)
        {
            return;
        }
        let Some(key) = self.config.locked().peer(&id).and_then(|p| p.key.clone()) else {
            return;
        };
        if self
            .punched
            .failed
            .locked()
            .get(&key)
            .is_some_and(Failure::holds)
        {
            return;
        }
        let node = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = node.punched_path_to(&id, &key).await {
                log::debug!("while on the relay: {e:#}");
            }
        });
    }

    async fn punch_to(&self, id: &str, key: &str) -> Result<SocketAddr> {
        if self.account.locked().passive {
            bail!("a one-off command doesn't punch");
        }
        let session: u64 = rand::random();
        let (sock, mine) = self.punch_half(session).await?;
        let theirs = {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.punched.waiting.locked().insert(session, tx);
            let _forget = Forget(&self.punched.waiting, session);
            self.send_server(ClientMsg::Punch {
                key: key.to_string(),
                offer: mine.clone(),
            })?;
            tokio::time::timeout(ANSWER, rx).await
        };
        let theirs = theirs
            .map_err(|_| Unanswered("no answer (an older RemoteSync, or offline)".into()))?
            .map_err(|_| Unanswered("no answer".into()))?;
        older(&theirs)?;
        both_hard(&mine, &theirs)?;
        let (pool, limit) = (&self.punched.pool, within(&mine, &theirs));
        let (sock, at) = punch::punch(sock, pool, &mine, &theirs, limit).await?;
        self.punched_path(id, key, sock, at)
    }

    /// Gives the socket a punch to device `id` won, met at `at`, to the iroh
    /// endpoint: a path of the connection to it. Its peer is checked by
    /// iroh's handshake, as on every path.
    fn punched_path(
        &self,
        id: &str,
        key: &str,
        sock: Arc<tokio::net::UdpSocket>,
        at: SocketAddr,
    ) -> Result<SocketAddr> {
        let remote = self.remote().context("no endpoint")?;
        remote.add_punched(&remotesync_net::remote::parse_key(key)?, sock, at)?;
        log::info!("punched path to {} ({at})", crate::identity::short_id(id));
        Ok(at)
    }

    /// Device `from_key`'s half of a punch (from the account server): the
    /// answer to this side's ask, or an ask to answer.
    pub(crate) fn punch_offer(self: &Arc<Self>, from_key: String, offer: Offer) {
        if let Some(tx) = self.punched.waiting.locked().remove(&offer.session) {
            let _ = tx.send(offer);
            return;
        }
        let node = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = node.answer_punch(&from_key, offer).await {
                log::info!(
                    "no punched path from {}: {e:#}",
                    from_key.get(..8).unwrap_or(&from_key)
                );
            }
        });
    }

    async fn answer_punch(self: &Arc<Self>, from_key: &str, theirs: Offer) -> Result<()> {
        // Only from a device this one knows (the server checked too).
        let id = self
            .config
            .locked()
            .peers
            .iter()
            .find(|p| p.key.as_deref() == Some(from_key))
            .map(|p| p.id.clone())
            .context("not a known device")?;
        older(&theirs)?;
        let (sock, mine) = self.punch_half(theirs.session).await?;
        self.send_server(ClientMsg::Punch {
            key: from_key.to_string(),
            offer: mine.clone(),
        })?;
        both_hard(&mine, &theirs)?;
        let (pool, limit) = (&self.punched.pool, within(&mine, &theirs));
        let (sock, at) = punch::punch(sock, pool, &mine, &theirs, limit).await?;
        self.punched_path(&id, from_key, sock, at)?;
        self.punched.failed.locked().remove(from_key);
        Ok(())
    }

    /// The connection test's step (see `conntest.rs`): the punched path held,
    /// or a new attempt now (whatever the back-off).
    pub(crate) async fn test_punched(
        self: &Arc<Self>,
        id: &str,
        key: &str,
    ) -> crate::conntest::Step {
        use crate::conntest::{Outcome, Way, step};
        let t = Instant::now();
        let ms = |t: Instant| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(at) = self.iroh_punched(key) {
            return step(
                Way::Punched,
                Outcome::Works,
                Some(ms(t)),
                format!("{at}, held"),
            );
        }
        match self.punch_to(id, key).await {
            Ok(at) => step(Way::Punched, Outcome::Works, Some(ms(t)), at.to_string()),
            Err(e) => step(Way::Punched, Outcome::Failed, None, format!("{e:#}")),
        }
    }

    /// Whether a punched path to `id` is held now, and answers.
    pub fn has_punched(&self, id: &str) -> bool {
        self.remote_key(id)
            .is_some_and(|k| self.iroh_punched(&k).is_some())
    }
}

/// Takes an ask off the waiting list however it ends (its operation may be
/// dropped midway).
struct Forget<'a>(
    &'a Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Offer>>>,
    u64,
);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.locked().remove(&self.1);
    }
}

/// Both routers change ports per destination: neither side's ports can
/// be found (the relay it is).
fn both_hard(mine: &Offer, theirs: &Offer) -> Result<()> {
    if mine.hard && theirs.hard {
        bail!("both routers change ports per destination");
    }
    Ok(())
}

/// How long to punch: the birthday way needs longer.
fn within(mine: &Offer, theirs: &Offer) -> Duration {
    if mine.hard != theirs.hard {
        Duration::from_secs(8)
    } else {
        Duration::from_secs(4)
    }
}

/// An offer from a device that carries punched paths on a QUIC connection
/// of its own (an earlier version): no path in common.
fn older(theirs: &Offer) -> Result<()> {
    if !theirs.iroh {
        bail!("an older RemoteSync, with punched paths of its own");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> (tempfile::TempDir, tokio::runtime::Runtime, Arc<Node>) {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let node = Node::new(dir.path().to_path_buf(), rt.handle().clone()).unwrap();
        (dir, rt, node)
    }

    fn backed_off(node: &Node, key: &str) -> bool {
        node.punched.failed.locked().contains_key(key)
    }

    fn fail(node: &Node, key: &str) {
        let failure = Failure::after(&anyhow!("no path through"), None);
        node.punched.failed.locked().insert(key.into(), failure);
    }

    /// No answer: tried again soon, less and less so; a path that was
    /// tried and failed waits the full time at once.
    #[test]
    fn an_attempt_without_an_answer_is_repeated_soon() {
        let silent = || anyhow::Error::from(Unanswered("no answer".into()));
        let mut last: Option<Failure> = None;
        let waits: Vec<u64> = (0..8)
            .map(|_| {
                let f = Failure::after(&silent().context("the attempt"), last.as_ref());
                let secs = f.wait.as_secs();
                last = Some(f);
                secs
            })
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        let f = Failure::after(&anyhow!("no path through"), None);
        assert_eq!(f.wait, BACK_OFF);
        assert!(f.holds());
        let f = Failure::after(&silent(), Some(&f));
        assert_eq!(f.wait, UNANSWERED, "not twice the path's wait");
    }

    /// A device that moves, or this one signing in again, ends a back-off:
    /// the attempts that failed were on another network.
    #[test]
    fn moving_or_signing_in_again_ends_a_back_off() {
        let (_dir, _rt, node) = node();
        node.punch_seen("k", "lab".into());
        fail(&node, "k");
        node.punch_seen("k", "lab".into());
        assert!(backed_off(&node, "k"), "listed again, same place");
        node.punch_seen("k", "hotspot".into());
        assert!(!backed_off(&node, "k"), "moved");
        fail(&node, "k");
        node.punch_signed_in();
        assert!(!backed_off(&node, "k"), "signed in again");
    }

    /// Whether the account server was there throughout an attempt.
    #[test]
    fn the_server_dropping_is_noticed() {
        let (_dir, _rt, node) = node();
        let signed_in = {
            let mut st = node.account.locked();
            st.status = crate::account::Status::Online;
            st.signed_in = 3;
            st.signed_in
        };
        assert!(!node.server_gone(signed_in));
        node.account.locked().signed_in += 1;
        assert!(node.server_gone(signed_in), "signed in again meanwhile");
        let now = {
            let mut st = node.account.locked();
            st.status = crate::account::Status::Offline("gone".into());
            st.signed_in
        };
        assert!(node.server_gone(now), "down now");
    }
}
