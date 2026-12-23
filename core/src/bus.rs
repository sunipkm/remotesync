//! `remotesync.bus/1`: live topics and commands between devices
//! (docs/BUS.md). A program on the device that is reached offers them (the
//! provider), and programs on other devices follow them; both talk to their
//! daemon over the stream socket (`remotesync_stream::bus`).
//!
//! The device that is reached decides: its Accept entry for the caller
//! gives Topics and Commands, by the beginning of their names. A device
//! without capabilities gives them to its account's user devices.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use remotesync_coord::caps::Names;
use remotesync_stream::bus::{Message, Published, read};
use remotesync_stream::proto::{self, Reply};
use remotesync_stream::unix::FdReader;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::Locked;
use crate::config::{Grant, Relation};
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use crate::stream::local::answer;
use crate::stream::wire;

pub const SERVICE: &str = "remotesync.bus/1";

/// A topic's values are sent at most this often, whatever is asked.
const FASTEST: Duration = Duration::from_millis(100);
/// Values with data, such as images, at most this often.
const DATA_EVERY: Duration = Duration::from_secs(5);
/// How long a command may take.
const CALL_TIME: Duration = Duration::from_secs(30);
/// Calls of one caller in progress.
const CALLS: usize = 32;
/// How often the capabilities of a caller are looked at.
const LOOK: Duration = Duration::from_secs(2);
/// The longest wait before connecting again.
const BACKOFF_MAX: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- the device that is reached

/// One caller's connection: the values it has not received yet, the latest
/// of each topic only.
struct Follower {
    /// What it follows, of what it may.
    topics: Names,
    pending: Mutex<BTreeMap<String, Arc<Published>>>,
    arrived: Notify,
}

/// A command's result, or why there is none.
type Outcome = std::result::Result<serde_json::Value, String>;

#[derive(Default)]
struct Hub {
    /// To the thread that writes to the provider.
    provider: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    followers: Vec<Arc<Follower>>,
    calls: HashMap<u64, oneshot::Sender<Outcome>>,
    next: u64,
}

static HUBS: Mutex<BTreeMap<PathBuf, Arc<Mutex<Hub>>>> = Mutex::new(BTreeMap::new());

fn hub(home: &Path) -> Arc<Mutex<Hub>> {
    let mut all = HUBS.locked();
    all.entry(home.to_path_buf()).or_default().clone()
}

/// To a caller without any topic and command.
fn not_allowed() -> Message {
    Message::State {
        connected: false,
        provider: false,
        why: Some("Not allowed: Topics, Commands".into()),
    }
}

fn prefixes(n: &Names) -> Vec<String> {
    match n {
        Names::None => Vec::new(),
        Names::Any => vec![String::new()],
        Names::Only(ns) => ns.clone(),
    }
}

impl Hub {
    /// Tells the provider what is followed now; it answers with the latest
    /// value of each.
    fn tell_wanted(&self) {
        let Some(p) = &self.provider else { return };
        let mut topics: Vec<String> = Vec::new();
        for f in &self.followers {
            for t in prefixes(&f.topics) {
                if !topics.contains(&t) {
                    topics.push(t);
                }
            }
        }
        if topics.iter().any(String::is_empty) {
            topics = vec![String::new()];
        }
        if let Ok(frame) = proto::frame(&Message::Wanted { topics }) {
            let _ = p.send(frame);
        }
    }
}

/// Serves the provider's connection: one per device.
pub(crate) fn serve_provider(node: &Weak<Node>, mut r: FdReader) -> Result<()> {
    let home = node.upgrade().context("stopping")?.home.clone();
    let hub = hub(&home);
    let (out, frames) = std::sync::mpsc::channel::<Vec<u8>>();
    {
        let mut h = hub.locked();
        if h.provider.is_some() {
            drop(h);
            let why = "Another program offers this device's topics and commands".into();
            return answer(r.socket(), &Reply::Refused { why });
        }
        h.provider = Some(out);
    }
    let result = (|| -> Result<()> {
        answer(
            r.socket(),
            &Reply::Bus {
                protocol: proto::PROTOCOL,
            },
        )?;
        let mut sock = r.socket().try_clone()?;
        std::thread::spawn(move || {
            while let Ok(f) = frames.recv() {
                if std::io::Write::write_all(&mut sock, &f).is_err() {
                    return;
                }
            }
        });
        log::info!("bus: a program offers topics and commands");
        {
            let h = hub.locked();
            h.tell_wanted();
            h.followers.iter().for_each(|f| f.arrived.notify_one());
        }
        while let Some((m, value)) = read(&mut r)? {
            if let Some(v) = value {
                let v = Arc::new(v);
                let h = hub.locked();
                for f in h.followers.iter().filter(|f| f.topics.covers(&v.topic)) {
                    f.pending.locked().insert(v.topic.clone(), v.clone());
                    f.arrived.notify_one();
                }
            } else if let Message::Result { id, ok, error } = m
                && let Some(tx) = hub.locked().calls.remove(&id)
            {
                let _ = tx.send(match error {
                    Some(e) => Err(e),
                    None => Ok(ok.unwrap_or_default()),
                });
            }
        }
        Ok(())
    })();
    let mut h = hub.locked();
    h.provider = None;
    // Those waiting for an answer get none.
    h.calls.clear();
    h.followers.iter().for_each(|f| f.arrived.notify_one());
    log::info!("bus: the program offering topics and commands disconnected");
    result
}

