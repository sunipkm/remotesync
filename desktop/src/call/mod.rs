//! Voice calls between people who can message each other (see the monorepo's
//! docs/proposals/remotesync/calls.md). A call is a service of the device
//! called, [`SERVICE`]; it rings there until a program of the user's session
//! takes it (`remotesync call answer <id>`), since the node may run where
//! there's no sound (Windows' session 0). The caller's program speaks the
//! service through the running node in the same way. Media are Opus in
//! RTP packets ([`audio`]).

mod audio;
mod jitter;
#[cfg(any(target_os = "macos", windows))]
mod native;
mod opus;
mod rtp;
mod wire;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncWriteExt;

use crate::remote::wire::{frame, read, read_async};
use wire::Msg;

/// The call service.
pub const SERVICE: &str = "remotesync.call/1";

/// What parked streams of calls are called (see `relay::park`).
const KIND: &str = "call";

/// How long a call rings before the caller hears there's no answer.
const RING_FOR: Duration = Duration::from_secs(45);

/// Answers calls on `node`: rings, and holds the call for the user's
/// program to take.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = ring(ui, conn).await {
                log::info!("call: from {peer}: {e:#}");
            }
        }
    });
}

async fn put(s: &mut remotesync_core::transport::Stream, msg: &Msg) -> Result<()> {
    s.write_all(&frame(msg)?).await?;
    s.flush().await?;
    Ok(())
}

/// One incoming call: its offer, then ringing until the user's program
/// takes it, or [`RING_FOR`].
async fn ring(node: std::sync::Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_name,
        mut stream,
        ..
    } = conn;
    let offer: Msg = tokio::time::timeout(Duration::from_secs(10), read_async(&mut stream))
        .await
        .map_err(|_| anyhow::anyhow!("no offer"))??;
    if !matches!(offer, Msg::Offer { .. }) {
        bail!("not a call");
    }
    if relay::running(KIND) > 0 {
        put(&mut stream, &Msg::Busy).await?;
        log::info!("call: {peer_name} called while another call runs: busy");
        return Ok(());
    }
    put(&mut stream, &Msg::Ringing).await?;
    let id = relay::park(KIND, stream);
    log::info!("call: {peer_name} is calling: remotesync call answer {id}");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingCall {
            id,
            from: peer_name.clone(),
        });
    }
    let until = Instant::now() + RING_FOR;
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !relay::waiting(id) {
            return Ok(());
        }
    }
    if let Some(mut s) = relay::unpark(id) {
        let _ = put(&mut s, &Msg::NoAnswer).await;
        let _ = s.shutdown().await;
        log::info!("call: missed a call from {peer_name}");
    }
    Ok(())
}

/// What becomes of a call, for whoever shows it (the app, the CLI).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum Event {
    Ringing,
    /// Talking: media as datagrams (else on the stream, over TCP).
    Connected {
        datagrams: bool,
    },
    PeerMuted {
        muted: bool,
    },
    /// Over: why, in words (empty when this side hung up).
    Ended {
        why: String,
    },
}

/// Who learns what becomes of a call.
pub type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// A call in progress: muting, hanging up.
pub struct Control {
    muted: AtomicBool,
    hung_up: AtomicBool,
    /// Ended (said once).
    over: AtomicBool,
    events: Events,
    link: Mutex<Option<Arc<Link>>>,
}

