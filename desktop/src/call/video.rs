//! Video during a call (the monorepo's docs/proposals/remotesync/calls.md):
//! each side's camera, encoded as H.264, on a stream of its own to the
//! other device, on [`SERVICE`].
//!
//! The sender opens the stream once its camera gives pictures; the other
//! device accepts it only during a call with that device, and parks it for
//! the program that holds the call, which takes it and answers
//! [`ToSender::Ready`]. The sender then sends [`ToReceiver::Frame`]s (Annex
//! B access units, the parameter sets before each keyframe) until its
//! camera is turned off ([`ToReceiver::End`]) or the call ends. The
//! receiver asks for a keyframe when it starts or loses its decoder
//! ([`ToSender::Keyframe`]), and acknowledges the frames, from which the
//! sender learns what the connection carries ([`Pacer`]). Older devices answer that the service is
//! unknown: they show no video, and the call goes on.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use remotesync_core::config::Calls;
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link, LinkReader};
use remotesync_core::service::{Flow, ServiceConn, Who};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::pace::{Pacer, Pass};
use crate::remote::wire::{frame, read, read_older};

/// The video service.
pub const SERVICE: &str = "remotesync.video/1";

/// What parked video streams are called (see `relay::offer`).
const KIND: &str = "video";

/// How long a sender waits for the other side to take its stream.
const WAIT_FOR_RECEIVER: Duration = Duration::from_secs(20);

/// The picture's largest size, its frame rate, and its bitrate (direct, and
/// through the relay, which other devices share).
const MAX_SIZE: (u32, u32) = super::camera::LARGEST;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FPS: u32 = 30;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const KBPS: u32 = 1_200;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const RELAY_KBPS: u32 = 500;
/// The bitrate is not lowered below this for a slow connection.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FLOOR_KBPS: u32 = 200;

/// From the receiver to the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToSender {
    /// The stream was taken: frames may come. `acks`: this side
    /// acknowledges frames to a sender that says [`ToReceiver::TakesAcks`]
    /// (added later: absent, it reads as false, and an older sender ignores
    /// it).
    Ready {
        acks: bool,
    },
    /// The next frame should be a keyframe.
    Keyframe,
    End,
    /// The frame captured at these `micros`, and each one before it,
    /// arrived. Sent only after [`ToReceiver::TakesAcks`].
    Received(u64),
}

/// From the sender to the receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToReceiver {
    /// One encoded frame. `micros`: when it was captured, from the
    /// stream's start.
    Frame {
        micros: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    /// The camera was turned off.
    End,
    /// The sender takes [`ToSender::Received`], and follows how the receiver
    /// keeps up. Sent only to a receiver that offered it in its Ready.
    TakesAcks,
}

/// One frame for the call's window: this side's own (its preview) or the
/// other side's.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub own: bool,
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Where a call's frames go (its window, when open).
pub type Sink = Arc<dyn Fn(VideoFrame) + Send + Sync>;

/// Takes video streams on `node`: from the other device of a call only,
/// parked for the program that holds the call.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = offered(ui, conn).await {
                log::info!("video: from {peer}: {e:#}");
            }
        }
    });
}

/// One incoming video stream: parked until the call's program takes it,
/// the sender gives up, or [`WAIT_FOR_RECEIVER`].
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
    log::info!("video: {peer_name} sends video ({id})");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingVideo {
            id,
            from: peer_name.clone(),
        });
    }
    let mut byte = [0u8; 1];
    let claim = tokio::select! {
        claim = claims.recv() => claim,
        // The sender sends nothing before the receiver is ready: this is
        // its end.
        _ = stream.read(&mut byte) => None,
        _ = tokio::time::sleep(WAIT_FOR_RECEIVER) => None,
    };
    relay::withdraw(id);
    match claim {
        Some(c) => {
            let _ = c.send(stream);
        }
        None => log::info!("video: {peer_name}'s video was not taken"),
    }
    Ok(())
}