impl Node {
    pub(crate) fn start_bus(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade() {
                    let name = conn.peer_name.clone();
                    if let Err(e) = node.serve_follower(conn).await {
                        log::info!("bus: {name}: {e:#}");
                    }
                }
            }
        });
    }

    /// The topics and commands that `peer` may have now.
    fn bus_grant(&self, peer: &str) -> (Names, Names) {
        let cfg = self.config.locked();
        match cfg.grant(peer) {
            Grant::Gets(g) => (g.topics, g.commands),
            Grant::Refused => (Names::None, Names::None),
            // A device without capabilities: its account's user devices.
            Grant::Usual
                if cfg.relation(peer) == Some(Relation::Device) && !cfg.is_managed(peer) =>
            {
                (Names::Any, Names::Any)
            }
            Grant::Usual => (Names::None, Names::None),
        }
    }

    async fn serve_follower(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let (peer, peer_name) = (conn.peer_id, conn.peer_name);
        let (mut rd, mut wr) = tokio::io::split(conn.stream);
        let Message::Follow { topics, every_ms } = wire::read(&mut rd).await? else {
            bail!("expected what is followed");
        };
        let granted = self.bus_grant(&peer);
        if granted == (Names::None, Names::None) {
            wire::write(&mut wr, &not_allowed()).await?;
            rd.unsplit(wr).finish().await;
            return Ok(());
        }
        let asked = if topics.iter().any(String::is_empty) {
            Names::Any
        } else {
            Names::Only(topics)
        };
        let me = Arc::new(Follower {
            topics: asked.intersect(&granted.0, true),
            pending: Mutex::default(),
            arrived: Notify::new(),
        });
        let hub = hub(&self.home);
        {
            let mut h = hub.locked();
            h.followers.push(me.clone());
            h.tell_wanted();
        }
        let every = Duration::from_millis(every_ms).clamp(FASTEST, Duration::from_secs(60));
        let (answers, mut answered) = mpsc::channel::<Message>(CALLS);
        let reader = {
            let (node, hub) = (self.clone(), hub.clone());
            let name = peer_name.clone();
            let peer = peer.clone();
            async move {
                loop {
                    let m: Message = wire::read(&mut rd).await?;
                    if let Message::Call {
                        id,
                        command,
                        args,
                        by,
                        ..
                    } = m
                    {
                        // Waits while too many calls are in progress.
                        let Ok(answer) = answers.clone().reserve_owned().await else {
                            return anyhow::Ok(());
                        };
                        // Passed on here, so that commands keep their order;
                        // only the answers are waited for at the same time.
                        let passed = node.pass_call(&hub, &peer, &name, &command, args, by);
                        let hub = hub.clone();
                        tokio::spawn(async move {
                            let r = match passed {
                                Ok((n, rx)) => answered_in_time(&hub, n, rx, &command).await,
                                Err(why) => Err(why),
                            };
                            answer.send(Message::result(id, r));
                        });
                    }
                }
            }
        };
        let writer = async {
            let mut sent: HashMap<String, Instant> = HashMap::new();
            let mut said = None;
            let mut look = tokio::time::interval(LOOK);
            loop {
                // Its capabilities changed: it connects again, with those
                // it has now, or is told that there are none.
                let now = self.bus_grant(&peer);
                if now != granted {
                    if now == (Names::None, Names::None) {
                        wire::write(&mut wr, &not_allowed()).await?;
                        wr.shutdown().await?;
                    }
                    return Ok(());
                }
                let provider = hub.locked().provider.is_some();
                if said != Some(provider) {
                    said = Some(provider);
                    let m = Message::State {
                        connected: true,
                        provider,
                        why: None,
                    };
                    wire::write(&mut wr, &m).await?;
                }
                // What is due now; the rest waits, and may be replaced.
                let (due, next) = due(&mut me.pending.locked(), &sent, every);
                for v in due {
                    sent.insert(v.topic.clone(), Instant::now());
                    wr.write_all(&v.frame()?).await?;
                    wr.flush().await?;
                }
                let later = async {
                    match next {
                        Some(t) => tokio::time::sleep_until(t.into()).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = me.arrived.notified() => {}
                    () = later => {}
                    _ = look.tick() => {}
                    m = answered.recv() => match m {
                        Some(m) => wire::write(&mut wr, &m).await?,
                        None => return anyhow::Ok(()),
                    },
                }
            }
        };
        let result = tokio::select! {
            r = reader => r,
            r = writer => r,
        };
        let mut h = hub.locked();
        h.followers.retain(|f| !Arc::ptr_eq(f, &me));
        h.tell_wanted();
        result
    }

    /// Passes a call on to the provider, if the caller may make it: the
    /// number it has there, and where its answer arrives.
    fn pass_call(
        &self,
        hub: &Mutex<Hub>,
        peer: &str,
        peer_name: &str,
        command: &str,
        args: serde_json::Value,
        by: String,
    ) -> std::result::Result<(u64, oneshot::Receiver<Outcome>), String> {
        if !self.bus_grant(peer).1.covers(command) {
            return Err(format!("Not allowed: {command}"));
        }
        let (tx, rx) = oneshot::channel();
        let mut h = hub.locked();
        let Some(p) = h.provider.clone() else {
            return Err("No program offers commands on this device".into());
        };
        h.next += 1;
        let id = h.next;
        let m = Message::Call {
            id,
            command: command.into(),
            args,
            by,
            device: peer_name.into(),
        };
        let frame = proto::frame(&m).map_err(|e| e.to_string())?;
        h.calls.insert(id, tx);
        let _ = p.send(frame);
        Ok((id, rx))
    }
}

