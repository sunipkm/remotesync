//! Sharing a screen or a window during a call (the monorepo's
//! docs/proposals/remotesync/calls.md, "Sharing a Screen or a Window").
//!
//! The sharer picks a monitor or a window in the system's own picker, and
//! opens a stream of its own to the call's other device on [`SERVICE`]. On
//! it go remote desktop's viewer messages ([`crate::remote::wire`]): the
//! other device's viewer sends its `Hello`, and the sharer answers with the
//! picture's size, then encoded frames, size changes and the end. The other
//! device accepts the stream only during a call with that device, and parks
//! it for its app, which opens the viewer on it without input
//! (`remotesync view --share <id>`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncReadExt;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::capture::Picture;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::encode::Encoder;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::pace::{Pacer, Pass};
use crate::remote::wire::ToViewer as ToViewerMsg;
use crate::remote::wire::{Codec, Hello, ToHost};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::wire::{Monitor, ToViewer, frame, read};

/// The share service.
pub const SERVICE: &str = "remotesync.share/1";

/// What offered streams of shares are called (see `relay::offer`).
const KIND: &str = "share";

/// How long a share waits for the other device's viewer.
const WAIT_FOR_VIEWER: Duration = Duration::from_secs(30);

/// The largest picture sent, frames per second at most, and the target
/// bitrate: enough for text.
const MAX_SIZE: (u32, u32) = (1920, 1080);
const FPS: u32 = 30;
const KBPS: u32 = 2_500;
/// The bitrate through the relay, which other devices share (the calls
/// proposal's decision): less sharp, and slower to settle after a change.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const RELAY_KBPS: u32 = 500;
/// The bitrate is not lowered below this for a slow connection.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FLOOR_KBPS: u32 = 300;

/// Takes shares on `node`: from the other device of a call only, parked
/// for the user's app.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = offered(ui, conn).await {
                log::info!("share: from {peer}: {e:#}");
            }
        }
    });
}

/// One incoming share: parked until the app's viewer takes it, the sharer
/// gives up, or [`WAIT_FOR_VIEWER`].
async fn offered(node: Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_id,
        peer_name,
        mut stream,
        ..
    } = conn;
    if !relay::with(super::KIND, super::SERVICE, &peer_id) {
        bail!("no call with this device runs");
    }
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("share: {peer_name} shares: remotesync view --share {id}");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingShare {
            id,
            from: peer_name.clone(),
        });
    }
    let mut byte = [0u8; 1];
    let claim = tokio::select! {
        claim = claims.recv() => claim,
        // The sharer sends nothing before the viewer's hello: this is its end.
        _ = stream.read(&mut byte) => None,
        _ = tokio::time::sleep(WAIT_FOR_VIEWER) => None,
    };
    relay::withdraw(id);
    match claim {
        Some(c) => {
            let _ = c.send(stream);
        }
        None => log::info!("share: {peer_name}'s share was not viewed"),
    }
    Ok(())
}

/// What a share tells its call (the app, the command line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum News {
    /// The other device asks to control the shared screen.
    Requested,
    /// The other device controls the shared screen from now on, or no
    /// longer.
    Control(bool),
}

/// Who hears a share's news.
pub type Notify = Arc<dyn Fn(News) + Send + Sync>;

/// Control of a shared screen: requested, granted or not, the input that
/// injects the viewer's pointer and keys, and where on the desktop.
struct Controls {
    requested: AtomicBool,
    granted: AtomicBool,
    /// The shared screen, once picked (None: a window, or not yet).
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    screen: Mutex<Option<Screen>>,
    /// The input, opened at the first grant, and the shared screen in its
    /// coordinates.
    desktop: Mutex<Option<(Box<dyn remotesync_input::Desktop>, crate::remote::Rect)>>,
    /// To the viewer.
    link: Mutex<Option<Arc<Link>>>,
    notify: Notify,
}

/// A shared screen, as the picker gave it: where it is on the desktop,
/// where the system says, and its size, in the input's coordinates
/// (pixels on Windows and Linux, points on macOS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub origin: Option<(i32, i32)>,
    pub size: (u32, u32),
}

/// The display among `displays` (the input's) that is `screen`: the one at
/// its origin, else the only one of its size, else the only one.
fn resolve(displays: &[remotesync_input::Bounds], screen: &Screen) -> Option<crate::remote::Rect> {
    let rect = |b: &remotesync_input::Bounds| crate::remote::Rect {
        x: b.x,
        y: b.y,
        width: u32::try_from(b.width).unwrap_or(0),
        height: u32::try_from(b.height).unwrap_or(0),
    };
    if let Some((x, y)) = screen.origin
        && let Some(d) = displays.iter().find(|d| d.x == x && d.y == y)
    {
        return Some(rect(d));
    }
    let sized: Vec<_> = displays
        .iter()
        .filter(|d| {
            u32::try_from(d.width).ok() == Some(screen.size.0)
                && u32::try_from(d.height).ok() == Some(screen.size.1)
        })
        .collect();
    match (sized.as_slice(), displays) {
        ([one], _) => Some(rect(one)),
        ([], [one]) => Some(rect(one)),
        _ => None,
    }
}

impl Controls {
    fn tell(&self, msg: &ToViewerMsg) {
        let link = self.link.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let (Some(link), Ok(bytes)) = (link, crate::remote::wire::frame(msg)) {
            let _ = link.send(&bytes);
        }
    }

    /// The sharer's answer to a request.
    fn answer(&self, allow: bool) -> Result<()> {
        if !self.requested.swap(false, Ordering::Relaxed) {
            bail!("The other device has not asked for control");
        }
        if !allow {
            self.tell(&ToViewerMsg::Control(false));
            return Ok(());
        }
        let opened = self.open();
        if let Err(e) = &opened {
            log::warn!("share: control: {e:#}");
            self.tell(&ToViewerMsg::Control(false));
        }
        opened?;
        self.granted.store(true, Ordering::Relaxed);
        log::info!("share: control granted");
        self.tell(&ToViewerMsg::Control(true));
        (self.notify)(News::Control(true));
        Ok(())
    }

