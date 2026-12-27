//! Capture and encoding, on threads of their own, and the short queue of
//! encoded frames from them to the session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use crate::remote::capture::Capture;
#[cfg(target_os = "linux")]
use crate::remote::capture_kms;
use crate::remote::encode::{Encoded, Encoder};
use crate::remote::timing::Dropped;
use crate::remote::{Handover, Rect, fit, wire};

/// Encoded frames waiting for the connection, at most: about 130 ms of them.
fn queue(fps: u32) -> usize {
    (fps as usize * 2 / 15).max(4)
}

/// A keyframe the viewer needs (frames were dropped, or it asks): asked of
/// the encoder until one is sent. An encoder may miss a request, and a
/// keyframe that comes while the queue is full is lost as well: without the
/// repeats, the picture would stand still.
#[derive(Default)]
struct Refresh {
    needed: bool,
    asked: Option<Instant>,
}

impl Refresh {
    /// Between two requests: longer than an encoder takes to answer one.
    const AGAIN: Duration = crate::remote::pace::ASK_AGAIN;

    fn need(&mut self) {
        self.needed = true;
    }

    /// One was sent.
    fn sent(&mut self) {
        *self = Refresh::default();
    }

    /// Whether to ask the encoder now; `room`: the queue would take it.
    fn ask(&mut self, room: bool, now: Instant) -> bool {
        let ask = self.needed
            && room
            && self
                .asked
                .is_none_or(|at| now.saturating_duration_since(at) >= Self::AGAIN);
        if ask {
            self.asked = Some(now);
        }
        ask
    }
}

/// The capture and encoding threads that run now, of every [`Pipeline`]. The
/// last of a pipeline's threads closes its encoder, some time after the
/// session has ended.
static RUNNING: Mutex<usize> = Mutex::new(0);
static STOPPED: Condvar = Condvar::new();

/// One of [`RUNNING`], until dropped.
struct Running;

impl Running {
    fn new() -> Running {
        *RUNNING.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut n = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        *n = n.saturating_sub(1);
        STOPPED.notify_all();
    }
}

/// `work` on a thread that counts as running until `work` has dropped
/// everything it was given (the encoder among it).
fn on_thread(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let running = Running::new();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _running = running;
            work();
        })?;
    Ok(())
}

/// Waits until every pipeline's threads have ended and their encoders are
/// closed: false if they have not within `limit`. A process that exits
/// before that may never end: NVIDIA's library, closing the encoder on one
/// thread and running its exit handler on another, waits for itself.
#[cfg(any(windows, target_os = "linux", test))]
pub(super) fn wait_stopped(limit: Duration) -> bool {
    let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    let (running, _) = STOPPED
        .wait_timeout_while(running, limit, |n| *n > 0)
        .unwrap_or_else(PoisonError::into_inner);
    *running == 0
}

/// Capture and encoding, on threads of their own, until stopped.
pub(super) struct Pipeline {
    stop: Arc<AtomicBool>,
    pub(super) encoder: Arc<Encoder>,
    pub(super) dropped: Arc<Dropped>,
    pub(super) rect: Rect,
    pub(super) size: (u32, u32),
    /// Which monitor, in `monitors`.
    pub(super) monitor: usize,
    pub(super) monitors: Vec<wire::Monitor>,
}

/// Whether the screen is captured through KMS: where there's no X display
/// to capture (a Wayland desktop or login screen, from the root helper), or
/// when `REMOTESYNC_CAPTURE=kms` says so.
#[cfg(target_os = "linux")]
pub(super) fn use_kms() -> bool {
    match std::env::var("REMOTESYNC_CAPTURE").as_deref() {
        Ok("kms") => true,
        Ok("x11") => false,
        _ => std::env::var_os("DISPLAY").is_none() && capture_kms::Capture::possible(),
    }
}

/// What the opened capture says: where the monitor is, the size of its
/// pictures, which one it is, and all of them.
type Opened = (Rect, (u32, u32), usize, Vec<wire::Monitor>);

impl Pipeline {
    /// Starts capture and encoding; `want_keyframe`, set by the session,
    /// asks the encoder for one. Where the encoder does not start at the
    /// frame rate asked for (too many pixels a second, say), at a lower one.
    pub(super) fn start(
        limits: (u32, u32, u32, u32),
        want_keyframe: Arc<AtomicBool>,
        monitor: Option<usize>,
    ) -> Result<(Pipeline, mpsc::Receiver<Encoded>)> {
        let (w, h, asked, kbps) = limits;
        for fps in [asked, 60] {
            if fps > asked || fps <= 30 {
                break;
            }
            match Self::start_at((w, h, fps, kbps), want_keyframe.clone(), monitor) {
                Ok(p) => return Ok(p),
                Err(e) => log::warn!("desktop: at {fps} frames a second: {e:#}"),
            }
        }
        Self::start_at((w, h, asked.min(30), kbps), want_keyframe, monitor)
    }