impl Control {
    fn new(events: Events) -> Arc<Control> {
        Arc::new(Control {
            muted: AtomicBool::new(false),
            hung_up: AtomicBool::new(false),
            over: AtomicBool::new(false),
            events,
            link: Mutex::new(None),
        })
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Hangs up (or, while ringing, gives up). The call says it ended once
    /// its sound has stopped (a recording finished, the echo canceller
    /// unloaded).
    pub fn hang_up(&self) {
        self.hung_up.store(true, Ordering::Relaxed);
        let link = self.link.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(l) = link {
            let _ = send(&l, &Msg::End);
            l.close();
        }
    }

    /// The call is over: said once.
    fn end(&self, why: String) {
        if !self.over.swap(true, Ordering::Relaxed) {
            (self.events)(Event::Ended { why });
        }
    }

    /// The call's thread is done: its end, unless said already (a hang-up
    /// while ringing makes the wait fail: no error).
    fn finish(&self, done: Result<()>) {
        match done {
            Err(_) if self.hung_up.load(Ordering::Relaxed) => self.end(String::new()),
            Err(e) => self.end(format!("{e:#}")),
            Ok(()) => self.end(String::new()),
        }
    }

    pub fn is_over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    fn say(&self, e: Event) {
        if !self.is_over() {
            (self.events)(e);
        }
    }
}

/// Calls `device` (a name or ID), on a thread of its own: the call talks
/// once answered.
pub fn place(home: &std::path::Path, device: &str, events: Events) -> Arc<Control> {
    let control = Control::new(events);
    let (home, device, c) = (home.to_path_buf(), device.to_string(), control.clone());
    let spawned = std::thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let done = placing(&home, &device, &c);
            c.finish(done);
        });
    if let Err(e) = spawned {
        control.end(e.to_string());
    }
    control
}

fn placing(home: &std::path::Path, device: &str, c: &Arc<Control>) -> Result<()> {
    let link = Arc::new(Link::open(home, device, SERVICE)?);
    *c.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
    send(
        &link,
        &Msg::Offer {
            codecs: vec![wire::Codec::OpusRtp],
        },
    )?;
    let mut reader = link.reader();
    loop {
        if c.hung_up.load(Ordering::Relaxed) {
            return Ok(());
        }
        match read::<Msg>(&mut reader) {
            Ok(Msg::Ringing) => c.say(Event::Ringing),
            Ok(Msg::Accept) => break,
            Ok(Msg::Decline(why)) => bail!("{device} declined{}", sep(&why)),
            Ok(Msg::Busy) => bail!("{device} is in another call"),
            Ok(Msg::NoAnswer) => bail!("{device} didn't answer"),
            Ok(_) => {}
            Err(_) => bail!("the call ended before it was answered"),
        }
    }
    talk(link, reader, c)
}

/// Takes incoming call `id`, on a thread of its own, and talks.
pub fn answer(home: &std::path::Path, id: u64, events: Events) -> Arc<Control> {
    let control = Control::new(events);
    let (home, c) = (home.to_path_buf(), control.clone());
    let spawned = std::thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let run = || -> Result<()> {
                let link = Arc::new(Link::take(&home, id)?);
                *c.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
                send(&link, &Msg::Accept)?;
                let reader = link.reader();
                talk(link, reader, &c)
            };
            let done = run();
            c.finish(done);
        });
    if let Err(e) = spawned {
        control.end(e.to_string());
    }
    control
}

/// Declines incoming call `id`.
pub fn decline(home: &std::path::Path, id: u64) -> Result<()> {
    let link = Link::take(home, id)?;
    send(&link, &Msg::Decline(String::new()))?;
    link.close();
    Ok(())
}

fn send(link: &Link, msg: &Msg) -> Result<()> {
    link.send(&frame(msg)?)?;
    Ok(())
}

fn sep(why: &str) -> String {
    if why.is_empty() {
        String::new()
    } else {
        format!(": {why}")
    }
}