async fn answered_in_time(
    hub: &Mutex<Hub>,
    id: u64,
    rx: oneshot::Receiver<Outcome>,
    command: &str,
) -> Outcome {
    match tokio::time::timeout(CALL_TIME, rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("The program offering commands disconnected".into()),
        Err(_) => {
            hub.locked().calls.remove(&id);
            Err(format!("{command} was not answered in time"))
        }
    }
}

/// Takes what may be sent now from `pending`, and says when the next may.
fn due(
    pending: &mut BTreeMap<String, Arc<Published>>,
    sent: &HashMap<String, Instant>,
    every: Duration,
) -> (Vec<Arc<Published>>, Option<Instant>) {
    let now = Instant::now();
    let mut next: Option<Instant> = None;
    let mut out = Vec::new();
    pending.retain(|topic, v| {
        let wait = if v.data.is_empty() {
            every
        } else {
            every.max(DATA_EVERY)
        };
        match sent.get(topic).map(|t| *t + wait).filter(|t| *t > now) {
            Some(t) => {
                next = Some(next.map_or(t, |n| n.min(t)));
                true
            }
            None => {
                out.push(v.clone());
                false
            }
        }
    });
    (out, next)
}

// ---------------------------------------------------------------- the calling device

/// Serves a program that follows `device`: connects to it, and again
/// whenever the connection ends.
pub(crate) fn serve_client(
    node: &Weak<Node>,
    mut r: FdReader,
    device: &str,
    topics: Vec<String>,
    every_ms: u64,
) -> Result<()> {
    let n = node.upgrade().context("stopping")?;
    let Some(id) = n.config.locked().find_device(device) else {
        let why = format!("no device {device:?}");
        return answer(r.socket(), &Reply::Refused { why });
    };
    answer(
        r.socket(),
        &Reply::Bus {
            protocol: proto::PROTOCOL,
        },
    )?;
    // To the program. A program that does not read holds up the connection,
    // and then the other device sends only the latest values.
    let (out, mut frames) = mpsc::channel::<Vec<u8>>(8);
    let mut sock = r.socket().try_clone()?;
    std::thread::spawn(move || {
        while let Some(f) = frames.blocking_recv() {
            if std::io::Write::write_all(&mut sock, &f).is_err() {
                return;
            }
        }
        let _ = sock.shutdown(std::net::Shutdown::Both);
    });
    let (calls, called) = mpsc::channel::<Message>(CALLS);
    let task =
        n.rt.spawn(follow(node.clone(), id, topics, every_ms, out, called));
    drop(n);
    let result = (|| -> Result<()> {
        while let Some((m, _)) = read(&mut r)? {
            if matches!(m, Message::Call { .. }) && calls.blocking_send(m).is_err() {
                break;
            }
        }
        Ok(())
    })();
    task.abort();
    result
}

