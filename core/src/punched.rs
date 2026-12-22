//! Direct paths of our own to the account's devices and collaborators',
//! where iroh's can't form (see `remotesync_net::punch`): on networks that
//! drop QUIC, or behind routers that change ports per destination.
//!
//! The asking device learns its router's behaviour from the account
//! server's address responder, sends its half (an [`Offer`]) through the
//! server, and both punch at once; the asked one answers the same way.
//! The QUIC connection over the punched socket is kept for the device's
//! next operations (each opens a stream on it), either way round, until it
//! drops or sits unused for [`IDLE`]. A failed attempt isn't repeated for
//! [`BACK_OFF`]: iroh (direct or relayed) carries on meanwhile. One that
//! got no answer (from the address responder or the other device) says
//! nothing about the path: it's repeated after [`UNANSWERED`], twice as
//! long each time in a row. An attempt that failed only because the
//! account server was unreachable doesn't count; nor do attempts from
//! before the other device's address changed, or before this one signed in
//! again. A connection that falls back from a direct path to the relay
//! brings a new attempt at once, and is closed once a punched path forms,
//! so its owner connects again by it. While one this device opened stays
//! on the relay, attempts go on in the background; it isn't cut when one
//! succeeds, and the next operation takes the punched path.
//!
//! Between devices that both say so in their offers ([`Offer::iroh`]), the
//! punched socket becomes a path of their iroh connection instead
//! (`remotesync_net::punch::path`): a connection on the relay moves to it
//! in place, operations under way included, and nothing is closed.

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
/// A kept connection unused for this long is closed.
const IDLE: Duration = Duration::from_secs(600);
/// How long the other side has to answer an offer.
const ANSWER: Duration = Duration::from_secs(4);

/// What a punch made: a QUIC connection of its own, or a path of the iroh
/// connection, to the other device's address.
enum Made {
    Quic(quinn::Connection, quinn::Endpoint),
    Iroh(SocketAddr),
}