    fn start_at(
        limits: (u32, u32, u32, u32),
        want_keyframe: Arc<AtomicBool>,
        monitor: Option<usize>,
    ) -> Result<(Pipeline, mpsc::Receiver<Encoded>)> {
        #[cfg(target_os = "linux")]
        if use_kms() {
            return Self::start_kms(limits, want_keyframe, monitor);
        }
        let (max_width, max_height, fps, kbps) = limits;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(queue(fps));

        // Capture is opened on its thread (Windows' objects stay on the
        // thread that made them), which says the monitor's size, then gets
        // the encoder for it.
        let (opened, report) = std::sync::mpsc::channel::<Result<Opened>>();
        let (give, encoder_for) = std::sync::mpsc::channel::<Arc<Encoder>>();
        let halt = stop.clone();
        on_thread("desktop-capture", move || {
            let capture = match Capture::open(monitor, fps) {
                Ok(c) => {
                    let _ = opened.send(Ok((c.rect(), c.size(), c.monitor(), c.monitors())));
                    c
                }
                Err(e) => {
                    let _ = opened.send(Err(e));
                    return;
                }
            };
            let Ok(enc) = encoder_for.recv() else { return };
            let (rect, monitor) = (capture.rect(), capture.monitor());
            let mut done = push_pictures(capture, &enc, &halt, fps);
            while let Err(e) = &done
                && e.is::<Handover>()
            {
                done = hand_over(monitor, rect, &enc, &halt, fps);
            }
            if let Err(e) = done {
                log::warn!("desktop: capture: {e:#}");
            }
            halt.store(true, Ordering::Relaxed);
        })?;
        let (rect, input, monitor, monitors) = report.recv().context("capture stopped")??;
        let size = fit(input.0, input.1, max_width, max_height);
        let encoder = match Encoder::start(input, size, fps, kbps) {
            Ok(e) => Arc::new(e),
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        };
        let _ = give.send(encoder.clone());

        let dropped = run_encoder(encoder.clone(), stop.clone(), tx, want_keyframe)?;

        Ok((
            Pipeline {
                stop,
                encoder,
                dropped,
                rect,
                size,
                monitor,
                monitors,
            },
            rx,
        ))
    }

    /// KMS (Linux, where X11 can't capture): the GPU draws each picture,
    /// scaled, into the encoder (its own frames with VA-API).
    #[cfg(target_os = "linux")]
    fn start_kms(
        limits: (u32, u32, u32, u32),
        want_keyframe: Arc<AtomicBool>,
        monitor: Option<usize>,
    ) -> Result<(Pipeline, mpsc::Receiver<Encoded>)> {
        let (max_width, max_height, fps, kbps) = limits;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(queue(fps));
        let (opened, report) = std::sync::mpsc::channel::<Result<Opened>>();
        let (give, encoder_for) = std::sync::mpsc::channel::<Arc<Encoder>>();
        let halt = stop.clone();
        // The size it draws at, once the monitor's is known.
        let (sized, size_for) = std::sync::mpsc::channel::<(u32, u32)>();
        on_thread("desktop-capture", move || {
            let mut capture = match capture_kms::Capture::open(monitor) {
                Ok(c) => {
                    let _ = opened.send(Ok((c.rect(), c.size(), c.monitor(), c.monitors())));
                    c
                }
                Err(e) => {
                    let _ = opened.send(Err(e));
                    return;
                }
            };
            let Ok(out) = size_for.recv() else { return };
            capture.set_output(out);
            let Ok(enc) = encoder_for.recv() else { return };
            let every = Duration::from_secs(1) / fps;
            let mut next = Instant::now();
            // (A user's own desktop turns its display off as it is set to.)
            let mut lit = remotesync_input::login::KeepLit::new()
                .inspect_err(|e| log::info!("desktop: the display may turn off: {e:#}"))
                .ok();
            let done = loop {
                if halt.load(Ordering::Relaxed) {
                    break Ok(());
                }
                if let Some(Err(e)) = lit
                    .as_mut()
                    .map(|l| l.tick(|| !remotesync_core::loginscreen::user_session_active()))
                {
                    log::info!("desktop: the display may turn off: {e:#}");
                    lit = None;
                }
                if let Err(e) = capture.frame_into(&enc) {
                    break Err(e);
                }
                next += every;
                let now = Instant::now();
                match next.checked_duration_since(now) {
                    Some(wait) => std::thread::sleep(wait),
                    None => next = now,
                }
            };
            if let Err(e) = done {
                log::warn!("desktop: capture: {e:#}");
            }
            halt.store(true, Ordering::Relaxed);
        })?;
        let (rect, input, monitor, monitors) = report.recv().context("capture stopped")??;
        let size = fit(input.0, input.1, max_width, max_height);
        let _ = sized.send(size);
        // VA-API's own frames, else pictures read back for x264.
        let encoder = match Encoder::start_gpu(size, fps, kbps) {
            Ok(e) => Arc::new(e),
            Err(e) => {
                log::info!("desktop: no GPU encoding ({e:#}): pictures are read back");
                match Encoder::start(size, size, fps, kbps) {
                    Ok(e) => Arc::new(e),
                    Err(e) => {
                        stop.store(true, Ordering::Relaxed);
                        return Err(e);
                    }
                }
            }
        };
        let _ = give.send(encoder.clone());
        let dropped = run_encoder(encoder.clone(), stop.clone(), tx, want_keyframe)?;
        Ok((
            Pipeline {
                stop,
                encoder,
                dropped,
                rect,
                size,
                monitor,
                monitors,
            },
            rx,
        ))
    }

    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pictures from `capture` to the encoder, `fps` a second, until `halt` or
/// an error ([`Handover`] among them).
fn push_pictures(mut capture: Capture, enc: &Encoder, halt: &AtomicBool, fps: u32) -> Result<()> {
    let every = Duration::from_secs(1) / fps.max(1);
    let mut next = Instant::now();
    while !halt.load(Ordering::Relaxed) {
        enc.push(capture.grab()?)?;
        next += every;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Behind: skip what was missed rather than catch up.
            None => next = now,
        }
    }
    Ok(())
}

