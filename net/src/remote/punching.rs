//! When the transport punches paths of its own (see [`crate::punch`]), and
//! how: the offers travel through the account server, which the endpoint
//! layer reaches for it ([`Signal`]).
//!
//! An attempt is made when a device online through the account server, and
//! not found on this network, is connected to; when a connection falls back
//! from a direct path to the relay, the earlier punched path counting as lost
//! (the device that opened the connection makes it at once; the other one a
//! moment later, if the first has not succeeded, as two attempts at the same
//! time could leave each device with a different path); and, while a
//! connection this device opened stays on the relay, again and again within
//! the back-off. After the
//! n-th failed attempt in a row, the next waits [`FIRST_WAIT`] +
//! [`GROWTH`] × (n − 1)^1.5, up to [`BACK_OFF`] (5, 7, 11, 15, 21, 27, 34,
//! 42 s…, each at most about one and a half times the one before): soon at
//! first, as a device that was starting or moving answers again soon, and
//! less often the longer attempts fail. An attempt that cannot work however often it is made (both
//! routers change ports per destination, or the other device is an earlier
//! version) waits [`BACK_OFF`] at once. An attempt that failed only because
//! the account server was unreachable doesn't count; nor do attempts from
//! before the other device's address changed, or before this one signed in
//! again.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use super::{Attempt, Remote};
use crate::Locked;
use crate::punch::{self, Offer, Pool};

/// The longest wait between attempts to a device, and the wait after one
/// that cannot work however often it is made.
const BACK_OFF: Duration = Duration::from_secs(300);
/// The wait after a first failed attempt, in seconds (see the module's notes).
const FIRST_WAIT: f64 = 5.0;
/// How fast the wait grows with each failed attempt in a row, in seconds.
const GROWTH: f64 = 2.0;
/// A punched path silent for this long, on which the connection doesn't run,
/// is lost: one that works is pinged every 2.5 s.
const UNANSWERED: Duration = Duration::from_secs(6);
/// How long the other side has to answer an offer.
const ANSWER: Duration = Duration::from_secs(4);

/// The account server, as the transport needs it for punching: implemented
/// by the endpoint layer, which holds the server connection.
pub trait Signal: Send + Sync {
    /// Sends this side's half of a punch to the device with this key.
    fn send_offer(&self, key: &[u8; 32], offer: Offer) -> Result<()>;

    /// Asks the server to introduce both devices, so that iroh's hole
    /// punching starts on both sides.
    fn introduce(&self, key: &[u8; 32]);

    /// The server's address responders, if it runs them.
    fn punch_servers(&self) -> Pin<Box<dyn Future<Output = Option<Vec<SocketAddr>>> + Send>>;

    /// Which connection to the server this is (it changes with each), or
    /// `None` while there is none, or when this process must not punch (a
    /// one-off command).
    fn session(&self) -> Option<u64>;
}

/// A failed attempt to a device.
struct Failure {
    at: Instant,
    /// No new attempt for this long.
    wait: Duration,
    /// Failed attempts in a row, this one included.
    count: u32,
}