struct Kept {
    conn: quinn::Connection,
    /// Holds the endpoint (its socket) for as long as the connection.
    _endpoint: quinn::Endpoint,
    used: Instant,
}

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
    /// By device ID.
    kept: Mutex<HashMap<String, Kept>>,
    /// Failed attempts, by the other device's key.
    failed: Mutex<HashMap<String, Failure>>,
    /// Where each device was last listed (by key), to notice it moving.
    seen: Mutex<HashMap<String, String>>,
    /// Asks waiting for their answer, by session.
    waiting: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Offer>>>,
    /// The sockets every attempt behind a hard NAT shares.
    pool: punch::Pool,
    reaping: std::sync::atomic::AtomicBool,
    /// One attempt per device at a time: operations starting together
    /// wait for it and share its connection.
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
        let iroh = self
            .account
            .locked()
            .remote()
            .is_some_and(|r| r.carries_punched());
        Ok((
            sock,
            Offer {
                session,
                addrs,
                hard: nat.hard,
                iroh,
            },
        ))
    }

    /// A stream to device `id` (key `key`) on a punched path of our own:
    /// the kept connection, or a new one.
    pub(crate) async fn connect_punched(self: &Arc<Self>, id: &str, key: &str) -> Result<Stream> {
        match self.punched_connection(id, key).await? {
            Made::Quic(conn, _) => Stream::shared(&conn, conn.remote_address()).await,
            // The iroh connection, which runs on the punched path while it
            // answers.
            Made::Iroh(_) => self.connect_remote(key).await,
        }
    }

    /// The punched path of the iroh connection to the device with key `key`,
    /// if one is held and answers.
    fn iroh_punched(&self, key: &str) -> Option<SocketAddr> {
        let remote = self.account.locked().remote()?;
        let k = remotesync_net::remote::parse_key(key).ok()?;
        remote
            .has_punched(&k)
            .then(|| remote.punched_to(&k))
            .flatten()
    }

    /// The punched connection to device `id`: the kept one, or a new one; or
    /// the punched path of the iroh connection to it.
    async fn punched_connection(self: &Arc<Self>, id: &str, key: &str) -> Result<Made> {
        if let Some(at) = self.iroh_punched(key) {
            return Ok(Made::Iroh(at));
        }
        if let Some(conn) = self.kept_punched(id) {
            return Ok(Made::Quic(conn, self.kept_endpoint(id)?));
        }
        let attempt = self
            .punched
            .attempts
            .locked()
            .entry(id.to_string())
            .or_default()
            .clone();
        let _one = attempt.lock().await;
        // Made meanwhile, by the attempt this one waited for.
        if let Some(at) = self.iroh_punched(key) {
            return Ok(Made::Iroh(at));
        }
        if let Some(conn) = self.kept_punched(id) {
            return Ok(Made::Quic(conn, self.kept_endpoint(id)?));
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
            Ok(_) => {}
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
        match r? {
            Made::Quic(conn, endpoint) => {
                self.keep_punched(id, key, conn.clone(), endpoint.clone());
                Ok(Made::Quic(conn, endpoint))
            }
            Made::Iroh(at) => {
                self.punched.failed.locked().remove(key);
                Ok(Made::Iroh(at))
            }
        }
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
    /// relay: tries a punched path now, and if one forms, closes the
    /// relayed connection so its owner connects again by it.
    pub(crate) fn relayed(self: &Arc<Self>, id: String, close: Box<dyn FnOnce() + Send>) {
        let Some(key) = self.config.locked().peer(&id).and_then(|p| p.key.clone()) else {
            return;
        };
        self.punched.failed.locked().remove(&key);
        let node = self.clone();
        self.rt.spawn(async move {
            match node.punched_connection(&id, &key).await {
                Ok(Made::Quic(..)) => {
                    log::info!(
                        "connection to {}: moving from the relay to a punched path",
                        crate::identity::short_id(&id)
                    );
                    close();
                }
                // A path of the relayed connection itself: it moves there.
                Ok(Made::Iroh(_)) => {}
                Err(e) => log::debug!("after the relay: {e:#}"),
            }
        });
    }

    /// A connection this device opened to `id` still runs over the relay:
    /// tries a punched path for the next operations, unless an attempt
    /// failed lately. The connection goes on as it is.
    pub(crate) fn still_relayed(self: &Arc<Self>, id: String) {
        // (Not `kept_punched`, which counts as a use.)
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
            if let Err(e) = node.punched_connection(&id, &key).await {
                log::debug!("while on the relay: {e:#}");
            }
        });
    }

    fn kept_punched(&self, id: &str) -> Option<quinn::Connection> {
        let mut kept = self.punched.kept.locked();
        let k = kept.get_mut(id)?;
        if k.conn.close_reason().is_some() {
            kept.remove(id);
            return None;
        }
        k.used = Instant::now();
        Some(k.conn.clone())
    }

    /// The endpoint of the kept punched connection to `id`.
    fn kept_endpoint(&self, id: &str) -> Result<quinn::Endpoint> {
        self.punched
            .kept
            .locked()
            .get(id)
            .map(|k| k._endpoint.clone())
            .context("no punched connection kept")
    }

    async fn punch_to(&self, id: &str, key: &str) -> Result<Made> {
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
        both_hard(&mine, &theirs)?;
        let (pool, limit) = (&self.punched.pool, within(&mine, &theirs));
        let (sock, at) = punch::punch(sock, pool, &mine, &theirs, limit).await?;
        if mine.iroh && theirs.iroh {
            return self.punched_path(id, key, sock, at);
        }
        let endpoint = self.transports.punched_endpoint(sock, false)?;
        let conn = tokio::time::timeout(
            Duration::from_secs(6),
            endpoint.connect(at, remotesync_net::identity::SERVER_NAME)?,
        )
        .await
        .map_err(|_| anyhow!("QUIC handshake timed out on the punched path"))??;
        let peer = remotesync_net::transport::quic_peer_id(&conn)?;
        if peer != id {
            conn.close(0u32.into(), b"who");
            bail!("the punched path reached another device");
        }
        log::info!(
            "connection to {}: punched ({at})",
            crate::identity::short_id(id)
        );
        Ok(Made::Quic(conn, endpoint))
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
    ) -> Result<Made> {
        let remote = self
            .account
            .locked()
            .remote()
            .context("not signed in to an account")?;
        remote.add_punched(&remotesync_net::remote::parse_key(key)?, sock, at)?;
        log::info!(
            "punched path to {} ({at}), on the iroh connection",
            crate::identity::short_id(id)
        );
        Ok(Made::Iroh(at))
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
        let (sock, mine) = self.punch_half(theirs.session).await?;
        self.send_server(ClientMsg::Punch {
            key: from_key.to_string(),
            offer: mine.clone(),
        })?;
        both_hard(&mine, &theirs)?;
        let (pool, limit) = (&self.punched.pool, within(&mine, &theirs));
        let (sock, at) = punch::punch(sock, pool, &mine, &theirs, limit).await?;
        if mine.iroh && theirs.iroh {
            self.punched_path(&id, from_key, sock, at)?;
            self.punched.failed.locked().remove(from_key);
            return Ok(());
        }
        let endpoint = self.transports.punched_endpoint(sock, true)?;
        let incoming = tokio::time::timeout(Duration::from_secs(8), endpoint.accept())
            .await
            .map_err(|_| anyhow!("no connection came on the punched path"))?
            .context("endpoint closed")?;
        let conn = tokio::time::timeout(Duration::from_secs(8), incoming)
            .await
            .map_err(|_| anyhow!("QUIC handshake timed out on the punched path"))??;
        let peer = remotesync_net::transport::quic_peer_id(&conn)?;
        if peer != id {
            conn.close(0u32.into(), b"who");
            bail!("the punched path reached another device");
        }
        log::info!(
            "connection from {}: punched ({})",
            crate::identity::short_id(&id),
            conn.remote_address()
        );
        self.keep_punched(&id, from_key, conn, endpoint);
        Ok(())
    }

    /// Keeps the connection for the device's next operations, and serves
    /// the streams the other side opens on it.
    fn keep_punched(
        self: &Arc<Self>,
        id: &str,
        key: &str,
        conn: quinn::Connection,
        endpoint: quinn::Endpoint,
    ) {
        self.punched.kept.locked().insert(
            id.to_string(),
            Kept {
                conn: conn.clone(),
                _endpoint: endpoint,
                used: Instant::now(),
            },
        );
        self.punched.failed.locked().remove(key);
        let node = self.clone();
        let id = id.to_string();
        self.rt.spawn(async move {
            while let Ok(s) = Stream::accept_shared(&conn).await {
                if let Some(k) = node.punched.kept.locked().get_mut(&id) {
                    k.used = Instant::now();
                }
                let node = node.clone();
                tokio::spawn(async move {
                    if let Err(e) = node.handle_stream(s).await {
                        log::debug!("punched stream: {e:#}");
                    }
                });
            }
            let mut kept = node.punched.kept.locked();
            if kept
                .get(&id)
                .is_some_and(|k| k.conn.stable_id() == conn.stable_id())
            {
                kept.remove(&id);
            }
        });
        self.reap_punched();
    }

    /// Closes kept connections unused for [`IDLE`] (one task, once).
    fn reap_punched(self: &Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.punched.reaping.swap(true, Ordering::Relaxed) {
            return;
        }
        let node = Arc::downgrade(self);
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(node) = node.upgrade() else { return };
                node.punched.kept.locked().retain(|_, k| {
                    let keep = k.used.elapsed() < IDLE && k.conn.close_reason().is_none();
                    if !keep {
                        k.conn.close(0u32.into(), b"idle");
                    }
                    keep
                });
            }
        });
    }

    /// The connection test's step (see `conntest.rs`): the kept
    /// connection, or a new attempt now (whatever the back-off).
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
                format!("{at}, kept, on the iroh connection"),
            );
        }
        if let Some(conn) = self.kept_punched(id) {
            let at = conn.remote_address();
            return step(
                Way::Punched,
                Outcome::Works,
                Some(ms(t)),
                format!("{at}, kept"),
            );
        }
        match self.punch_to(id, key).await {
            Ok(Made::Quic(conn, endpoint)) => {
                let at = conn.remote_address();
                self.keep_punched(id, key, conn, endpoint);
                step(Way::Punched, Outcome::Works, Some(ms(t)), at.to_string())
            }
            Ok(Made::Iroh(at)) => step(
                Way::Punched,
                Outcome::Works,
                Some(ms(t)),
                format!("{at}, on the iroh connection"),
            ),
            Err(e) => step(Way::Punched, Outcome::Failed, None, format!("{e:#}")),
        }
    }

    /// Closes every kept connection (going to sleep).
    pub(crate) fn drop_punched(&self) {
        for (_, k) in self.punched.kept.locked().drain() {
            k.conn.close(0u32.into(), b"asleep");
        }
    }

    /// Whether a punched path to `id` is held now: a kept connection, or a
    /// path of the iroh connection that answers.
    pub fn has_punched(&self, id: &str) -> bool {
        let kept = self
            .punched
            .kept
            .locked()
            .get(id)
            .is_some_and(|k| k.conn.close_reason().is_none());
        kept || self
            .remote_key(id)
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
