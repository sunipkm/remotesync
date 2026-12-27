//! Voice calls between people who can message each other (see the monorepo's
//! docs/proposals/remotesync/calls.md). A call is a service of the device
//! called, [`SERVICE`]; it rings there until a program of the user's session
//! takes it (`remotesync call answer <id>`), since the node may run where
//! there's no sound (Windows' session 0). The caller's program speaks the
//! service through the running node in the same way. Media are Opus in
//! RTP packets ([`audio`]).

mod audio;
mod camera;
pub mod devices;
mod jitter;
mod opus;
pub mod ring;
mod rtp;
pub mod share;
pub mod video;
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

use crate::remote::wire::{frame, read, read_async, read_older};
pub use audio::Meter;
pub use camera::declined as camera_declined;
use devices::Devices;
use wire::Msg;
pub use wire::PeerSound;

/// The call service.
pub const SERVICE: &str = "remotesync.call/1";

/// What offered streams of calls are called (see `relay::offer`).
const KIND: &str = "call";

/// How long a call rings before the caller hears there's no answer.
pub const RING_FOR: Duration = Duration::from_secs(45);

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
    share::register(node);
    video::register(node);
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
        peer_id,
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
    // Not rung here (Settings → Notifications): the caller rings the
    // person's other devices.
    if node
        .upgrade()
        .is_some_and(|n| n.config.lock().is_ok_and(|c| !c.notifications.ring))
    {
        put(&mut stream, &Msg::NoAnswer).await?;
        log::info!("call: {peer_name} called; calls do not ring this device");
        return Ok(());
    }
    if relay::running(KIND) > 0 {
        put(&mut stream, &Msg::Busy).await?;
        log::info!("call: {peer_name} called while another call runs: busy");
        return Ok(());
    }
    put(&mut stream, &Msg::Ringing).await?;
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("call: {peer_name} is calling: remotesync call answer {id}");
    let say = |e: UiEvent| {
        if let Some(n) = node.upgrade() {
            n.push_ui_event(e);
        }
    };
    say(UiEvent::IncomingCall {
        id,
        from: peer_name.clone(),
    });
    // Held while it rings: the caller sends nothing more, unless it gives
    // up (answered on another of the person's devices, say).
    enum Then {
        Claimed(relay::Claim),
        Cancelled,
        Missed,
    }
    let then = tokio::select! {
        claim = claims.recv() => match claim {
            Some(c) => Then::Claimed(c),
            None => Then::Cancelled,
        },
        _ = read_async::<Msg>(&mut stream) => Then::Cancelled,
        _ = tokio::time::sleep(RING_FOR) => Then::Missed,
    };
    relay::withdraw(id);
    match then {
        Then::Claimed(claim) => {
            log::info!("call: from {peer_name}: answered here ({id})");
            let _ = claim.send(stream);
        }
        Then::Cancelled => log::info!("call: {peer_name} stopped calling"),
        Then::Missed => {
            let _ = put(&mut stream, &Msg::NoAnswer).await;
            let _ = stream.shutdown().await;
            log::info!("call: missed a call from {peer_name}");
        }
    }
    say(UiEvent::CallGone { id });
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
    /// The other side muted, or has no microphone or no speakers.
    PeerSound(PeerSound),
    /// This side's devices, and the ones in use: at first, and when they
    /// change.
    Devices(Devices),
    /// Over: why, in words (empty when either side hung up).
    Ended {
        why: String,
    },
    /// This side shares its screen or a window (or no longer: why, in
    /// words, empty when this side stopped).
    Sharing {
        on: bool,
        why: String,
    },
    /// The other device asks to control this side's shared screen
    /// ([`Control::answer_control`]).
    ControlRequested,
    /// The other device controls this side's shared screen, or no longer.
    Controlled {
        on: bool,
    },
    /// This side's camera is sent (or no longer: why, in words, empty when
    /// this side turned it off).
    Camera {
        on: bool,
        why: String,
    },
    /// The other device's video comes (or no longer).
    PeerVideo {
        on: bool,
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
    /// Every link of the call: while it rings, one for each device rung.
    links: Mutex<Vec<Arc<Link>>>,
    /// The other device, once connected (a name or ID).
    peer: Mutex<Option<String>>,
    /// This side's share, while it runs.
    sharing: Mutex<Option<share::Sharing>>,
    /// This side's camera, while it is sent.
    camera: Mutex<Option<video::Sending>>,
    /// The other side's video, while it comes.
    watching: Mutex<Option<video::Receiving>>,
    /// Where frames go (the call's window, while open).
    sink: Mutex<Option<video::Sink>>,
}