impl Failure {
    /// `before`: the failure this one follows, if any.
    fn after(e: &anyhow::Error, before: Option<&Failure>) -> Failure {
        let count = before.map_or(1, |b| b.count.saturating_add(1));
        let wait = if e.downcast_ref::<Hopeless>().is_some() {
            BACK_OFF
        } else {
            let n = f64::from(count.saturating_sub(1));
            Duration::from_secs_f64(FIRST_WAIT + GROWTH * n.powf(1.5)).min(BACK_OFF)
        };
        Failure {
            at: Instant::now(),
            wait,
            count,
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

/// An attempt that cannot work however often it is made, until something
/// changes (a device moves, or is updated).
#[derive(Debug)]
struct Hopeless(String);

impl std::fmt::Display for Hopeless {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Hopeless {}

/// The state of punching, shared by the endpoint's clones.
#[derive(Default)]
pub(super) struct Punching {
    signal: Mutex<Option<Arc<dyn Signal>>>,
    /// Failed attempts, by the other device's key.
    failed: Mutex<HashMap<[u8; 32], Failure>>,
    /// Where each device was last listed, to notice it moving.
    seen: Mutex<HashMap<[u8; 32], String>>,
    /// Asks waiting for their answer, by session.
    waiting: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Offer>>>,
    /// The sockets every attempt behind a hard NAT shares.
    pool: Pool,
    /// One attempt per device at a time: operations starting together wait
    /// for it.
    attempts: Mutex<HashMap<[u8; 32], Attempt>>,
}

impl Remote {
    /// The account server, for punching (see [`Signal`]).
    pub fn set_signal(&self, signal: Arc<dyn Signal>) {
        *self.punching.signal.locked() = Some(signal);
    }

    pub(super) fn signal(&self) -> Option<Arc<dyn Signal>> {
        self.punching.signal.locked().clone()
    }

    /// Signed in again, or on another network: attempts that failed before
    /// may work now.
    pub fn punch_reset(&self) {
        self.punching.failed.locked().clear();
    }

    /// The device with this key is listed at `at` (its address, or offline):
    /// a device that moved gets new attempts at once.
    pub(super) fn punch_seen(&self, key: &[u8; 32], at: String) {
        let moved = {
            let mut seen = self.punching.seen.locked();
            let moved = seen.get(key).is_some_and(|before| *before != at);
            seen.insert(*key, at);
            moved
        };
        if moved {
            self.punching.failed.locked().remove(key);
        }
    }

    fn backed_off(&self, key: &[u8; 32]) -> bool {
        self.punching
            .failed
            .locked()
            .get(key)
            .is_some_and(Failure::holds)
    }

    /// This side's socket and offer: learns its public address and its
    /// router's behaviour first.
    async fn punch_half(
        &self,
        signal: &Arc<dyn Signal>,
        session: u64,
    ) -> Result<(tokio::net::UdpSocket, Offer)> {
        let servers = signal
            .punch_servers()
            .await
            .ok_or_else(|| anyhow!("the account server has no address responder"))?;
        let first = servers.first().copied();
        let (sock, nat) = punch::learn(&servers)
            .await
            .map_err(|e| Unanswered(format!("{e:#}")))?;
        let port = sock.local_addr()?.port();
        let mut addrs = vec![nat.public];
        if let Some(ip) = first.and_then(punch::local_ip_towards)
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

    /// A punched path to the device with this key: the one held, or a new
    /// one.
    pub(super) async fn punched_path_to(&self, key: &[u8; 32]) -> Result<SocketAddr> {
        if self.has_punched(key)
            && let Some(at) = self.punched_to(key)
        {
            return Ok(at);
        }
        let attempt = self
            .punching
            .attempts
            .locked()
            .entry(*key)
            .or_default()
            .clone();
        let _one = attempt.lock().await;
        // Made meanwhile, by the attempt this one waited for (its first
        // packet perhaps still on the way).
        if self.punched_fresh(key)
            && let Some(at) = self.punched_to(key)
        {
            return Ok(at);
        }
        if self.backed_off(key) {
            bail!("no punched path lately");
        }
        let session = self.signal().and_then(|s| s.session());
        let r = self.punch_to(key).await;
        let label = self.label(key);
        match &r {
            Ok(_) => {
                self.punching.failed.locked().remove(key);
            }
            // The account server wasn't there to pass the offers: not the
            // path's fault, so the next operation tries again.
            Err(e) if session.is_none() || self.signal().and_then(|s| s.session()) != session => {
                log::info!(
                    "no punched path to {label} for now: {e:#} (the account server was unreachable)"
                )
            }
            Err(e) => {
                let mut failed = self.punching.failed.locked();
                let failure = Failure::after(e, failed.get(key));
                log::info!(
                    "no punched path to {label}: {e:#}; through iroh for {} s",
                    failure.wait.as_secs()
                );
                failed.insert(*key, failure);
            }
        }
        r
    }

    async fn punch_to(&self, key: &[u8; 32]) -> Result<SocketAddr> {
        let signal = self.signal().ok_or_else(|| anyhow!("no account server"))?;
        if signal.session().is_none() {
            bail!("not connected to the account server");
        }
        let session: u64 = rand::random();
        let (sock, mine) = self.punch_half(&signal, session).await?;
        let theirs = {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.punching.waiting.locked().insert(session, tx);
            let _forget = Forget(&self.punching.waiting, session);
            signal.send_offer(key, mine.clone())?;
            tokio::time::timeout(ANSWER, rx).await
        };
        let theirs = theirs
            .map_err(|_| Unanswered("no answer (an older RemoteSync, or offline)".into()))?
            .map_err(|_| Unanswered("no answer".into()))?;
        older(&theirs)?;
        both_hard(&mine, &theirs)?;
        let limit = within(&mine, &theirs);
        let (sock, at) = punch::punch(sock, &self.punching.pool, &mine, &theirs, limit).await?;
        self.add_punched(key, sock, at)?;
        log::info!("punched path to {} ({at})", self.label(key));
        Ok(at)
    }

    /// The other device's half of a punch, from the account server: the
    /// answer to this side's ask, or an ask to answer.
    pub fn offer(&self, from: [u8; 32], offer: Offer) {
        if let Some(tx) = self.punching.waiting.locked().remove(&offer.session) {
            let _ = tx.send(offer);
            return;
        }
        let me = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = me.answer_punch(&from, offer).await {
                log::info!("no punched path from {}: {e:#}", me.label(&from));
            }
        });
    }

    async fn answer_punch(&self, from: &[u8; 32], theirs: Offer) -> Result<()> {
        // Only from a device this one knows (the server checked too).
        if !self.peers.locked().contains_key(from) {
            bail!("not a known device");
        }
        older(&theirs)?;
        let signal = self.signal().ok_or_else(|| anyhow!("no account server"))?;
        let (sock, mine) = self.punch_half(&signal, theirs.session).await?;
        signal.send_offer(from, mine.clone())?;
        both_hard(&mine, &theirs)?;
        let limit = within(&mine, &theirs);
        let (sock, at) = punch::punch(sock, &self.punching.pool, &mine, &theirs, limit).await?;
        self.add_punched(from, sock, at)?;
        self.punching.failed.locked().remove(from);
        log::info!("punched path to {} ({at})", self.label(from));
        Ok(())
    }

    /// A connection to the device with this key fell back to the relay: its
    /// punched path is lost, and earlier failures no longer count.
    pub(super) fn fell_back(&self, key: &[u8; 32]) {
        self.punched_lost(key, Duration::ZERO);
        self.punching.failed.locked().remove(key);
    }

    /// A connection to the device with this key runs over the relay: a
    /// punched path is tried, which the connection moves to if one forms. One
    /// held that stopped answering doesn't stand in the way: the other device
    /// may have restarted, and its new connection never ran over it.
    pub(super) fn punch_soon(&self, key: &[u8; 32]) {
        self.punched_lost(key, UNANSWERED);
        let on_this_network = self
            .peers
            .locked()
            .get(key)
            .is_some_and(|k| !k.found.is_empty());
        if self.has_punched(key)
            || on_this_network
            || !self.listed_online(key)
            || self.signal().and_then(|s| s.session()).is_none()
            || self.backed_off(key)
        {
            return;
        }
        let me = self.clone();
        let key = *key;
        self.rt.spawn(async move {
            if let Err(e) = me.punched_path_to(&key).await {
                log::debug!("punch to {}: {e:#}", me.label(&key));
            }
        });
    }

    /// The connection test's step: the punched path held (`true`), or a new
    /// attempt now, whatever the back-off.
    pub async fn test_punch(&self, key: &[u8; 32]) -> Result<(SocketAddr, bool)> {
        if self.has_punched(key)
            && let Some(at) = self.punched_to(key)
        {
            return Ok((at, true));
        }
        let at = self.punch_to(key).await?;
        Ok((at, false))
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

/// An offer from a device that carries punched paths on a QUIC connection
/// of its own (an earlier version): no path in common.
fn older(theirs: &Offer) -> Result<()> {
    if !theirs.iroh {
        return Err(Hopeless("an older RemoteSync, with punched paths of its own".into()).into());
    }
    Ok(())
}

/// Both routers change ports per destination: neither side's ports can
/// be found (the relay it is).
fn both_hard(mine: &Offer, theirs: &Offer) -> Result<()> {
    if mine.hard && theirs.hard {
        return Err(Hopeless("both routers change ports per destination".into()).into());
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

    /// Failed attempts in a row wait 5 s + 2 s × (n − 1)^1.5, each at most
    /// about one and a half times the one before, up to 5 minutes; one that
    /// cannot work waits 5 minutes at once.
    #[test]
    fn failures_wait_longer_and_longer_up_to_five_minutes() {
        let mut last: Option<Failure> = None;
        let waits: Vec<f64> = (0..40)
            .map(|i| {
                let e = if i % 2 == 0 {
                    anyhow::Error::from(Unanswered("no answer".into()))
                } else {
                    anyhow!("no path through (punching timed out)")
                };
                let f = Failure::after(&e.context("the attempt"), last.as_ref());
                let secs = f.wait.as_secs_f64();
                last = Some(f);
                secs
            })
            .collect();
        let whole: Vec<u64> = waits.iter().map(|w| w.round() as u64).collect();
        assert_eq!(
            whole.get(..8),
            Some(&[5, 7, 11, 15, 21, 27, 34, 42][..]),
            "{whole:?}"
        );
        assert!(
            waits
                .windows(2)
                .all(|w| w[0] <= w[1] && w[1] <= w[0] * 1.55),
            "{whole:?}"
        );
        assert_eq!(whole.last(), Some(&300), "{whole:?}");
        let f = Failure::after(&Hopeless("both routers change ports".into()).into(), None);
        assert_eq!(f.wait, BACK_OFF);
        assert!(f.holds());
    }
}