    /// The input, opened once, and the shared screen in its coordinates.
    fn open(&self) -> Result<()> {
        let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
        if desktop.is_some() {
            return Ok(());
        }
        let screen = self
            .screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ok_or_else(|| anyhow!("Control requires sharing a whole screen"))?;
        let input = remotesync_input::open()?;
        let rect = resolve(&input.displays()?, &screen).ok_or_else(|| {
            anyhow!("The shared screen was not found among this computer's displays")
        })?;
        *desktop = Some((input, rect));
        Ok(())
    }

    /// Takes control back (the sharer, the viewer, or the share's end).
    fn revoke(&self) {
        self.requested.store(false, Ordering::Relaxed);
        if self.granted.swap(false, Ordering::Relaxed) {
            if let Some((d, _)) = self
                .desktop
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                d.release_all();
            }
            log::info!("share: control taken back");
            self.tell(&ToViewerMsg::Control(false));
            (self.notify)(News::Control(false));
        }
    }

    /// The viewer's input, where control is granted.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    fn input(&self, msg: ToHost) {
        if !self.granted.load(Ordering::Relaxed) {
            return;
        }
        if let Some((d, rect)) = self
            .desktop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            crate::remote::host::apply(d.as_ref(), *rect, msg);
        }
    }
}

/// A share in progress, from this device.
pub struct Sharing {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    stop: Arc<AtomicBool>,
    controls: Arc<Controls>,
}

impl Sharing {
    /// Stops sharing (its end is reported as it ends).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Answers the other device's request for control.
    pub fn answer_control(&self, allow: bool) -> Result<()> {
        self.controls.answer(allow)
    }

    /// Takes control of the shared screen back.
    pub fn take_back(&self) {
        self.controls.revoke();
    }
}

fn controls(notify: Notify) -> Arc<Controls> {
    Arc::new(Controls {
        requested: AtomicBool::new(false),
        granted: AtomicBool::new(false),
        screen: Mutex::new(None),
        desktop: Mutex::new(None),
        link: Mutex::new(None),
        notify,
    })
}