impl Control {
    fn new(events: Events) -> Arc<Control> {
        Arc::new(Control {
            muted: AtomicBool::new(false),
            hung_up: AtomicBool::new(false),
            over: AtomicBool::new(false),
            events,
            links: Mutex::new(Vec::new()),
            peer: Mutex::new(None),
            sharing: Mutex::new(None),
            camera: Mutex::new(None),
            watching: Mutex::new(None),
            sink: Mutex::new(None),
        })
    }

    /// The other device, once connected.
    fn connected_peer(&self) -> Result<String> {
        self.peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("The call is not connected"))
    }

    /// Frames to wherever [`Control::set_video_sink`] says, while the call
    /// lasts.
    fn frames(self: &Arc<Self>) -> video::Sink {
        let c = Arc::downgrade(self);
        Arc::new(move |f| {
            let sink = c
                .upgrade()
                .and_then(|c| c.sink.lock().unwrap_or_else(|e| e.into_inner()).clone());
            if let Some(sink) = sink {
                sink(f);
            }
        })
    }

    /// Where the call's frames go (None: nowhere); both sides' next frames
    /// are keyframes, for a decoder starting.
    pub fn set_video_sink(&self, sink: Option<video::Sink>) {
        let on = sink.is_some();
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
        if on {
            self.video_keyframes();
        }
    }

    /// Asks for keyframes from this side's camera and the other side's.
    pub fn video_keyframes(&self) {
        if let Some(c) = self
            .camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.keyframe();
        }
        if let Some(w) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            w.keyframe();
        }
    }

    /// Turns this side's camera on (sent to the other device) or off.
    /// Reported as [`Event::Camera`].
    pub fn set_camera(self: &Arc<Self>, home: &std::path::Path, on: bool) -> Result<()> {
        let mut camera = self.camera.lock().unwrap_or_else(|e| e.into_inner());
        if !on {
            if let Some(c) = camera.as_ref() {
                log::info!("call: turning the camera off");
                c.stop();
            }
            return Ok(());
        }
        if camera.is_some() {
            return Ok(());
        }
        let peer = self.connected_peer()?;
        log::info!("call: sending the camera to {peer}");
        let c = self.clone();
        let started = video::start(
            home,
            &peer,
            self.frames(),
            Box::new(move |why| {
                log::info!(
                    "call: the camera stopped ({})",
                    if why.is_empty() { "turned off" } else { &why }
                );
                c.camera.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::Camera { on: false, why });
            }),
        )?;
        *camera = Some(started);
        drop(camera);
        self.say(Event::Camera {
            on: true,
            why: String::new(),
        });
        Ok(())
    }

    /// Whether this side's camera is sent.
    pub fn camera_on(&self) -> bool {
        self.camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Takes the other device's video (its parked stream `id`). Reported as
    /// [`Event::PeerVideo`].
    pub fn take_video(self: &Arc<Self>, home: &std::path::Path, id: u64) -> Result<()> {
        if self.is_over() {
            bail!("No call is in progress");
        }
        let c = self.clone();
        let receiving = video::receive(
            home,
            id,
            self.frames(),
            Box::new(move || {
                c.watching.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::PeerVideo { on: false });
            }),
        )?;
        if let Some(old) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(receiving)
        {
            old.stop();
        }
        self.say(Event::PeerVideo { on: true });
        Ok(())
    }

    /// Shares a screen or a window with the other device: the system's
    /// picker first. Reported as [`Event::Sharing`].
    pub fn share(self: &Arc<Self>, home: &std::path::Path) -> Result<()> {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "The call is not connected, or the other device requires a newer RemoteSync"
                )
            })?;
        let mut sharing = self.sharing.lock().unwrap_or_else(|e| e.into_inner());
        if sharing.is_some() {
            return Ok(());
        }
        let c = self.clone();
        log::info!("call: sharing with {peer}");
        let news = {
            let c = self.clone();
            Arc::new(move |n: share::News| match n {
                share::News::Requested => c.say(Event::ControlRequested),
                share::News::Control(on) => c.say(Event::Controlled { on }),
            }) as share::Notify
        };
        let started = share::start(
            home,
            &peer,
            news,
            Box::new(move |why| {
                log::info!(
                    "call: the share ended ({})",
                    if why.is_empty() { "stopped" } else { &why }
                );
                c.sharing.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::Sharing { on: false, why });
            }),
        )?;
        *sharing = Some(started);
        drop(sharing);
        self.say(Event::Sharing {
            on: true,
            why: String::new(),
        });
        Ok(())
    }

    /// Answers the other device's request to control the shared screen.
    pub fn answer_control(&self, allow: bool) -> Result<()> {
        match self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(s) => s.answer_control(allow),
            None => bail!("Nothing is shared"),
        }
    }

    /// Takes control of the shared screen back.
    pub fn take_back_control(&self) {
        if let Some(s) = self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            s.take_back();
        }
    }

    /// Whether this side shares.
    pub fn is_sharing(&self) -> bool {
        self.sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Stops this side's share, if one runs.
    pub fn stop_sharing(&self) {
        match self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(s) => {
                log::info!("call: stopping the share");
                s.stop();
            }
            None => log::debug!("call: no share to stop"),
        }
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
        let links = std::mem::take(&mut *self.links.lock().unwrap_or_else(|e| e.into_inner()));
        for l in links {
            let _ = send(&l, &Msg::End);
            l.close();
        }
    }

    /// The call is over: said once. Video ends with it.
    fn end(&self, why: String) {
        if let Some(c) = self
            .camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.stop();
        }
        if let Some(w) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            w.stop();
        }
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
pub fn place(home: &std::path::Path, devices: &[String], events: Events) -> Arc<Control> {
    let control = Control::new(events);
    let (home, devices, c) = (home.to_path_buf(), devices.to_vec(), control.clone());
    let spawned = std::thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let done = placing(&home, &devices, &c);
            c.finish(done);
        });
    if let Err(e) = spawned {
        control.end(e.to_string());
    }
    control
}

