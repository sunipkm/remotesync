//! "Test connection": which way this device reaches another one, for the
//! user to see. The ways are tried in order, best first, and the test stops
//! at the first that works:
//!
//! this network over UDP (the local path of the iroh connection); this
//! network over TCP; a punched path of our own; the internet on iroh's
//! direct, hole-punched path; the relay.
//!
//! The internet ways are tried only for a device the server lists as online
//! (the green dot: it's connected to the server, so the relay can reach
//! it). iroh starts on the relay and hole-punches a direct path if the two
//! networks allow it, so 3 and 4 are one connection: the relay counts only
//! when no direct path forms.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use remotesync_net::transport::{Kind, Stream};
use serde::Serialize;

use crate::Locked;
use crate::node::{Node, Target};
use crate::protocol::{Msg, Request, read_msg, write_msg};

/// The whole test ends within this, whatever happens; a way that hasn't
/// answered by then counts as failed.
pub const TEST_CAP: Duration = Duration::from_secs(20);
/// How soon the same device can be tested again.
pub const COOLDOWN: Duration = Duration::from_secs(60);
/// How long the test waits for hole punching to turn a relayed connection
/// into a direct one (within the cap).
const DIRECT_WAIT: Duration = Duration::from_secs(10);
/// Per local address over TCP, and for the local path.
const LAN_ATTEMPT: Duration = Duration::from_secs(3);
/// How long a connection made over the local path's addresses has to
/// settle on the local path (it may start on another).
const LOCAL_SETTLE: Duration = Duration::from_millis(1500);

/// The ways, in the order they're tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Way {
    LanUdp,
    LanTcp,
    /// A direct path of our own (see `punched.rs`).
    Punched,
    Direct,
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Works,
    Failed,
    /// Not tried: a better way already works.
    NotNeeded,
    /// Not possible: no address on this network, or not online through the
    /// server.
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub way: Way,
    pub outcome: Outcome,
    /// For `Works`: how long it took (to answer; for `Direct`, until the
    /// path became direct).
    pub ms: Option<u64>,
    /// The address or relay used, or why it failed.
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnTest {
    pub device: String,
    /// One per way, in order.
    pub steps: Vec<Step>,
    /// The way that works (the first that did), if any.
    pub best: Option<Way>,
}