/// Starts sharing with `peer` (a device's name or ID), on a thread of its
/// own: the picker first, then the stream. `ended` is told why it ended
/// (empty when this side stopped it).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn start(
    home: &Path,
    peer: &str,
    notify: Notify,
    ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sharing> {
    let stop = Arc::new(AtomicBool::new(false));
    let controls = controls(notify);
    let (home, peer, halt, c) = (
        home.to_path_buf(),
        peer.to_string(),
        stop.clone(),
        controls.clone(),
    );
    std::thread::Builder::new()
        .name("call-share".into())
        .spawn(move || {
            let why = match share(&home, &peer, &halt, &c) {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            c.revoke();
            ended(why);
        })?;
    Ok(Sharing { stop, controls })
}

/// Sharing is supported on Linux, macOS and Windows.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn start(
    _home: &Path,
    _peer: &str,
    _notify: Notify,
    _ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sharing> {
    bail!("Sharing a screen is not yet supported on this system")
}

/// The share itself, until stopped or either side ends it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn share(home: &Path, peer: &str, stop: &Arc<AtomicBool>, controls: &Arc<Controls>) -> Result<()> {
    let mut source = source::pick()?;
    let screen = source.screen();
    log::info!(
        "share: picked {}; opening the stream to {peer}",
        if screen.is_some() {
            "a screen"
        } else {
            "a window"
        }
    );
    *controls.screen.lock().unwrap_or_else(|e| e.into_inner()) = screen;
    let link = Arc::new(Link::open(home, peer, SERVICE).map_err(|e| {
        if format!("{e:#}").contains("No service") {
            anyhow!("The other device requires a newer RemoteSync to show shared screens")
        } else {
            e
        }
    })?);
    *controls.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
    // The viewer's messages: its hello first, then requests for control and
    // its input, until it ends.
    let (hello_tx, hello_rx) = mpsc::channel::<Hello>();
    let pace = Arc::new(Pace {
        pacer: Mutex::new(Pacer::new("share", KBPS, FLOOR_KBPS)),
        keyframe: AtomicBool::new(false),
    });
    {
        let (mut reader, halt, c) = (link.reader(), stop.clone(), controls.clone());
        let pace = pace.clone();
        std::thread::Builder::new()
            .name("call-share-read".into())
            .spawn(move || {
                if let Ok(hello) = read::<Hello>(&mut reader) {
                    let _ = hello_tx.send(hello);
                    while let Ok(msg) = read::<ToHost>(&mut reader) {
                        match msg {
                            ToHost::End => break,
                            ToHost::Received(micros) => {
                                pace.pacer().received(micros, Instant::now());
                            }
                            ToHost::Keyframe => pace.keyframe.store(true, Ordering::Relaxed),
                            ToHost::RequestControl => {
                                let screen =
                                    c.screen.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                                if screen && !c.granted.load(Ordering::Relaxed) {
                                    log::info!("share: control requested");
                                    c.requested.store(true, Ordering::Relaxed);
                                    (c.notify)(News::Requested);
                                } else if !screen {
                                    c.tell(&ToViewerMsg::Control(false));
                                }
                            }
                            ToHost::ReleaseControl => c.revoke(),
                            other => c.input(other),
                        }
                    }
                }
                c.revoke();
                halt.store(true, Ordering::Relaxed);
            })?;
    }
    let mut waited = Duration::ZERO;
    let hello = loop {
        match hello_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(h) => break h,
            Err(mpsc::RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => {
                waited += Duration::from_millis(200);
                if waited > WAIT_FOR_VIEWER + Duration::from_secs(5) {
                    link.close();
                    bail!("The other device did not open the shared screen");
                }
            }
            _ => {
                link.close();
                return if stop.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(anyhow!("The other device did not accept the share"))
                };
            }
        }
    };
    log::info!("share: the viewer is connected");
    if !hello.codecs.contains(&Codec::H264) {
        link.close();
        bail!("The other device does not decode H.264");
    }
    if hello.acks {
        pace.pacer().acknowledged();
    }
    let sent = send_pictures(&link, source.as_mut(), stop, controls, &pace, hello.acks);
    log::info!(
        "share: sending ended ({})",
        match &sent {
            Ok(()) => "stopped".to_string(),
            Err(e) => format!("{e:#}"),
        }
    );
    let why = match &sent {
        Ok(()) => STOPPED.to_string(),
        Err(e) => format!("{STOPPED}: {e:#}"),
    };
    if let Ok(bytes) = frame(&ToViewer::Ended(why)) {
        let _ = link.send(&bytes);
    }
    link.close();
    sent
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
/// The picture's size as sent: `size` within [`MAX_SIZE`], keeping its
/// shape, in even numbers (H.264's chroma).
fn sent_size(size: (u32, u32)) -> (u32, u32) {
    let (w, h) = (size.0.max(2), size.1.max(2));
    let scale = (f64::from(MAX_SIZE.0) / f64::from(w))
        .min(f64::from(MAX_SIZE.1) / f64::from(h))
        .min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
/// How the share is sent as its viewer keeps up.
struct Pace {
    pacer: Mutex<Pacer>,
    /// A keyframe is needed: the viewer asked, or frames were dropped.
    keyframe: AtomicBool,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Pace {
    fn pacer(&self) -> std::sync::MutexGuard<'_, Pacer> {
        self.pacer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
/// An encoder and the thread that sends its frames, until stopped.
struct Encoding {
    encoder: Arc<Encoder>,
    input: (u32, u32),
    halt: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Encoding {
    fn start(
        link: &Arc<Link>,
        input: (u32, u32),
        kbps: u32,
        stop: &Arc<AtomicBool>,
        pace: &Arc<Pace>,
    ) -> Result<Encoding> {
        let output = sent_size(input);
        let encoder = Arc::new(Encoder::start(input, output, FPS, kbps)?);
        let halt = Arc::new(AtomicBool::new(false));
        let (enc, link, own, all) = (encoder.clone(), link.clone(), halt.clone(), stop.clone());
        let pace = pace.clone();
        pace.pacer().restarted();
        let thread = std::thread::Builder::new()
            .name("call-share-send".into())
            .spawn(move || {
                // Drained until this encoder is finished, even once the share
                // stops or a send fails: an encoder whose output nobody takes
                // may block the picture handed to it (Media Foundation's
                // does), and the share would never see that it stopped.
                let mut sending = true;
                while !own.load(Ordering::Relaxed) {
                    let frame_sent = match enc.next(Duration::from_millis(100)) {
                        Ok(Some(f)) if sending && !all.load(Ordering::Relaxed) => {
                            let pass = {
                                let (mut pacer, now) = (pace.pacer(), Instant::now());
                                let pass = pacer.pass(f.keyframe, now);
                                if pass == Pass::Send {
                                    pacer.sent(f.micros, f.data.len(), now);
                                }
                                pass
                            };
                            match pass {
                                Pass::Send => frame(&ToViewer::Frame {
                                    micros: f.micros,
                                    keyframe: f.keyframe,
                                    data: f.data,
                                })
                                .and_then(|bytes| Ok(link.send(&bytes)?)),
                                Pass::Drop => Ok(()),
                                Pass::DropAndAsk => {
                                    pace.keyframe.store(true, Ordering::Relaxed);
                                    Ok(())
                                }
                            }
                        }
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = frame_sent {
                        log::info!("share: {e:#}");
                        all.store(true, Ordering::Relaxed);
                        sending = false;
                    }
                }
            })?;
        Ok(Encoding {
            encoder,
            input,
            halt,
            thread: Some(thread),
        })
    }

    fn finish(mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
/// The source's pictures, encoded, to the viewer: its size first, and a new
/// encoder whenever the picture's size changes (a window resized).
fn send_pictures(
    link: &Arc<Link>,
    source: &mut dyn source::Source,
    stop: &Arc<AtomicBool>,
    controls: &Arc<Controls>,
    pace: &Arc<Pace>,
    acks: bool,
) -> Result<()> {
    let first = loop {
        if stop.load(Ordering::Relaxed) || source.finished() {
            return Ok(());
        }
        if let Some(p) = source.next(Duration::from_millis(200))? {
            break p;
        }
    };
    let (picture, size) = first;
    let (width, height) = sent_size(size);
    link.send(&frame(&ToViewer::Granted {
        codec: Codec::H264,
        width,
        height,
        input: false,
        platform: std::env::consts::OS.into(),
        monitor: 0,
        monitors: vec![Monitor {
            name: "Shared".into(),
            width,
            height,
            primary: true,
        }],
        live: false,
        acks,
        fps_most: 0,
    })?)?;
    let screen = controls
        .screen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    link.send(&frame(&ToViewer::Controllable(screen))?)?;
    // Through the relay, at its bitrate; at the full one again once the path
    // is direct (the link hears its path as it is read). Lower while the
    // viewer does not keep up.
    let wanted = |link: &Link| {
        let limit = if link.relayed() { RELAY_KBPS } else { KBPS };
        pace.pacer().kbps(limit, Instant::now())
    };
    let mut kbps = wanted(link);
    log::info!("share: at {kbps} kbit/s");
    let mut encoding = Encoding::start(link, size, kbps, stop, pace)?;
    encoding.encoder.push(picture)?;
    while !stop.load(Ordering::Relaxed) && !source.finished() {
        // Both Shift keys at once take control back (the sharer's own
        // typing does not, so that a password prompt can be answered).
        if controls.granted.load(Ordering::Relaxed) && keys::both_shifts() {
            log::info!("share: both Shift keys pressed");
            controls.revoke();
        }
        let now = wanted(link);
        if now != kbps {
            kbps = now;
            log::info!("share: at {kbps} kbit/s");
            if let Err(e) = encoding.encoder.set_kbps(kbps) {
                log::info!("share: the bitrate: {e:#}");
            }
        }
        let asked = pace.keyframe.swap(false, Ordering::Relaxed);
        if asked {
            encoding.encoder.keyframe();
        }
        let Some((picture, size)) = source.next(Duration::from_millis(200))? else {
            // Nothing changed on the screen: the viewer still needs the
            // picture it asked for, or whose frame was dropped.
            if asked || pace.pacer().owes_picture() {
                encoding.encoder.again()?;
            }
            continue;
        };
        if size != encoding.input {
            encoding.finish();
            let (width, height) = sent_size(size);
            link.send(&frame(&ToViewer::Resized { width, height })?)?;
            encoding = Encoding::start(link, size, kbps, stop, pace)?;
        }
        encoding.encoder.push(picture)?;
    }
    encoding.finish();
    Ok(())
}

/// The viewer of a share from the call's other device: the parked stream
/// `id`, taken once (a share is not reconnected).
pub fn viewer_connection(home: &Path, id: u64) -> Result<crate::remote::ViewerConnect> {
    let link = Arc::new(Link::take(home, id).context("the share")?);
    let once = Arc::new(Mutex::new(Some(link)));
    Ok(Arc::new(move || {
        let link = once
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| crate::remote::NoReconnect(SHARE_ENDED.into()))?;
        let sender = link.clone();
        Ok(crate::remote::ViewerConnection {
            reader: Box::new(link.reader()),
            send: Arc::new(move |bytes: &[u8]| sender.send(bytes)),
        })
    }))
}

/// What a share's viewer says when its stream ended (a share is not
/// reconnected): the window closes without a word.
const SHARE_ENDED: &str = "the share ended";

/// What the sharer says when it stops on purpose (its viewer's window then
/// closes without a word).
const STOPPED: &str = "Sharing stopped";

/// Whether a share's viewer ended without anything to tell its user: the
/// sharer stopped, or the share's stream ended with the call.
pub fn ended_quietly(why: &str) -> bool {
    why == STOPPED || why == SHARE_ENDED
}

/// What the viewer of a share asks for.
pub fn viewer_hello() -> Hello {
    Hello {
        codecs: vec![Codec::H264],
        max_width: MAX_SIZE.0,
        max_height: MAX_SIZE.1,
        fps: FPS,
        kbps: KBPS,
        control: false,
        audio: Vec::new(),
        display: (0, 0),
        monitor: None,
        audio_kbps: 0,
        acks: true,
    }
}

/// Whether both Shift keys are held now: the sharer takes control back.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod keys {
    #[cfg(windows)]
    pub fn both_shifts() -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LSHIFT, VK_RSHIFT};
        // SAFETY: plain queries of two keys' state.
        unsafe {
            GetAsyncKeyState(i32::from(VK_LSHIFT.0)) < 0
                && GetAsyncKeyState(i32::from(VK_RSHIFT.0)) < 0
        }
    }

    #[cfg(target_os = "macos")]
    pub fn both_shifts() -> bool {
        use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};
        // kVK_Shift and kVK_RightShift.
        let down = |key| CGEventSource::key_state(CGEventSourceStateID::CombinedSessionState, key);
        down(0x38) && down(0x3C)
    }

    /// On X11; Wayland lets no program read the keyboard (the button
    /// remains there).
    #[cfg(target_os = "linux")]
    pub fn both_shifts() -> bool {
        use std::sync::OnceLock;
        use x11rb::protocol::xproto::ConnectionExt;
        use x11rb::rust_connection::RustConnection;
        static X: OnceLock<Option<RustConnection>> = OnceLock::new();
        let conn = X.get_or_init(|| {
            let wayland = std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
            if wayland || std::env::var_os("DISPLAY").is_none() {
                return None;
            }
            x11rb::connect(None).ok().map(|(c, _)| c)
        });
        let Some(conn) = conn.as_ref() else {
            return false;
        };
        let Ok(keys) = conn
            .query_keymap()
            .map_err(drop)
            .and_then(|c| c.reply().map_err(drop))
        else {
            return false;
        };
        // Shift_L and Shift_R's keycodes (evdev's, plus 8).
        let down = |code: usize| {
            keys.keys
                .get(code / 8)
                .is_some_and(|b| (b >> (code % 8)) & 1 == 1)
        };
        down(50) && down(62)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
/// Each system's picker and capture, behind the same names.
mod source {
    use std::time::Duration;

    use anyhow::Result;

    use super::Picture;

    /// Pictures of what was picked, as they change, with their size.
    pub trait Source: Send {
        /// The next picture, waiting at most `wait`.
        fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>>;

        /// The user ended the share with the system's own control: an
        /// ordinary stop.
        fn finished(&self) -> bool {
            false
        }

        /// A whole screen was shared, and where (None: a window or an
        /// application, which cannot be controlled).
        fn screen(&self) -> Option<super::Screen> {
            None
        }
    }

    #[cfg(target_os = "linux")]
    pub use linux::pick;
    #[cfg(target_os = "macos")]
    pub use mac::pick;
    #[cfg(windows)]
    pub use win::pick;

    #[cfg(windows)]
    mod win {
        use std::time::{Duration, Instant};

        use anyhow::{Context, Result, anyhow, bail};
        use windows::Graphics::Capture::{
            Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCapturePicker,
            GraphicsCaptureSession,
        };
        use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Graphics::SizeInt32;
        use windows::Win32::Foundation::{HMODULE, HWND};
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
            ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::System::WinRT::Direct3D11::{
            CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
        };
        use windows::Win32::UI::Shell::IInitializeWithWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        use windows::core::Interface;

        use super::{Picture, Source};
        use crate::remote::capture::staging_texture;

        /// Frames in the pool: one being read, one being drawn.
        const BUFFERS: i32 = 2;

        /// The picked window or monitor, captured.
        struct Picked {
            context: ID3D11DeviceContext,
            device: ID3D11Device,
            winrt: IDirect3DDevice,
            pool: Direct3D11CaptureFramePool,
            session: GraphicsCaptureSession,
            /// The pool's frame size, and a staging texture of the content's
            /// size (in even numbers), with that size.
            pool_size: SizeInt32,
            staging: Option<(ID3D11Texture2D, (u32, u32))>,
            screen: Option<super::super::Screen>,
        }

        // SAFETY: the device is created without the single-threaded flag,
        // the frame pool is free-threaded, and the share uses it from one
        // thread at a time.
        unsafe impl Send for Picked {}

        impl Drop for Picked {
            fn drop(&mut self) {
                let _ = self.session.Close();
                let _ = self.pool.Close();
            }
        }

        impl Source for Picked {
            fn screen(&self) -> Option<super::super::Screen> {
                self.screen
            }

            fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
                let until = Instant::now() + wait;
                // A null frame (none yet) is an error to the bindings.
                let frame = loop {
                    if let Ok(f) = self.pool.TryGetNextFrame() {
                        break f;
                    }
                    if Instant::now() >= until {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                };
                let content = frame.ContentSize()?;
                // A window resized: frames of the new size from the next on.
                if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height
                {
                    self.pool.Recreate(
                        &self.winrt,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        BUFFERS,
                        content,
                    )?;
                    self.pool_size = content;
                }
                let even = |v: i32| u32::try_from(v.max(2)).unwrap_or(2) & !1;
                let size = (even(content.Width), even(content.Height));
                if self.staging.as_ref().is_none_or(|(_, s)| *s != size) {
                    self.staging = Some((staging_texture(&self.device, size.0, size.1)?, size));
                }
                let (staging, _) = self.staging.as_ref().context("no staging texture")?;
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                // SAFETY: the frame's own texture, read before the frame is
                // closed; the region lies within the frame and the staging
                // texture, and the mapping is released before returning.
                let bgrx = unsafe {
                    let texture: ID3D11Texture2D = access.GetInterface()?;
                    let region = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: size.0,
                        bottom: size.1,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        staging,
                        0,
                        0,
                        0,
                        0,
                        &texture,
                        0,
                        Some(&region),
                    );
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .context("reading the picture")?;
                    let row = size.0 as usize * 4;
                    let pitch = mapped.RowPitch as usize;
                    let data = std::slice::from_raw_parts(
                        mapped.pData as *const u8,
                        pitch * size.1 as usize,
                    );
                    let mut bgrx = Vec::with_capacity(row * size.1 as usize);
                    for r in 0..size.1 as usize {
                        let start = r * pitch;
                        let line = data
                            .get(start..start + row)
                            .ok_or_else(|| anyhow!("a picture shorter than its size"));
                        match line {
                            Ok(l) => bgrx.extend_from_slice(l),
                            Err(e) => {
                                self.context.Unmap(staging, 0);
                                return Err(e);
                            }
                        }
                    }
                    self.context.Unmap(staging, 0);
                    bgrx
                };
                let _ = frame.Close();
                Ok(Some((bgrx, size)))
            }
        }

        /// The monitor of a picked item's size, where it is on the desktop:
        /// the picker does not say whether it gave a monitor or a window,
        /// and a window as large as a monitor is taken for one.
        fn monitor_of(size: SizeInt32) -> Option<super::super::Screen> {
            use windows::Win32::Foundation::{LPARAM, RECT};
            use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
            use windows::core::BOOL;
            unsafe extern "system" fn each(
                _: HMONITOR,
                _: HDC,
                rect: *mut RECT,
                found: LPARAM,
            ) -> BOOL {
                // SAFETY: the pointers Windows gives for the call, and the
                // vector passed below, alive until EnumDisplayMonitors returns.
                unsafe {
                    if let (Some(r), Some(all)) =
                        (rect.as_ref(), (found.0 as *mut Vec<RECT>).as_mut())
                    {
                        all.push(*r);
                    }
                }
                BOOL(1)
            }
            let mut all: Vec<RECT> = Vec::new();
            // SAFETY: the callback only pushes to `all`, which outlives the call.
            let _ = unsafe {
                EnumDisplayMonitors(
                    None,
                    None,
                    Some(each),
                    LPARAM(&mut all as *mut Vec<RECT> as isize),
                )
            };
            let r = all
                .iter()
                .find(|r| r.right - r.left == size.Width && r.bottom - r.top == size.Height)?;
            Some(super::super::Screen {
                origin: Some((r.left, r.top)),
                size: (
                    u32::try_from(size.Width).ok()?,
                    u32::try_from(size.Height).ok()?,
                ),
            })
        }

        /// The window to show the picker over: the app's, in front when its
        /// user pressed Share Screen.
        fn owner() -> Result<HWND> {
            // SAFETY: plain queries of the foreground window and its process.
            unsafe {
                let window = GetForegroundWindow();
                let mut process = 0u32;
                GetWindowThreadProcessId(window, Some(&mut process));
                if window.is_invalid() || process != GetCurrentProcessId() {
                    bail!("Open the RemoteSync window to share a screen");
                }
                Ok(window)
            }
        }

        /// The system's picker (Windows.Graphics.Capture), then a frame pool
        /// of what was picked.
        pub fn pick() -> Result<Box<dyn Source>> {
            // SAFETY: this thread's COM, for the WinRT objects below; already
            // initialized is fine.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let window = owner()?;
            let picker = GraphicsCapturePicker::new().context("the capture picker")?;
            // SAFETY: a window of this process, for the picker to belong to.
            unsafe { picker.cast::<IInitializeWithWindow>()?.Initialize(window)? };
            let item: GraphicsCaptureItem = picker
                .PickSingleItemAsync()?
                .join()
                .map_err(|_| anyhow!("Sharing was cancelled"))?;
            // A cancelled picker answers without an item.
            let size = item.Size().map_err(|_| anyhow!("Sharing was cancelled"))?;
            let mut device = None;
            let mut context = None;
            // SAFETY: the out-pointers are locals.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .context("Direct3D")?;
            let device: ID3D11Device = device.context("no Direct3D device")?;
            let context = context.context("no Direct3D context")?;
            let dxgi: IDXGIDevice = device.cast()?;
            // SAFETY: a Direct3D device's DXGI interface.
            let winrt: IDirect3DDevice =
                unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                BUFFERS,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            // Windows 10 2004 and later; earlier ones draw the cursor anyway.
            let _ = session.SetIsCursorCaptureEnabled(true);
            session.StartCapture()?;
            Ok(Box::new(Picked {
                context,
                device,
                winrt,
                pool,
                session,
                pool_size: size,
                staging: None,
                screen: monitor_of(size),
            }))
        }
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use std::sync::{Arc, Condvar, Mutex, mpsc};
        use std::time::Duration;

        use anyhow::{Result, anyhow, bail};
        use objc2::rc::Retained;
        use objc2::runtime::ProtocolObject;
        use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send};
        use objc2_core_graphics::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
        use objc2_core_media::CMTime;
        use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
        use objc2_screen_capture_kit::{
            SCContentFilter, SCContentSharingPicker, SCContentSharingPickerConfiguration,
            SCContentSharingPickerMode, SCContentSharingPickerObserver, SCShareableContentStyle,
            SCStream, SCStreamConfiguration, SCStreamOutputType,
        };

        use super::{Picture, Source};
        use crate::remote::stream_mac::{Stream, message};

        /// How long the picker waits for the user.
        const PICKING: Duration = Duration::from_secs(300);

        /// What the user picked, from the main thread to the share's.
        struct Picked(Retained<SCContentFilter>);
        // SAFETY: the picker's filter is not changed after it gave it.
        unsafe impl Send for Picked {}

        type Answer = Mutex<Option<mpsc::Sender<Result<Picked, String>>>>;

        struct Ivars {
            answer: Answer,
        }

        define_class!(
            // SAFETY: NSObject has no requirements for its subclasses, and
            // this implements no Drop.
            #[unsafe(super(NSObject))]
            #[name = "RemoteSyncSharePicker"]
            #[ivars = Ivars]
            struct Observer;

            // SAFETY: nothing to uphold.
            unsafe impl NSObjectProtocol for Observer {}

            // SAFETY: the signatures are the protocol's.
            unsafe impl SCContentSharingPickerObserver for Observer {
                #[unsafe(method(contentSharingPicker:didCancelForStream:))]
                unsafe fn did_cancel(
                    &self,
                    _picker: &SCContentSharingPicker,
                    _stream: Option<&SCStream>,
                ) {
                    self.say(Err("Sharing was cancelled".into()));
                }

                #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
                unsafe fn did_update(
                    &self,
                    _picker: &SCContentSharingPicker,
                    filter: &SCContentFilter,
                    _stream: Option<&SCStream>,
                ) {
                    self.say(Ok(Picked(filter.retain())));
                }

                #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
                unsafe fn did_fail(&self, error: &NSError) {
                    self.say(Err(format!("the picker did not start: {}", message(error))));
                }
            }
        );

        impl Observer {
            /// The first answer goes to the share; later ones are dropped.
            fn say(&self, answer: Result<Picked, String>) {
                if let Some(tx) = self
                    .ivars()
                    .answer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = tx.send(answer);
                }
            }
        }

        /// The observer, moved between the main thread and the share's.
        struct OnMain(Retained<Observer>);
        // SAFETY: the observer is only used on the main thread (where it is
        // made, added, removed and released), and its state is behind a lock.
        unsafe impl Send for OnMain {}

        /// The observer, kept while the picker is active; removed and
        /// released on the main thread when dropped.
        struct Kept(Option<OnMain>);

        impl Drop for Kept {
            fn drop(&mut self) {
                if let Some(observer) = self.0.take() {
                    dispatch2::run_on_main(move |_| {
                        // SAFETY: the shared picker, on the main thread.
                        unsafe {
                            let picker = SCContentSharingPicker::sharedPicker();
                            picker.removeObserver(ProtocolObject::from_ref(&*observer.0));
                            picker.setActive(false);
                        }
                        drop(observer);
                    });
                }
            }
        }

        /// The newest picture, and how many have come.
        type Newest = Arc<(Mutex<(Option<Picture>, u64)>, Condvar)>;

        /// The picked window, application or display, captured.
        struct Picker {
            stream: Stream,
            newest: Newest,
            seen: u64,
            size: (u32, u32),
            screen: Option<super::super::Screen>,
            _kept: Kept,
        }

        impl Source for Picker {
            fn finished(&self) -> bool {
                self.stream.stopped_by_user()
            }

            fn screen(&self) -> Option<super::super::Screen> {
                self.screen
            }

            fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
                if self.stream.stopped_by_user() {
                    return Ok(None);
                }
                if let Some(why) = self.stream.stopped() {
                    bail!("macOS stopped the capture: {why}");
                }
                let (newest, came) = &*self.newest;
                let given = newest.lock().unwrap_or_else(|e| e.into_inner());
                let (given, _) = came
                    .wait_timeout_while(given, wait, |(_, n)| *n == self.seen)
                    .unwrap_or_else(|e| e.into_inner());
                if given.1 == self.seen {
                    return Ok(None);
                }
                self.seen = given.1;
                Ok(given.0.clone().map(|p| (p, self.size)))
            }
        }

        /// The system's picker (macOS 14 and later), then a stream of what
        /// was picked. The picker stays active while sharing, and is
        /// deactivated when the share ends.
        pub fn pick() -> Result<Box<dyn Source>> {
            let (tx, rx) = mpsc::channel();
            let kept = dispatch2::run_on_main(move |_| {
                let observer = Observer::alloc().set_ivars(Ivars {
                    answer: Mutex::new(Some(tx)),
                });
                // SAFETY: NSObject's initializer.
                let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
                // SAFETY: the shared picker and a new configuration, on the
                // main thread; the observer is kept until it is removed.
                unsafe {
                    let picker = SCContentSharingPicker::sharedPicker();
                    let configuration = SCContentSharingPickerConfiguration::new();
                    configuration.setAllowedPickerModes(
                        SCContentSharingPickerMode::SingleWindow
                            | SCContentSharingPickerMode::SingleApplication
                            | SCContentSharingPickerMode::SingleDisplay,
                    );
                    picker.setDefaultConfiguration(&configuration);
                    picker.addObserver(ProtocolObject::from_ref(&*observer));
                    picker.setActive(true);
                    picker.present();
                }
                Kept(Some(OnMain(observer)))
            });
            let picked = match rx.recv_timeout(PICKING) {
                Ok(Ok(p)) => p,
                Ok(Err(why)) => bail!("{why}"),
                Err(_) => bail!("Nothing was picked"),
            };
            // SAFETY: plain properties of the picker's filter.
            let (rect, scale, style) = unsafe {
                (
                    picked.0.contentRect(),
                    picked.0.pointPixelScale(),
                    picked.0.style(),
                )
            };
            // A display, by its size in points (the pointer's units).
            let screen =
                (style == SCShareableContentStyle::Display).then(|| super::super::Screen {
                    origin: None,
                    size: (
                        rect.size.width.max(0.0) as u32,
                        rect.size.height.max(0.0) as u32,
                    ),
                });
            let pixels = |points: f64| (points * f64::from(scale)).max(2.0) as u32;
            let size = super::super::sent_size((pixels(rect.size.width), pixels(rect.size.height)));
            // SAFETY: a new configuration, set up before it is used; the
            // matrix is Core Graphics' own constant.
            let configuration = unsafe {
                let c = SCStreamConfiguration::new();
                c.setWidth(size.0 as usize);
                c.setHeight(size.1 as usize);
                c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
                c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
                c.setMinimumFrameInterval(CMTime::new(1, 30));
                c.setQueueDepth(6);
                c.setShowsCursor(true);
                c
            };
            let newest = Newest::default();
            let to = newest.clone();
            let stream = Stream::start_filter(
                &picked.0,
                &configuration,
                SCStreamOutputType::Screen,
                move |sample| {
                    // Samples without a picture say that nothing changed.
                    // SAFETY: a valid sample, for the call.
                    if let Some(picture) = unsafe { sample.image_buffer() } {
                        let (newest, came) = &*to;
                        let mut given = newest.lock().unwrap_or_else(|e| e.into_inner());
                        given.0 = Some(Picture(picture));
                        given.1 += 1;
                        drop(given);
                        came.notify_all();
                    }
                },
            )
            .map_err(|e| anyhow!("{e:#}"))?;
            Ok(Box::new(Picker {
                stream,
                newest,
                seen: 0,
                size,
                screen,
                _kept: kept,
            }))
        }
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use std::os::fd::{AsRawFd, OwnedFd};
        use std::time::Duration;

        use anyhow::{Context, Result, anyhow, bail};
        use ashpd::desktop::PersistMode;
        use ashpd::desktop::screencast::{
            CursorMode, Screencast, SelectSourcesOptions, SourceType,
        };
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;

        use super::{Picture, Source};

        /// A GStreamer pipeline's BGRx pictures, and what keeps its source
        /// open (the portal's session and its PipeWire connection).
        struct Pipeline {
            pipeline: gst::Pipeline,
            sink: gst_app::AppSink,
            screen: Option<super::super::Screen>,
            _portal: Option<Portal>,
        }

        /// The portal's side of a share, kept while it runs.
        struct Portal {
            _fd: OwnedFd,
            _session: ashpd::desktop::Session<Screencast>,
            _proxy: Screencast,
            _rt: tokio::runtime::Runtime,
        }

        impl Drop for Pipeline {
            fn drop(&mut self) {
                let _ = self.pipeline.set_state(gst::State::Null);
            }
        }

        impl Source for Pipeline {
            fn screen(&self) -> Option<super::super::Screen> {
                self.screen
            }

            fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
                if let Some(bus) = self.pipeline.bus()
                    && let Some(msg) =
                        bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
                {
                    match msg.view() {
                        gst::MessageView::Error(e) => bail!("the capture failed: {}", e.error()),
                        _ => bail!("the shared window or monitor is gone"),
                    }
                }
                let nanos = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX);
                let Some(sample) = self
                    .sink
                    .try_pull_sample(gst::ClockTime::from_nseconds(nanos))
                else {
                    return Ok(None);
                };
                let caps = sample.caps().context("a picture without caps")?;
                let info = gstreamer_video::VideoInfo::from_caps(caps)?;
                let (w, h) = (info.width(), info.height());
                let buffer = sample.buffer().context("a sample without a picture")?;
                let map = buffer.map_readable()?;
                let stride = usize::try_from(*info.stride().first().unwrap_or(&0))?;
                let row = usize::try_from(w)? * 4;
                let rows = usize::try_from(h)?;
                // Packed as the encoder takes it, whatever the stride.
                let mut bgrx = Vec::with_capacity(row * rows);
                for r in 0..rows {
                    let start = r * stride;
                    let line = map
                        .get(start..start + row)
                        .ok_or_else(|| anyhow!("a picture shorter than its size"))?;
                    bgrx.extend_from_slice(line);
                }
                Ok(Some((bgrx, (w, h))))
            }
        }

        fn launch(
            description: &str,
            portal: Option<Portal>,
            screen: Option<super::super::Screen>,
        ) -> Result<Box<dyn Source>> {
            gst::init()?;
            let pipeline = gst::parse::launch(description)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow!("not a pipeline"))?;
            let sink = pipeline
                .by_name("sink")
                .context("no sink")?
                .downcast::<gst_app::AppSink>()
                .map_err(|_| anyhow!("not an appsink"))?;
            pipeline.set_state(gst::State::Playing)?;
            Ok(Box::new(Pipeline {
                pipeline,
                sink,
                screen,
                _portal: portal,
            }))
        }

        const TAIL: &str = "videoconvert ! video/x-raw,format=BGRx \
             ! appsink name=sink max-buffers=2 drop=true sync=false";

        /// The ScreenCast portal's picker, then its PipeWire stream;
        /// `REMOTESYNC_SHARE_TEST=1`: a test picture instead, without the
        /// picker.
        pub fn pick() -> Result<Box<dyn Source>> {
            if std::env::var_os("REMOTESYNC_SHARE_TEST").is_some() {
                return launch(
                    &format!(
                        "videotestsrc is-live=true pattern=ball \
                         ! video/x-raw,width=1280,height=720,framerate=30/1 ! {TAIL}"
                    ),
                    None,
                    None,
                );
            }
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let (proxy, session, node, fd, screen) = rt
                .block_on(async {
                    let proxy = Screencast::new().await?;
                    let session = proxy.create_session(Default::default()).await?;
                    proxy
                        .select_sources(
                            &session,
                            SelectSourcesOptions::default()
                                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                                .set_cursor_mode(CursorMode::EMBEDDED)
                                .set_multiple(false)
                                .set_persist_mode(PersistMode::DoNot),
                        )
                        .await?
                        .response()?;
                    let streams = proxy
                        .start(&session, None, Default::default())
                        .await?
                        .response()?;
                    let first = streams
                        .streams()
                        .first()
                        .ok_or_else(|| anyhow!("nothing was picked"))?;
                    let node = first.pipe_wire_node_id();
                    // A monitor, where the compositor puts it (a window has no
                    // place to control).
                    let screen = match (first.source_type(), first.size()) {
                        (Some(t), Some((w, h))) if t == SourceType::MONITOR => {
                            Some(super::super::Screen {
                                origin: first.position(),
                                size: (
                                    u32::try_from(w).unwrap_or(0),
                                    u32::try_from(h).unwrap_or(0),
                                ),
                            })
                        }
                        _ => None,
                    };
                    let fd = proxy
                        .open_pipe_wire_remote(&session, Default::default())
                        .await?;
                    anyhow::Ok((proxy, session, node, fd, screen))
                })
                .map_err(|e| {
                    if format!("{e:#}").contains("Cancelled") {
                        anyhow!("Sharing was cancelled")
                    } else {
                        e.context("the screen-sharing portal")
                    }
                })?;
            let description = format!(
                "pipewiresrc fd={} path={node} do-timestamp=true keepalive-time=1000 ! {TAIL}",
                fd.as_raw_fd()
            );
            launch(
                &description,
                Some(Portal {
                    _fd: fd,
                    _session: session,
                    _proxy: proxy,
                    _rt: rt,
                }),
                screen,
            )
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[cfg(test)]
mod tests {
    use super::*;

    /// The shared screen is the display at its origin, else the only one
    /// of its size, else the only display; two alike without an origin are
    /// not guessed between.
    #[test]
    fn the_shared_screen_is_found_among_the_displays() {
        let d = |x, y, w, h| remotesync_input::Bounds {
            x,
            y,
            width: w,
            height: h,
        };
        let two = [d(0, 0, 1920, 1080), d(1920, 0, 2560, 1440)];
        let at = |origin, size| Screen { origin, size };
        let found = |displays: &[remotesync_input::Bounds], s| {
            resolve(displays, &s).map(|r| (r.x, r.width))
        };
        assert_eq!(found(&two, at(Some((1920, 0)), (1, 1))), Some((1920, 2560)));
        assert_eq!(found(&two, at(None, (1920, 1080))), Some((0, 1920)));
        assert_eq!(
            found(&[d(0, 0, 1440, 900)], at(None, (2880, 1800))),
            Some((0, 1440))
        );
        let alike = [d(0, 0, 1920, 1080), d(1920, 0, 1920, 1080)];
        assert_eq!(found(&alike, at(None, (1920, 1080))), None);
    }

    /// Large pictures fit within the limit, in even sizes, keeping their
    /// shape; small ones are kept.
    #[test]
    fn pictures_fit_the_limit() {
        assert_eq!(sent_size((3840, 2160)), (1920, 1080));
        assert_eq!(sent_size((2560, 1600)), (1728, 1080));
        assert_eq!(sent_size((801, 601)), (800, 600));
        assert_eq!(sent_size((0, 0)), (2, 2));
    }
}