/// Goes on capturing after a [`Handover`], into the same encoder. On a new
/// thread: Windows doesn't move one that has windows to another desktop, and
/// Direct3D may have made some on the last one. While Windows switches,
/// capture may not open yet, so it is tried for five seconds.
fn hand_over(monitor: usize, rect: Rect, enc: &Encoder, halt: &AtomicBool, fps: u32) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        // None: it didn't open, and may yet.
        let attempt = || -> Option<Result<()>> {
            let capture = match Capture::open(Some(monitor), fps) {
                Ok(c) => c,
                Err(e) if Instant::now() < until => {
                    log::debug!("desktop: capture after a switch: {e:#}");
                    return None;
                }
                Err(e) => return Some(Err(e)),
            };
            let now = capture.rect();
            if now != rect {
                return Some(Err(anyhow::anyhow!(
                    "the monitor changed to {}×{}",
                    now.width,
                    now.height
                )));
            }
            Some(push_pictures(capture, enc, halt, fps))
        };
        let done = std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("desktop-capture".into())
                .spawn_scoped(s, attempt)?
                .join()
                .map_err(|_| anyhow::anyhow!("the capture thread failed"))
        })?;
        if let Some(done) = done {
            return done;
        }
        if halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The encoder's frames to the session, on a thread of its own, until