fn ms(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn step(way: Way, outcome: Outcome, ms: Option<u64>, detail: impl Into<String>) -> Step {
    Step {
        way,
        outcome,
        ms,
        detail: detail.into(),
    }
}

impl Node {
    /// Tries the ways of reaching the device `id` in order, stopping at the
    /// first that works; within [`TEST_CAP`]. Refused within [`COOLDOWN`] of
    /// the last test of the same device (the error says how long to wait).
    pub async fn test_connection(&self, id: &str) -> Result<ConnTest> {
        {
            let mut tests = self.conn_tests.locked();
            if let Some(at) = tests.get(id)
                && at.elapsed() < COOLDOWN
            {
                let left = (COOLDOWN - at.elapsed()).as_secs() + 1;
                bail!("tested a moment ago: try again in {left} s");
            }
            tests.insert(id.to_string(), Instant::now());
        }
        let deadline = Instant::now() + TEST_CAP;
        let target = Target::Device(id.to_string());
        let device = self.target_label(&target);
        let mut steps = Vec::new();
        let mut best = None;

        let addrs = self.candidates(&target).await.unwrap_or_default();
        let s = capped(deadline, self.local_attempt(&target, id))
            .await
            .unwrap_or_else(|| step(Way::LanUdp, Outcome::Failed, None, "no answer in time"));
        if s.outcome == Outcome::Works {
            best = Some(Way::LanUdp);
        }
        steps.push(s);
        let s = if best.is_some() {
            step(Way::LanTcp, Outcome::NotNeeded, None, "")
        } else if addrs.is_empty() {
            step(
                Way::LanTcp,
                Outcome::Unavailable,
                None,
                "not seen on this network",
            )
        } else {
            capped(deadline, self.tcp_attempt(&target, &addrs))
                .await
                .unwrap_or_else(|| step(Way::LanTcp, Outcome::Failed, None, "no answer in time"))
        };
        if s.outcome == Outcome::Works {
            best = Some(Way::LanTcp);
        }
        steps.push(s);

        // A path of our own, through the account server.
        let online_key = self.remote_key(id).filter(|_| self.online_via_account(id));
        let s = match (&best, &online_key, self.me.upgrade()) {
            (Some(_), _, _) => step(Way::Punched, Outcome::NotNeeded, None, ""),
            (None, None, _) | (None, _, None) => step(
                Way::Punched,
                Outcome::Unavailable,
                None,
                "not online through the server",
            ),
            (None, Some(key), Some(node)) => capped(deadline, node.test_punched(id, key))
                .await
                .unwrap_or_else(|| step(Way::Punched, Outcome::Failed, None, "no answer in time")),
        };
        if s.outcome == Outcome::Works {
            best = Some(Way::Punched);
        }
        steps.push(s);

        let internet = if best.is_some() {
            [
                step(Way::Direct, Outcome::NotNeeded, None, ""),
                step(Way::Relay, Outcome::NotNeeded, None, ""),
            ]
        } else {
            match self.remote_key(id).filter(|_| self.online_via_account(id)) {
                None => {
                    let why = "not online through the server";
                    [
                        step(Way::Direct, Outcome::Unavailable, None, why),
                        step(Way::Relay, Outcome::Unavailable, None, why),
                    ]
                }
                Some(key) => capped(deadline, self.internet_attempt(&target, &key, deadline))
                    .await
                    .unwrap_or_else(|| {
                        [
                            step(Way::Direct, Outcome::Failed, None, "no answer in time"),
                            step(Way::Relay, Outcome::Failed, None, "no answer in time"),
                        ]
                    }),
            }
        };
        for s in internet {
            if best.is_none() && s.outcome == Outcome::Works {
                best = Some(s.way);
            }
            steps.push(s);
        }
        Ok(ConnTest {
            device,
            steps,
            best,
        })
    }

    /// The local path: the iroh connection, given the device's local
    /// addresses, must run on it.
    async fn local_attempt(&self, target: &Target, id: &str) -> Step {
        let way = Way::LanUdp;
        let Some(key) = self.remote_key(id) else {
            return step(way, Outcome::Unavailable, None, "no key on record");
        };
        if self.remote().is_none() {
            return step(way, Outcome::Unavailable, None, "no endpoint");
        }
        self.local_path_for(id);
        if self.local_path_key(id).is_none() {
            return step(way, Outcome::Unavailable, None, "not seen on this network");
        }
        let t = Instant::now();
        let res = async {
            let s = tokio::time::timeout(LAN_ATTEMPT, self.connect_remote(&key))
                .await
                .map_err(|_| anyhow::anyhow!("timed out"))??;
            let mut s = self.check_identity(target, s)?;
            let mut probe = s.path();
            // Until it is on the local path (it may start on another).
            let _ = tokio::time::timeout(LOCAL_SETTLE, async {
                while probe.kind() != Kind::Local {
                    if probe.changed().await.is_none() {
                        break;
                    }
                }
            })
            .await;
            self.answer_hello(&mut s).await?;
            let (kind, at) = (probe.kind(), s.peer_addr);
            s.finish().await;
            Ok::<_, anyhow::Error>((kind, at))
        }
        .await;
        match res {
            Ok((Kind::Local, at)) => step(way, Outcome::Works, Some(ms(t)), at.to_string()),
            Ok((kind, _)) => step(
                way,
                Outcome::Failed,
                None,
                format!("connected, but over {kind}, not the local path"),
            ),
            Err(e) => step(way, Outcome::Failed, None, short(&e)),
        }
    }

    /// TCP to each of the device's addresses on this network.
    async fn tcp_attempt(&self, target: &Target, addrs: &[SocketAddr]) -> Step {
        let way = Way::LanTcp;
        let mut last = String::from("no answer");
        for addr in addrs {
            let t = Instant::now();
            let res = async {
                let s = tokio::time::timeout(LAN_ATTEMPT, self.transports.connect(*addr))
                    .await
                    .map_err(|_| anyhow::anyhow!("timed out"))??;
                let mut s = self.check_identity(target, s)?;
                self.answer_hello(&mut s).await
            }
            .await;
            match res {
                Ok(()) => return step(way, Outcome::Works, Some(ms(t)), addr.to_string()),
                Err(e) => last = format!("{addr}: {}", short(&e)),
            }
        }
        step(way, Outcome::Failed, None, last)
    }

    /// One connection through the server: [direct, relay].
    async fn internet_attempt(&self, target: &Target, key: &str, deadline: Instant) -> [Step; 2] {
        let relay = self
            .account
            .locked()
            .info
            .as_ref()
            .and_then(|i| i.relay_url.clone())
            .unwrap_or_else(|| "no relay".into());
        let failed = |why: String| {
            [
                step(Way::Direct, Outcome::Failed, None, why.clone()),
                step(Way::Relay, Outcome::Failed, None, why),
            ]
        };
        let t = Instant::now();
        let s = match self.connect_remote(key).await {
            Ok(s) => s,
            Err(e) => return failed(short(&e)),
        };
        let connect_ms = ms(t);
        let mut s = match self.check_identity(target, s) {
            Ok(s) => s,
            Err(e) => return failed(short(&e)),
        };
        let mut probe = s.path();
        // Hole punching runs while the connection is open: wait for it,
        // leaving time to finish politely before the test's deadline.
        let mut direct_ms = (probe.kind() == Kind::Direct).then_some(connect_ms);
        let watch_until = (Instant::now() + DIRECT_WAIT).min(deadline - Duration::from_secs(2));
        if direct_ms.is_none() {
            let wait = watch_until.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(wait, async {
                while let Some(p) = probe.changed().await {
                    if p.kind == Kind::Direct {
                        direct_ms = Some(ms(t));
                        break;
                    }
                }
            })
            .await;
        }
        let answered = self.answer_hello(&mut s).await;
        s.finish().await;
        match (answered, direct_ms) {
            (Err(e), _) => failed(short(&e)),
            (Ok(()), Some(d)) => [
                step(Way::Direct, Outcome::Works, Some(d), "hole-punched"),
                step(Way::Relay, Outcome::NotNeeded, None, ""),
            ],
            (Ok(()), None) => [
                step(
                    Way::Direct,
                    Outcome::Failed,
                    None,
                    "the networks didn't allow it",
                ),
                step(Way::Relay, Outcome::Works, Some(connect_ms), relay),
            ],
        }
    }

    /// The lightest request: proves the other side answers.
    async fn answer_hello(&self, s: &mut Stream) -> Result<()> {
        write_msg(s, &Msg::Request(Request::Hello { name: self.name() })).await?;
        match tokio::time::timeout(Duration::from_secs(10), read_msg(s)).await?? {
            Msg::Hello { .. } => Ok(()),
            other => bail!("unexpected reply {other:?}"),
        }
    }
}

/// `fut`'s result, or `None` if the deadline came first.
async fn capped<T>(deadline: Instant, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout_at(deadline.into(), fut).await.ok()
}

/// An error, shortened for a dialog.
fn short(e: &anyhow::Error) -> String {
    format!("{e:#}").chars().take(160).collect()
}
