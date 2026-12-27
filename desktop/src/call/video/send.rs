//! This side's camera, encoded and sent as the other side keeps up.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use remotesync_core::config::Calls;
use remotesync_core::service::relay::{Link, LinkReader};

use super::{SERVICE, Sink, ToReceiver, ToSender, VideoFrame, WAIT_FOR_RECEIVER};
use crate::call::camera;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::encode::Encoder;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::pace::{Pacer, Pass};
use crate::remote::wire::{frame, read, read_older};

/// The picture's largest size, its frame rate, and its bitrate (direct, and
/// through the relay, which other devices share).
const MAX_SIZE: (u32, u32) = camera::LARGEST;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FPS: u32 = 30;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const KBPS: u32 = 1_200;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const RELAY_KBPS: u32 = 500;
/// The bitrate is not lowered below this for a slow connection.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FLOOR_KBPS: u32 = 200;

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
    let mut camera = Chosen::open(home)?;
    // The first picture, before the stream: the camera works.
    let (first, size) = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some(p) = camera.next()? {
            break p;
        }
    };
    log::info!("video: the camera gives {}x{}", size.0, size.1);
    let out = Out {
        link: Arc::new(Mutex::new(None)),
        pacer: Arc::new(Mutex::new(Pacer::new("video", KBPS, FLOOR_KBPS))),
        stop: stop.clone(),
        keyframe: keyframe.clone(),
        sink: sink.clone(),
    };
    let result = encoded(&out, &mut camera, (first, size), home, peer);
    // However it ended, the receiver is told.
    let link = out.link.lock().unwrap_or_else(|e| e.into_inner()).take();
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

/// The camera's pictures, from `first` on, encoded and sent until stopped or
/// a failure. The encoder and its thread have ended when this returns.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn encoded(
    out: &Out,
    camera: &mut Chosen,
    (first, size): camera::Shot,
    home: &Path,
    peer: Option<&str>,
) -> Result<()> {
    let mut encoding = Encoding::start(out, size, KBPS)?;
    encoding.encoder.push(first)?;
    // The stream, on a thread of its own (opening it may take a while).
    let (opened_tx, opened_rx) = std::sync::mpsc::channel::<Result<Opened>>();
    if let Some(peer) = peer {
        let (home, peer) = (home.to_path_buf(), peer.to_string());
        std::thread::Builder::new()
            .name("call-video-open".into())
            .spawn(move || {
                let _ = opened_tx.send(open(&home, &peer));
            })?;
    }
    pictures(out, camera, &mut encoding, &opened_rx)
}

/// The camera's pictures to the encoder, until stopped or a failure.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn pictures(
    out: &Out,
    camera: &mut Chosen,
    encoding: &mut Encoding,
    opened: &Receiver<Result<Opened>>,
) -> Result<()> {
    let mut reached = false;
    loop {
        if out.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !reached {
            match opened.try_recv() {
                Ok(Ok(stream)) => {
                    reached = true;
                    let link = stream.0.clone();
                    if let Err(e) = connected(out, encoding, stream) {
                        // (Not in `out` yet: closed here.)
                        link.close();
                        return Err(e);
                    }
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => {}
            }
        }
        if let Some(l) = out.link() {
            let now = out.kbps(&l);
            if now != encoding.kbps {
                log::info!("video: at {now} kbit/s");
                encoding.set_kbps(now);
            }
        }
        if out.keyframe.swap(false, Ordering::Relaxed) {
            encoding.encoder.keyframe();
        }
        let Some((picture, size)) = camera.next_or_other()? else {
            continue;
        };
        if size != encoding.input {
            encoding.finish();
            // (The one before goes once this one has started.)
            *encoding = Encoding::start(out, size, encoding.kbps)?;
        }
        encoding.encoder.push(picture)?;
    }
}

/// The other side took the stream: frames go there from now on, and its
/// requests are read.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn connected(out: &Out, encoding: &mut Encoding, (l, mut reader, acks): Opened) -> Result<()> {
    let kbps = out.kbps(&l);
    log::info!("video: sending at {kbps} kbit/s");
    encoding.set_kbps(kbps);
    if acks {
        l.send(&frame(&ToReceiver::TakesAcks)?)?;
        out.pacer().acknowledged();
    }
    // The receiver's requests, until it ends.
    let (all, key) = (out.stop.clone(), out.keyframe.clone());
    let pacer = out.pacer.clone();
    std::thread::Builder::new()
        .name("call-video-read".into())
        .spawn(move || {
            while let Ok(msg) = read::<ToSender>(&mut reader) {
                match msg {
                    ToSender::Keyframe => key.store(true, Ordering::Relaxed),
                    ToSender::End => break,
                    ToSender::Received(micros) => {
                        let mut pacer = pacer.lock().unwrap_or_else(|e| e.into_inner());
                        pacer.received(micros, Instant::now());
                    }
                    ToSender::Ready { .. } => {}
                }
            }
            all.store(true, Ordering::Relaxed);
        })?;
    out.keyframe.store(true, Ordering::Relaxed);
    *out.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
    Ok(())
}