async fn follow(
    node: Weak<Node>,
    device: String,
    topics: Vec<String>,
    every_ms: u64,
    out: mpsc::Sender<Vec<u8>>,
    mut calls: mpsc::Receiver<Message>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let Some(n) = node.upgrade() else { return };
        // A node that is ending is not kept by its connections.
        let opened = n.open_service(&device, SERVICE, Flow::Any).await;
        drop(n);
        let started = Instant::now();
        let mut waiting = Vec::new();
        let result = match opened {
            Ok(s) => relay(s, &topics, every_ms, &out, &mut calls, &mut waiting).await,
            Err(e) => Err(e),
        };
        let why = match result {
            // The program left.
            Ok(()) => return,
            Err(e) => format!("{e:#}"),
        };
        for id in waiting {
            let e = "The connection was lost. Whether the command ran is not known";
            if !tell(&out, &Message::result(id, Err(e.into()))).await {
                return;
            }
        }
        let m = Message::State {
            connected: false,
            provider: false,
            why: Some(why.clone()),
        };
        if !tell(&out, &m).await {
            return;
        }
        if started.elapsed() > BACKOFF_MAX {
            backoff = Duration::from_secs(1);
        }
        let again = tokio::time::sleep(backoff);
        tokio::pin!(again);
        loop {
            tokio::select! {
                () = &mut again => break,
                m = calls.recv() => match m {
                    Some(Message::Call { id, .. }) => {
                        let e = format!("The device is not connected: {why}");
                        if !tell(&out, &Message::result(id, Err(e))).await {
                            return;
                        }
                    }
                    Some(_) => {}
                    None => return,
                },
            }
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Sends a message to the program: whether it still reads.
async fn tell(out: &mpsc::Sender<Vec<u8>>, m: &Message) -> bool {
    match proto::frame(m) {
        Ok(f) => out.send(f).await.is_ok(),
        Err(_) => true,
    }
}

/// One connection. `waiting`: the calls without an answer. Ok: the program
/// left.
async fn relay(
    s: remotesync_net::transport::Stream,
    topics: &[String],
    every_ms: u64,
    out: &mpsc::Sender<Vec<u8>>,
    calls: &mut mpsc::Receiver<Message>,
    waiting: &mut Vec<u64>,
) -> Result<()> {
    let (mut rd, mut wr) = tokio::io::split(s);
    let m = Message::Follow {
        topics: topics.to_vec(),
        every_ms,
    };
    wire::write(&mut wr, &m).await?;
    let waiting = Mutex::new(waiting);
    let incoming = async {
        loop {
            let m: Message = wire::read(&mut rd).await?;
            if let Message::State {
                connected: false,
                why,
                ..
            } = &m
            {
                bail!(why.clone().unwrap_or_else(|| "The device declined".into()));
            }
            if let Message::Result { id, .. } = &m {
                waiting.locked().retain(|w| w != id);
            }
            let (json, data) = m.follows()?;
            let mut frame = proto::frame(&m)?;
            let head = frame.len();
            frame.resize(head + json + data, 0);
            if let Some(rest) = frame.get_mut(head..) {
                rd.read_exact(rest).await?;
            }
            if out.send(frame).await.is_err() {
                return Ok(());
            }
        }
    };
    let outgoing = async {
        while let Some(m) = calls.recv().await {
            if let Message::Call { id, .. } = &m {
                waiting.locked().push(*id);
            }
            wire::write(&mut wr, &m).await?;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        r = incoming => r,
        r = outgoing => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(topic: &str, data: usize) -> Arc<Published> {
        Arc::new(Published {
            topic: topic.into(),
            time_ms: 0,
            value: b"1".to_vec(),
            data: vec![0; data],
        })
    }

    #[test]
    fn values_wait_for_their_turn() {
        let every = Duration::from_millis(500);
        let mut pending: BTreeMap<_, _> = [("a", 0), ("b", 0), ("image", 9), ("new", 9)]
            .map(|(t, d)| (t.to_string(), value(t, d)))
            .into();
        let ago = |ms| Instant::now() - Duration::from_millis(ms);
        // b was sent too recently, and the image less than 5 s ago.
        let sent = [("a", 600), ("b", 100), ("image", 3000)]
            .map(|(t, ms)| (t.to_string(), ago(ms)))
            .into();
        let (out, next) = due(&mut pending, &sent, every);
        let names: Vec<_> = out.iter().map(|v| v.topic.as_str()).collect();
        assert_eq!(names, ["a", "new"]);
        assert_eq!(pending.keys().collect::<Vec<_>>(), ["b", "image"]);
        let wait = next.unwrap() - Instant::now();
        assert!(wait <= Duration::from_millis(400) && wait > Duration::from_millis(300));
    }
}