/// The call itself: the microphone to the other side, theirs to the
/// speakers, until either ends it.
fn talk(
    link: Arc<Link>,
    mut reader: remotesync_core::service::relay::LinkReader,
    c: &Arc<Control>,
) -> Result<()> {
    let audio = Arc::new(audio::Audio::start()?);
    // Media as datagrams where the path carries them (a lost packet is
    // skipped, not waited for), else on the stream; taken either way.
    let datagrams = link.has_datagrams();
    c.say(Event::Connected { datagrams });
    let lost = Arc::new(AtomicBool::new(false));
    {
        let (arrived, audio) = (link.datagrams(), audio.clone());
        std::thread::Builder::new()
            .name("call-datagrams".into())
            .spawn(move || {
                while let Ok(rtp) = arrived.recv() {
                    audio.play(&rtp);
                }
            })?;
    }
    {
        let (audio, lost, c) = (audio.clone(), lost.clone(), c.clone());
        std::thread::Builder::new()
            .name("call-receive".into())
            .spawn(move || {
                loop {
                    match read::<Msg>(&mut reader) {
                        Ok(Msg::Media(rtp)) => audio.play(&rtp),
                        Ok(Msg::Muted(muted)) => c.say(Event::PeerMuted { muted }),
                        Ok(Msg::End) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                lost.store(true, Ordering::Relaxed);
            })?;
    }
    let mut muted = false;
    let why = loop {
        if c.hung_up.load(Ordering::Relaxed) {
            break String::new();
        }
        if lost.load(Ordering::Relaxed) {
            break "The other side hung up".to_string();
        }
        let want = c.muted();
        if want != muted {
            muted = want;
            audio.set_muted(muted);
            let _ = send(&link, &Msg::Muted(muted));
        }
        match audio.capture(Duration::from_millis(100)) {
            Ok(Some(rtp)) => {
                let sent = if datagrams {
                    link.send_datagram(&rtp).map_err(anyhow::Error::from)
                } else {
                    send(&link, &Msg::Media(rtp))
                };
                if sent.is_err() {
                    break "The connection was lost".to_string();
                }
            }
            Ok(None) => {}
            Err(e) => break format!("{e:#}"),
        }
    };
    // Its threads may still hold it: stopped here, so that a recording is
    // finished and the echo canceller unloaded before the program ends.
    audio.stop();
    let _ = send(&link, &Msg::End);
    link.close();
    c.end(why);
    Ok(())
}

/// `remotesync call …`, in the app's program (the node must run): `None`
/// when the arguments aren't a call's.
pub fn main_if_call(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("call") {
        return None;
    }
    let home = remotesync_core::config::home_dir();
    let arg = |i: usize| args.get(i).map(String::as_str);
    let id = |i: usize| arg(i).and_then(|v| v.parse::<u64>().ok());
    let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
    let events: Events = Arc::new(move |e| match e {
        Event::Ringing => println!("Ringing…"),
        Event::Connected { datagrams } => println!(
            "Connected{}. Type m and Enter to mute or unmute; Enter alone hangs up.",
            if datagrams {
                " (media as datagrams)"
            } else {
                " (media on the stream)"
            }
        ),
        Event::PeerMuted { muted: true } => println!("(the other side muted)"),
        Event::PeerMuted { muted: false } => println!("(the other side unmuted)"),
        Event::Ended { why } => {
            let _ = done_tx.send(why);
        }
    });
    let started = Instant::now();
    let control = match (arg(2), arg(3)) {
        (Some("answer"), _) => match id(3) {
            Some(id) => answer(&home, id, events),
            None => return Some(usage("remotesync call answer <id>")),
        },
        (Some("decline"), _) => {
            return Some(match id(3).map(|i| decline(&home, i)) {
                Some(Ok(())) => {
                    println!("Declined.");
                    0
                }
                Some(Err(e)) => {
                    eprintln!("error: {e:#}");
                    1
                }
                None => usage("remotesync call decline <id>"),
            });
        }
        (Some(device), None) if !device.starts_with('-') => place(&home, device, events),
        _ => {
            return Some(usage(
                "remotesync call <device> | answer <id> | decline <id>",
            ));
        }
    };
    {
        let c = control.clone();
        let _ = std::thread::Builder::new()
            .name("call-keys".into())
            .spawn(move || {
                let mut line = String::new();
                loop {
                    line.clear();
                    match std::io::stdin().read_line(&mut line) {
                        Ok(_) if line.trim() == "m" => {
                            let muted = !c.muted();
                            c.set_muted(muted);
                            println!("{}", if muted { "Muted." } else { "Unmuted." });
                        }
                        _ => {
                            c.hang_up();
                            break;
                        }
                    }
                }
            });
    }
    let why = done_rx.recv().unwrap_or_default();
    let secs = started.elapsed().as_secs();
    Some(if why.is_empty() || why.contains("hung up") {
        if !why.is_empty() {
            println!("{why}.");
        }
        println!("Call ended after {}:{:02}.", secs / 60, secs % 60);
        0
    } else {
        eprintln!("{why}");
        1
    })
}

fn usage(u: &str) -> i32 {
    eprintln!("usage: {u}");
    2
}