/// The camera chosen under Settings → Calls, else the default.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct Chosen<'a> {
    home: &'a Path,
    wanted: Option<String>,
    /// (None only while another is opened.)
    camera: Option<camera::Camera>,
    /// When the choice was last looked at, and the camera opened.
    looked: Instant,
    opened: Instant,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Chosen<'_> {
    fn open(home: &Path) -> Result<Chosen<'_>> {
        let wanted = Self::chosen(home).flatten();
        let camera = camera::open(wanted.as_deref())?;
        let (looked, opened) = (Instant::now(), Instant::now());
        Ok(Chosen {
            home,
            wanted,
            camera: Some(camera),
            looked,
            opened,
        })
    }

    fn chosen(home: &Path) -> Option<Option<String>> {
        Calls::read(home).map(|c| c.camera.map(|d| d.id))
    }

    fn next(&mut self) -> Result<Option<camera::Shot>> {
        let camera = self.camera.as_mut().context("no camera is open")?;
        camera.next(Duration::from_millis(200))
    }

    /// The next picture. Another camera was chosen, or this one failed
    /// (unplugged, say): the one chosen if it is there, else the default.
    /// One that fails right after it was opened ends the video.
    fn next_or_other(&mut self) -> Result<Option<camera::Shot>> {
        let next = self.next();
        let mut other = next.is_err() && self.opened.elapsed() > Duration::from_secs(5);
        if self.looked.elapsed() > Duration::from_millis(500) {
            self.looked = Instant::now();
            if let Some(now) = Self::chosen(self.home)
                && now != self.wanted
            {
                self.wanted = now;
                other = true;
            }
        }
        if !other {
            return next;
        }
        log::info!("video: opening the camera again");
        // The old one first: a camera opens once only.
        self.camera = None;
        self.camera = Some(camera::open(self.wanted.as_deref())?);
        self.opened = Instant::now();
        Ok(None)
    }
}

/// The stream to the other side, its reader, and whether the other side
/// acknowledges frames.
type Opened = (Arc<Link>, LinkReader, bool);

/// Where the frames go, and what the video's threads share.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[derive(Clone)]
struct Out {
    /// None until the other side is reached (the preview runs meanwhile).
    link: Arc<Mutex<Option<Arc<Link>>>>,
    pacer: Arc<Mutex<Pacer>>,
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    sink: Sink,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Out {
    fn pacer(&self) -> MutexGuard<'_, Pacer> {
        self.pacer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The bitrate for `link` now.
    fn kbps(&self, link: &Link) -> u32 {
        let limit = |link: &Link| if link.relayed() { RELAY_KBPS } else { KBPS };
        self.pacer().kbps(limit(link), Instant::now())
    }

    /// A frame to the sink, and to the other side as it keeps up.
    fn frame(&self, f: crate::remote::encode::Encoded) {
        (self.sink)(VideoFrame {
            own: true,
            micros: f.micros,
            keyframe: f.keyframe,
            data: f.data.clone(),
        });
        let link = self.link();
        if let Some(link) = link
            && !self.stop.load(Ordering::Relaxed)
        {
            let pass = {
                let (mut pacer, now) = (self.pacer(), Instant::now());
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
                    self.keyframe.store(true, Ordering::Relaxed);
                    Ok(())
                }
            };
            if let Err(e) = sent {
                log::info!("video: {e:#}");
                self.stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// An encoder and the thread that sends its frames, until finished.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct Encoding {
    encoder: Arc<Encoder>,
    input: (u32, u32),
    kbps: u32,
    halt: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Encoding {
    fn start(out: &Out, input: (u32, u32), kbps: u32) -> Result<Encoding> {
        let encoder = Arc::new(Encoder::start(input, sent_size(input), FPS, kbps)?);
        let halt = Arc::new(AtomicBool::new(false));
        out.pacer().restarted();
        let (enc, own, out) = (encoder.clone(), halt.clone(), out.clone());
        let thread = std::thread::Builder::new()
            .name("call-video-send".into())
            .spawn(move || {
                // Drained until finished (see the share's `Encoding`).
                while !own.load(Ordering::Relaxed) {
                    match enc.next(Duration::from_millis(100)) {
                        Ok(Some(f)) => out.frame(f),
                        Ok(None) => {}
                        Err(e) => {
                            log::info!("video: the encoder: {e:#}");
                            out.stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })?;
        Ok(Encoding {
            encoder,
            input,
            kbps,
            halt,
            thread: Some(thread),
        })
    }

    fn set_kbps(&mut self, kbps: u32) {
        self.kbps = kbps;
        if let Err(e) = self.encoder.set_kbps(kbps) {
            log::info!("video: the bitrate: {e:#}");
        }
    }

    /// Stops its thread, and waits for it.
    fn finish(&mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// However the video ends, its thread ends with it: nothing else stops it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Drop for Encoding {
    fn drop(&mut self) {
        self.finish();
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A video that ends without finishing its encoder (an error on the way)
    /// leaves no thread behind.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs the system's encoder"]
    fn an_encoder_let_go_ends_its_thread() {
        let out = Out {
            link: Arc::default(),
            pacer: Arc::new(Mutex::new(Pacer::new("video", KBPS, FLOOR_KBPS))),
            stop: Arc::default(),
            keyframe: Arc::default(),
            sink: Arc::new(|_| {}),
        };
        let encoding = Encoding::start(&out, (640, 480), KBPS).unwrap();
        let halt = encoding.halt.clone();
        assert_eq!(Arc::strong_count(&halt), 3);
        drop(encoding);
        assert_eq!(Arc::strong_count(&halt), 1);
    }

    #[test]
    fn a_camera_picture_is_sent_within_the_largest_size() {
        assert_eq!(sent_size((1920, 1080)), (1280, 720));
        assert_eq!(sent_size((640, 480)), (640, 480));
        assert_eq!(sent_size((1920, 1440)), (960, 720));
    }
}