/// What became of ringing one device.
enum Rang {
    Ringing,
    Accepted(Arc<Link>, remotesync_core::service::relay::LinkReader),
    /// Not this one: why, and how much it says (declined above busy above
    /// no answer above failures).
    No(String, u8),
}

/// Rings each of `devices` (a person's, online), each on its own link: the
/// first to accept takes the call, and the others stop ringing.
fn placing(home: &std::path::Path, devices: &[String], c: &Arc<Control>) -> Result<()> {
    if devices.is_empty() {
        bail!("none of the person's devices is online");
    }
    let (tx, rx) = std::sync::mpsc::channel::<Rang>();
    for device in devices {
        let (home, device, tx, c) = (home.to_path_buf(), device.clone(), tx.clone(), c.clone());
        std::thread::Builder::new()
            .name("call-ring".into())
            .spawn(move || {
                let rang = ring_one(&home, &device, &c, &|r| {
                    let _ = tx.send(r);
                });
                if let Err(e) = rang {
                    let _ = tx.send(Rang::No(format!("{e:#}"), 0));
                }
            })?;
    }
    drop(tx);
    let mut answered = None;
    let mut best: Option<(String, u8)> = None;
    let mut left = devices.len();
    let mut rang = false;
    // The caller hears that the other side rings.
    let mut ringback = None;
    while left > 0 {
        let Ok(r) = rx.recv() else { break };
        match r {
            Rang::Ringing => {
                if !rang {
                    rang = true;
                    c.say(Event::Ringing);
                    ringback = ring::Ring::start(home, ring::Tune::Ringback)
                        .inspect_err(|e| log::info!("call: the ringback tone: {e:#}"))
                        .ok();
                }
            }
            Rang::Accepted(link, reader) => {
                answered = Some((link, reader));
                break;
            }
            Rang::No(why, rank) => {
                left -= 1;
                if best.as_ref().is_none_or(|(_, b)| rank > *b) {
                    best = Some((why, rank));
                }
            }
        }
    }
    // The speakers are free before the call opens them.
    if let Some(r) = ringback {
        r.stop();
    }
    let Some((link, reader)) = answered else {
        bail!(
            "{}",
            best.map(|(w, _)| w)
                .unwrap_or_else(|| "No device answered".into())
        );
    };
    // The others stop ringing.
    let others: Vec<Arc<Link>> = {
        let mut links = c.links.lock().unwrap_or_else(|e| e.into_inner());
        let others = links
            .iter()
            .filter(|l| !Arc::ptr_eq(l, &link))
            .cloned()
            .collect();
        *links = vec![link.clone()];
        others
    };
    for l in others {
        match send(&l, &Msg::End) {
            Ok(()) => log::info!("call: answered elsewhere: another device told to stop ringing"),
            Err(e) => log::warn!("call: answered elsewhere: telling another device failed: {e:#}"),
        }
        l.close();
    }
    talk(home, link, reader, c)
}