/// This side's camera, sent while it runs.
pub struct Sending {
    stop: Arc<AtomicBool>,
    /// Asks the encoder for a keyframe (the preview's decoder starting).
    keyframe: Arc<AtomicBool>,
}

impl Sending {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The next frame is a keyframe.
    pub fn keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }
}

/// Starts sending this side's camera to `peer` (a device's name or ID), on
/// a thread of its own; its frames also go to `sink` (the preview).
/// `ended` is told why it ended (empty when this side stopped it).
pub fn start(
    home: &Path,
    peer: &str,
    sink: Sink,
    ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sending> {
    run(home, Some(peer.to_string()), sink, ended)
}

/// Shows this side's camera to `sink` alone, for its test under Settings →
/// Calls: opened and encoded as in a call, and sent nowhere.
pub fn test(home: &Path, sink: Sink, ended: Box<dyn FnOnce(String) + Send>) -> Result<Sending> {
    run(home, None, sink, ended)
}

fn run(
    home: &Path,
    peer: Option<String>,
    sink: Sink,
    ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sending> {
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(false));
    let (home, halt, key) = (home.to_path_buf(), stop.clone(), keyframe.clone());
    std::thread::Builder::new()
        .name("call-video".into())
        .spawn(move || {
            let why = match send(&home, peer.as_deref(), &halt, &key, &sink) {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            ended(why);
        })?;
    Ok(Sending { stop, keyframe })
}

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

/// The camera to `sink`, and to `peer` (none: the camera's test).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn send(
    home: &Path,
    peer: Option<&str>,
    stop: &Arc<AtomicBool>,
    keyframe: &Arc<AtomicBool>,
    sink: &Sink,
) -> Result<()> {
    use crate::remote::encode::Encoder;

    let chosen = || Calls::read(home).map(|c| c.camera.map(|d| d.id));
    let mut wanted = chosen().flatten();
    let mut camera = super::camera::open(wanted.as_deref())?;
    let (mut looked, mut opened) = (Instant::now(), Instant::now());
    // The first picture, before the stream: the camera works.
    let (first, size) = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some(p) = camera.next(Duration::from_millis(200))? {
            break p;
        }
    };
    log::info!("video: the camera gives {}x{}", size.0, size.1);
    // The preview runs while the other side is reached.
    let link: Arc<Mutex<Option<Arc<Link>>>> = Arc::new(Mutex::new(None));
    let limit = |link: &Link| if link.relayed() { RELAY_KBPS } else { KBPS };
    let pacer = Arc::new(Mutex::new(Pacer::new("video", KBPS, FLOOR_KBPS)));
    fn locked(p: &Mutex<Pacer>) -> std::sync::MutexGuard<'_, Pacer> {
        p.lock().unwrap_or_else(|e| e.into_inner())
    }
    let start_encoder =
        |input: (u32, u32),
         kbps: u32|
         -> Result<(Arc<Encoder>, Arc<AtomicBool>, std::thread::JoinHandle<()>)> {
            let encoder = Arc::new(Encoder::start(input, sent_size(input), FPS, kbps)?);
            let halt = Arc::new(AtomicBool::new(false));
            locked(&pacer).restarted();
            let (pacer, key) = (pacer.clone(), keyframe.clone());
            let (enc, own, all, to, sink) = (
                encoder.clone(),
                halt.clone(),
                stop.clone(),
                link.clone(),
                sink.clone(),
            );
            let thread = std::thread::Builder::new()
                .name("call-video-send".into())
                .spawn(move || {
                    // Drained until finished (see the share's `Encoding`).
                    while !own.load(Ordering::Relaxed) {
                        match enc.next(Duration::from_millis(100)) {
                            Ok(Some(f)) => {
                                sink(VideoFrame {
                                    own: true,
                                    micros: f.micros,
                                    keyframe: f.keyframe,
                                    data: f.data.clone(),
                                });
                                let link = to.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                if let Some(link) = link
                                    && !all.load(Ordering::Relaxed)
                                {
                                    let pass = {
                                        let (mut pacer, now) = (locked(&pacer), Instant::now());
                                        let pass = pacer.pass(f.keyframe, now);
                                        if pass == Pass::Send {
                                            pacer.sent(f.micros, f.data.len(), now);
                                        }
                                        pass
                                    };
                                    let sent = match pass {
                                        Pass::Send => frame(&ToReceiver::Frame {
                                            micros: f.micros,
                                            keyframe: f.keyframe,
                                            data: f.data,
                                        })
                                        .and_then(|bytes| Ok(link.send(&bytes)?)),
                                        Pass::Drop => Ok(()),
                                        Pass::DropAndAsk => {
                                            key.store(true, Ordering::Relaxed);
                                            Ok(())
                                        }
                                    };
                                    if let Err(e) = sent {
                                        log::info!("video: {e:#}");
                                        all.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                log::info!("video: the encoder: {e:#}");
                                all.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                })?;
            Ok((encoder, halt, thread))
        };
    let mut kbps = KBPS;
    let (mut encoder, mut halt, mut thread) = start_encoder(size, kbps)?;
    let mut input = size;
    encoder.push(first)?;
    // The stream, on a thread of its own (opening it may take a while).
    let (opened_tx, opened_rx) =
        std::sync::mpsc::channel::<Result<(Arc<Link>, LinkReader, bool)>>();
    if let Some(peer) = peer {
        let (home, peer) = (home.to_path_buf(), peer.to_string());
        std::thread::Builder::new()
            .name("call-video-open".into())
            .spawn(move || {
                let _ = opened_tx.send(open(&home, &peer));
            })?;
    }
    let mut reached = false;
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        if !reached {
            match opened_rx.try_recv() {
                Ok(Ok((l, mut reader, acks))) => {
                    reached = true;
                    kbps = locked(&pacer).kbps(limit(&l), Instant::now());
                    log::info!("video: sending at {kbps} kbit/s");
                    if let Err(e) = encoder.set_kbps(kbps) {
                        log::info!("video: the bitrate: {e:#}");
                    }
                    if acks {
                        if let Err(e) =
                            frame(&ToReceiver::TakesAcks).and_then(|bytes| Ok(l.send(&bytes)?))
                        {
                            break Err(e);
                        }
                        locked(&pacer).acknowledged();
                    }
                    // The receiver's requests, until it ends.
                    let (all, key) = (stop.clone(), keyframe.clone());
                    let pacer = pacer.clone();
                    std::thread::Builder::new()
                        .name("call-video-read".into())
                        .spawn(move || {
                            while let Ok(msg) = read::<ToSender>(&mut reader) {
                                match msg {
                                    ToSender::Keyframe => key.store(true, Ordering::Relaxed),
                                    ToSender::End => break,
                                    ToSender::Received(micros) => {
                                        locked(&pacer).received(micros, Instant::now());
                                    }
                                    ToSender::Ready { .. } => {}
                                }
                            }
                            all.store(true, Ordering::Relaxed);
                        })?;
                    keyframe.store(true, Ordering::Relaxed);
                    *link.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
                }
                Ok(Err(e)) => break Err(e),
                Err(_) => {}
            }
        }
        if let Some(l) = link.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let now = locked(&pacer).kbps(limit(&l), Instant::now());
            if now != kbps {
                kbps = now;
                log::info!("video: at {kbps} kbit/s");
                if let Err(e) = encoder.set_kbps(kbps) {
                    log::info!("video: the bitrate: {e:#}");
                }
            }
        }
        if keyframe.swap(false, Ordering::Relaxed) {
            encoder.keyframe();
        }
        // Another camera was chosen, or this one failed (unplugged, say):
        // the one chosen if it is there, else the default. One that fails
        // right after it was opened ends the video.
        let mut next = camera.next(Duration::from_millis(200));
        let mut other = next.is_err() && opened.elapsed() > Duration::from_secs(5);
        if looked.elapsed() > Duration::from_millis(500) {
            looked = Instant::now();
            if let Some(now) = chosen()
                && now != wanted
            {
                wanted = now;
                other = true;
            }
        }
        if other {
            log::info!("video: opening the camera again");
            // The old one first: a camera opens once only.
            drop(camera);
            camera = match super::camera::open(wanted.as_deref()) {
                Ok(c) => c,
                Err(e) => break Err(e),
            };
            opened = Instant::now();
            next = Ok(None);
        }
        let next = match next {
            Ok(n) => n,
            Err(e) => break Err(e),
        };
        let Some((picture, size)) = next else {
            continue;
        };
        if size != input {
            halt.store(true, Ordering::Relaxed);
            let _ = thread.join();
            (encoder, halt, thread) = start_encoder(size, kbps)?;
            input = size;
        }
        if let Err(e) = encoder.push(picture) {
            break Err(e);
        }
    };
    halt.store(true, Ordering::Relaxed);
    let _ = thread.join();
    let link = link.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(l) = link {
        if let Ok(bytes) = frame(&ToReceiver::End) {
            let _ = l.send(&bytes);
        }
        l.close();
    }
    log::info!(
        "video: sending ended ({})",
        match &result {
            Ok(()) => "stopped".to_string(),
            Err(e) => format!("{e:#}"),
        }
    );
    result
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn send(
    _home: &Path,
    _peer: Option<&str>,
    _stop: &Arc<AtomicBool>,
    _keyframe: &Arc<AtomicBool>,
    _sink: &Sink,
) -> Result<()> {
    bail!("Video calls are not supported on this system")
}

/// The stream to `peer`, once the other side took it, its reader, and
/// whether the other side acknowledges frames.
fn open(home: &Path, peer: &str) -> Result<(Arc<Link>, LinkReader, bool)> {
    let link = Arc::new(Link::open(home, peer, SERVICE).map_err(|e| {
        if format!("{e:#}").contains("No service") {
            anyhow!("The other device requires a newer RemoteSync to show video")
        } else {
            e
        }
    })?);
    // Its Ready, or the end (nobody took it).
    let mut reader = link.reader();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("call-video-ready".into())
        .spawn(move || {
            let _ = tx.send(read_older::<ToSender>(&mut reader).map(|m| (m, reader)));
        })?;
    match rx.recv_timeout(WAIT_FOR_RECEIVER + Duration::from_secs(5)) {
        Ok(Ok((ToSender::Ready { acks }, reader))) => Ok((link, reader, acks)),
        _ => {
            link.close();
            bail!("The other device does not show video")
        }
    }
}

/// The other side's video, taken while it runs.
pub struct Receiving {
    link: Arc<Link>,
}

impl Receiving {
    /// Asks the sender for a keyframe (the window's decoder starting).
    pub fn keyframe(&self) {
        if let Ok(bytes) = frame(&ToSender::Keyframe) {
            let _ = self.link.send(&bytes);
        }
    }

    pub fn stop(&self) {
        if let Ok(bytes) = frame(&ToSender::End) {
            let _ = self.link.send(&bytes);
        }
        self.link.close();
    }
}

/// Takes the parked video stream `id`, and hands its frames to `sink`, on a
/// thread of its own, until it ends; `ended` is told then.
pub fn receive(
    home: &Path,
    id: u64,
    sink: Sink,
    ended: Box<dyn FnOnce() + Send>,
) -> Result<Receiving> {
    let link = Arc::new(Link::take(home, id).context("the video")?);
    link.send(&frame(&ToSender::Ready { acks: true })?)?;
    let mut reader = link.reader();
    let back = link.clone();
    std::thread::Builder::new()
        .name("call-video-receive".into())
        .spawn(move || {
            let mut acks = false;
            while let Ok(msg) = read::<ToReceiver>(&mut reader) {
                match msg {
                    ToReceiver::Frame {
                        micros,
                        keyframe,
                        data,
                    } => {
                        sink(VideoFrame {
                            own: false,
                            micros,
                            keyframe,
                            data,
                        });
                        if acks && let Ok(bytes) = frame(&ToSender::Received(micros)) {
                            let _ = back.send(&bytes);
                        }
                    }
                    ToReceiver::TakesAcks => acks = true,
                    ToReceiver::End => break,
                }
            }
            ended();
        })?;
    Ok(Receiving { link })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        for m in [
            ToSender::Ready { acks: true },
            ToSender::Keyframe,
            ToSender::End,
            ToSender::Received(33_333),
        ] {
            let back: ToSender = read(&mut frame(&m).unwrap().as_slice()).unwrap();
            assert_eq!(back, m);
        }
        let f = ToReceiver::Frame {
            micros: 33_333,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67],
        };
        let back: ToReceiver = read(&mut frame(&f).unwrap().as_slice()).unwrap();
        assert_eq!(back, f);
    }

    /// Calls between versions from before and after acknowledgements.
    #[test]
    fn a_ready_with_and_without_acknowledgements_is_understood() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Before {
            Ready,
            Keyframe,
            End,
        }
        let old = frame(&Before::Ready).unwrap();
        let read_old: ToSender = read_older(&mut old.as_slice()).unwrap();
        assert_eq!(read_old, ToSender::Ready { acks: false });
        let new = frame(&ToSender::Ready { acks: true }).unwrap();
        let by_old: Before = read(&mut new.as_slice()).unwrap();
        assert_eq!(by_old, Before::Ready);
    }

    /// The test camera's pictures, encoded as a call sends them, written to
    /// `$REMOTESYNC_VIDEO_RECORD` (each frame: a keyframe byte, a 4-byte
    /// big-endian length, the frame), to check a decoder with.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    #[ignore = "needs the system's encoder; writes a file"]
    fn record_encoded_camera_frames() {
        use std::io::Write;
        let path = std::env::var("REMOTESYNC_VIDEO_RECORD").unwrap();
        // SAFETY: set before any thread reads it.
        unsafe { std::env::set_var("REMOTESYNC_CAMERA_TEST", "1") };
        let mut camera = crate::call::camera::open(None).unwrap();
        let (first, size) = loop {
            if let Some(p) = camera.next(Duration::from_millis(500)).unwrap() {
                break p;
            }
        };
        let encoder =
            crate::remote::encode::Encoder::start(size, sent_size(size), FPS, KBPS).unwrap();
        encoder.push(first).unwrap();
        let mut out = std::fs::File::create(path).unwrap();
        let mut frames = 0;
        while frames < 60 {
            if let Some((p, _)) = camera.next(Duration::from_millis(100)).unwrap() {
                encoder.push(p).unwrap();
            }
            while let Some(f) = encoder.next(Duration::from_millis(5)).unwrap() {
                out.write_all(&[u8::from(f.keyframe)]).unwrap();
                out.write_all(&(f.data.len() as u32).to_be_bytes()).unwrap();
                out.write_all(&f.data).unwrap();
                frames += 1;
            }
        }
    }

    /// The camera's test shows the camera's pictures from a keyframe on, needs
    /// no other device, and ends when it is stopped.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs the system's encoder"]
    fn the_cameras_test_needs_no_other_device() {
        // SAFETY: set before any thread reads it.
        unsafe { std::env::set_var("REMOTESYNC_CAMERA_TEST", "1") };
        let home = tempfile::tempdir().unwrap();
        let (tx, frames) = std::sync::mpsc::channel();
        let (over, ended) = std::sync::mpsc::channel();
        let test = super::test(
            home.path(),
            Arc::new(move |f: VideoFrame| {
                let _ = tx.send(f);
            }),
            Box::new(move |why| {
                let _ = over.send(why);
            }),
        )
        .unwrap();
        let wait = Duration::from_secs(20);
        let first = frames.recv_timeout(wait).unwrap();
        assert!(first.own && first.keyframe);
        for _ in 0..20 {
            assert!(frames.recv_timeout(wait).unwrap().own);
        }
        test.stop();
        assert_eq!(ended.recv_timeout(wait).unwrap(), "");
    }

    #[test]
    fn a_camera_picture_is_sent_within_the_largest_size() {
        assert_eq!(sent_size((1920, 1080)), (1280, 720));
        assert_eq!(sent_size((640, 480)), (640, 480));
        assert_eq!(sent_size((1920, 1440)), (960, 720));
    }
}