/// `stop`: keyframes when asked or when the queue falls behind, frames
/// dropped until the next keyframe once it's full.
fn run_encoder(
    encoder: Arc<Encoder>,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<Encoded>,
    want_keyframe: Arc<AtomicBool>,
) -> Result<Arc<Dropped>> {
    let (enc, halt) = (encoder, stop);
    let dropped = Arc::new(Dropped::default());
    let lost = dropped.clone();
    on_thread("desktop-encode", move || {
        let mut dropping = false;
        let mut refresh = Refresh::default();
        while !halt.load(Ordering::Relaxed) {
            if want_keyframe.swap(false, Ordering::Relaxed) {
                refresh.need();
            }
            // Half the queue: what waits is nearly out.
            if refresh.ask(tx.capacity() >= tx.max_capacity() / 2, Instant::now()) {
                enc.keyframe();
            }
            let frame = match enc.next(Duration::from_millis(100)) {
                Ok(Some(f)) => f,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("desktop: {e:#}");
                    halt.store(true, Ordering::Relaxed);
                    break;
                }
            };
            if dropping && !frame.keyframe {
                lost.one();
                continue;
            }
            let keyframe = frame.keyframe;
            match tx.try_send(frame) {
                Ok(()) => {
                    dropping = false;
                    if keyframe {
                        refresh.sent();
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    lost.one();
                    refresh.need();
                    dropping = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
        // The receiver ends with the session.
        drop(tx);
    })?;

    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread counts until what it was given is dropped.
    #[test]
    fn a_thread_runs_until_its_encoder_is_closed() {
        struct Slow(Arc<AtomicBool>);
        impl Drop for Slow {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(200));
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let closed = Arc::new(AtomicBool::new(false));
        let slow = Slow(closed.clone());
        on_thread("test", move || {
            let _ = &slow;
        })
        .unwrap();
        assert!(!wait_stopped(Duration::from_millis(20)));
        assert!(wait_stopped(Duration::from_secs(10)));
        assert!(closed.load(Ordering::Relaxed));
    }

    /// The process ends after a session, also with NVIDIA's encoder. Run it
    /// by itself: it exits the process. `REMOTESYNC_TEST_HANG=1` exits
    /// without the wait, for [`super::super::agent`]'s time limit to end.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "exits the process; needs an H.264 encoder"]
    fn the_process_ends_after_a_session() {
        let size = (1920, 1080);
        let encoder = Arc::new(Encoder::start(size, size, 30, 10_000).unwrap());
        println!("{}", encoder.name);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(8);
        run_encoder(encoder.clone(), stop.clone(), tx, Arc::default()).unwrap();
        for _ in 0..30 {
            encoder.push(vec![90; 1920 * 1080 * 4]).unwrap();
            std::thread::sleep(Duration::from_millis(33));
            while rx.try_recv().is_ok() {}
        }
        drop(encoder);
        stop.store(true, Ordering::Relaxed);
        super::super::agent::end_within(Duration::from_secs(3)).unwrap();
        if std::env::var_os("REMOTESYNC_TEST_HANG").is_none() {
            assert!(wait_stopped(Duration::from_secs(10)));
        }
        std::process::exit(0);
    }

    /// KMS capture into the encoder, as root (`sudo` the test binary, with
    /// `REMOTESYNC_CAPTURE=kms`): a second of the screen, scaled to 1280
    /// wide, written to `/tmp/remotesync-kms.h264`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a monitor"]
    fn kms_capture_encodes_the_screen() {
        if let Err(e) = Encoder::start_gpu((1280, 720), 30, 6000) {
            println!("no GPU encoder: {e:#}");
        }
        let key = Arc::new(AtomicBool::new(true));
        let (pipeline, mut frames) = Pipeline::start((1280, 1280, 30, 6000), key, None).unwrap();
        println!(
            "{} {:?} of {:?} ({})",
            pipeline.encoder.name,
            pipeline.size,
            pipeline.rect,
            pipeline.monitors.len()
        );
        let mut out = Vec::new();
        let (mut n, mut keyframes) = (0, 0);
        let started = Instant::now();
        while n < 30 && started.elapsed() < Duration::from_secs(10) {
            if let Ok(f) = frames.try_recv() {
                keyframes += usize::from(f.keyframe);
                out.extend_from_slice(&f.data);
                n += 1;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        std::fs::write("/tmp/remotesync-kms.h264", &out).unwrap();
        println!(
            "{n} frames, {keyframes} keyframes, {} bytes in {:?}",
            out.len(),
            started.elapsed()
        );
        assert!(n >= 25 && keyframes >= 1);
    }

    #[test]
    fn a_keyframe_is_asked_for_until_one_is_sent() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut r = Refresh::default();
        assert!(!r.ask(true, at(0)), "none needed");
        r.need();
        assert!(!r.ask(false, at(10)), "the queue is full");
        assert!(r.ask(true, at(20)));
        assert!(!r.ask(true, at(200)), "the encoder gets some time");
        assert!(r.ask(true, at(270)), "it missed the request");
        r.need();
        assert!(!r.ask(true, at(300)), "no more often for another drop");
        r.sent();
        assert!(!r.ask(true, at(900)));
        r.need();
        assert!(r.ask(true, at(901)));
    }

    /// The real screen of `$DISPLAY`, captured and encoded for two seconds
    /// into `$REMOTESYNC_TEST_H264` (check it with ffprobe).
    #[test]
    #[ignore]
    fn the_screen_is_captured_and_encoded() {
        let out = std::env::var("REMOTESYNC_TEST_H264").unwrap();
        let (pipeline, mut frames) = Pipeline::start(
            (1920, 1080, 30, 5000),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .unwrap();
        let started = Instant::now();
        let mut stream = Vec::new();
        let mut count = 0;
        while started.elapsed() < Duration::from_secs(2) {
            match frames.try_recv() {
                Ok(f) => {
                    if count == 0 {
                        assert!(f.keyframe, "the first frame is a keyframe");
                    }
                    stream.extend_from_slice(&f.data);
                    count += 1;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        pipeline.stop();
        std::fs::write(&out, &stream).unwrap();
        println!(
            "{count} frames, {} bytes, {:?}, {}",
            stream.len(),
            pipeline.size,
            pipeline.encoder.name
        );
        assert!(count >= 45, "{count} frames in two seconds");
    }
}