/// Rings one device, telling `said` what becomes of it.
fn ring_one(
    home: &std::path::Path,
    device: &str,
    c: &Arc<Control>,
    said: &dyn Fn(Rang),
) -> Result<()> {
    let link = Arc::new(Link::open(home, device, SERVICE)?);
    c.links
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(link.clone());
    send(
        &link,
        &Msg::Offer {
            codecs: vec![wire::Codec::OpusRtp],
        },
    )?;
    let mut reader = link.reader();
    loop {
        if c.hung_up.load(Ordering::Relaxed) {
            said(Rang::No(String::new(), 0));
            return Ok(());
        }
        match read::<Msg>(&mut reader) {
            Ok(Msg::Ringing) => said(Rang::Ringing),
            Ok(Msg::Accept) => {
                said(Rang::Accepted(link, reader));
                return Ok(());
            }
            Ok(Msg::Decline(why)) => {
                said(Rang::No(format!("Declined{}", sep(&why)), 3));
                return Ok(());
            }
            Ok(Msg::Busy) => {
                said(Rang::No("In another call".into(), 2));
                return Ok(());
            }
            Ok(Msg::NoAnswer) => {
                said(Rang::No("No answer".into(), 1));
                return Ok(());
            }
            Ok(_) => {}
            Err(_) => bail!("{device}: the call ended before it was answered"),
        }
    }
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
                c.links
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(link.clone());
                send(&link, &Msg::Accept)?;
                let reader = link.reader();
                talk(&home, link, reader, &c)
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
/// speakers, until either ends it. A missing or failing device does not end
/// it.
fn talk(
    home: &std::path::Path,
    link: Arc<Link>,
    mut reader: remotesync_core::service::relay::LinkReader,
    c: &Arc<Control>,
) -> Result<()> {
    let audio = Arc::new(audio::Audio::start(home)?);
    // Media as datagrams where the path carries them (a lost packet is
    // skipped, not waited for), else on the stream; taken either way.
    let datagrams = link.has_datagrams();
    *c.peer.lock().unwrap_or_else(|e| e.into_inner()) = link.peer().map(str::to_string);
    c.say(Event::Connected { datagrams });
    let lost = Arc::new(AtomicBool::new(false));
    // The other side hung up (said so), rather than the connection failing.
    let ended_there = Arc::new(AtomicBool::new(false));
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
        let ended_there = ended_there.clone();
        std::thread::Builder::new()
            .name("call-receive".into())
            .spawn(move || {
                loop {
                    match read_older::<Msg>(&mut reader) {
                        Ok(Msg::Media(rtp)) => audio.play(&rtp),
                        Ok(Msg::Sound(sound)) => c.say(Event::PeerSound(sound)),
                        Ok(Msg::End) => {
                            ended_there.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(_) => break,
                        Ok(_) => {}
                    }
                }
                lost.store(true, Ordering::SeqCst);
            })?;
    }
    // What the other side was told of this one's sound, and the windows of
    // its devices.
    let mut told = PeerSound::default();
    let mut shown: Option<Devices> = None;
    let why = loop {
        if c.hung_up.load(Ordering::Relaxed) {
            break String::new();
        }
        // The other side hanging up is an ordinary end, as hanging up here
        // is (no reason given); a failed connection is not.
        if ended_there.load(Ordering::SeqCst) {
            break String::new();
        }
        if lost.load(Ordering::SeqCst) {
            break "The connection to the other device was lost".to_string();
        }
        let devices = audio.devices();
        let lacks = |used: fn(&Devices) -> &Option<String>| {
            devices.as_ref().is_some_and(|d| used(d).is_none())
        };
        let (muted, no_microphone) = (c.muted(), lacks(|d| &d.microphone));
        let sound = PeerSound {
            muted: muted || no_microphone,
            no_microphone,
            no_speakers: lacks(|d| &d.speaker),
        };
        if sound != told {
            told = sound;
            audio.set_muted(muted);
            let _ = send(&link, &Msg::Sound(sound));
        }
        if let Some(d) = devices
            && shown.as_ref() != Some(&d)
        {
            shown = Some(d.clone());
            c.say(Event::Devices(d));
        }
        if let Some(rtp) = audio.capture(Duration::from_millis(100)) {
            let sent = if datagrams {
                link.send_datagram(&rtp).map_err(anyhow::Error::from)
            } else {
                send(&link, &Msg::Media(rtp))
            };
            if sent.is_err() {
                break "The connection was lost".to_string();
            }
        }
    };
    // A hang-up closes the link at once: whatever failed after it (a send,
    // the other side's stream) is the hang-up, not a lost connection.
    let why = if c.hung_up.load(Ordering::Relaxed) {
        String::new()
    } else {
        why
    };
    c.stop_sharing();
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
    // No microphone, no speakers, as last said.
    let lacking = Mutex::new((false, false));
    let events: Events = Arc::new(move |e| match e {
        Event::Ringing => println!("Ringing…"),
        Event::Connected { datagrams } => println!(
            "Connected{}. Type m and Enter to mute or unmute, s and Enter to share a screen or stop sharing, v and Enter to turn the camera on or off. Enter alone hangs up.",
            if datagrams {
                " (media as datagrams)"
            } else {
                " (media on the stream)"
            }
        ),
        Event::PeerSound(s) => {
            println!(
                "{}",
                if s.no_microphone {
                    "The other device has no microphone."
                } else if s.muted {
                    "The other device is muted."
                } else {
                    "The other device's microphone is on."
                }
            );
            if s.no_speakers {
                println!("The other device has no speakers.");
            }
        }
        Event::Devices(d) => {
            let now = (d.microphone.is_none(), d.speaker.is_none());
            let before =
                std::mem::replace(&mut *lacking.lock().unwrap_or_else(|e| e.into_inner()), now);
            if now.0 && !before.0 {
                println!("No microphone: the other device does not hear this one.");
            }
            if now.1 && !before.1 {
                println!("No speakers: the other device is not heard.");
            }
        }
        Event::Ended { why } => {
            let _ = done_tx.send(why);
        }
        Event::Sharing { on: true, .. } => println!("Sharing."),
        Event::Sharing { on: false, why } if why.is_empty() => println!("Sharing stopped."),
        Event::Sharing { on: false, why } => println!("{why}."),
        Event::ControlRequested => println!(
            "The other device asks to control the shared screen. Type c and Enter to allow, or d and Enter to decline."
        ),
        Event::Controlled { on: true } => println!(
            "The other device controls the shared screen. Type t and Enter, or press both Shift keys, to take control back."
        ),
        Event::Controlled { on: false } => println!("Control of the shared screen ended."),
        Event::Camera { on: true, .. } => println!("The camera is sent."),
        Event::Camera { on: false, why } if why.is_empty() => println!("The camera is off."),
        Event::Camera { on: false, why } => println!("{why}."),
        Event::PeerVideo { .. } => {}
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
        (Some(device), _) if !device.starts_with('-') => {
            let devices: Vec<String> = args.iter().skip(2).cloned().collect();
            place(&home, &devices, events)
        }
        _ => {
            return Some(usage(
                "remotesync call <device>… (each device rings, and the first to answer takes the call) | answer <id> | decline <id>",
            ));
        }
    };
    {
        let (c, home) = (control.clone(), home.clone());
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
                        Ok(_) if line.trim() == "c" || line.trim() == "d" => {
                            if let Err(e) = c.answer_control(line.trim() == "c") {
                                eprintln!("{e:#}.");
                            }
                        }
                        Ok(_) if line.trim() == "t" => c.take_back_control(),
                        Ok(_) if line.trim() == "v" => {
                            if let Err(e) = c.set_camera(&home, !c.camera_on()) {
                                eprintln!("{e:#}.");
                            }
                        }
                        Ok(_) if line.trim() == "s" => {
                            if c.is_sharing() {
                                c.stop_sharing();
                            } else if let Err(e) = c.share(&home) {
                                eprintln!("{e:#}.");
                            }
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
    // A share ends with the call: given a moment to tell its viewer, before
    // this process (and the share's thread) ends.
    control.stop_sharing();
    let until = Instant::now() + Duration::from_secs(2);
    while control.is_sharing() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let secs = started.elapsed().as_secs();
    Some(if why.is_empty() {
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
