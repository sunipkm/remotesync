//! The host's side of a session, on Linux with X11, Windows and macOS: a
//! monitor, captured ([`super::capture`]), encoded ([`super::encode`]) and sent;
//! the viewer's input injected where allowed.
//!
//! Latency on a reliable stream: encoded frames wait in a short queue for
//! the connection. When it's full, frames are dropped until the next
//! keyframe (asked for once there is room again: [`Refresh`]), so the viewer never decodes a frame
//! whose reference it didn't get, and a slow link shows a lower frame rate
//! instead of a growing delay.
//!
//! That queue only notices a connection that pushes back, and many don't:
//! a session through the login-screen helper or the console agent writes
//! to a local line, and a QUIC connection takes megabytes before a write
//! waits. A viewer that says so acknowledges each frame it took
//! ([`ToHost::Received`]), and [`Acks`] measures from those how far behind
//! it is: frames are dropped while it is ([`CatchUp`]), whatever the cause
//! (a slow path, a viewer napped by macOS).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use remotesync_core::Locked;
use remotesync_core::node::Node;
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use super::capture::Capture;
use super::encode::{Encoded, Encoder};
use super::lock::LockOnEnd;
use super::pace::{Acks, Adapt, BEHIND, CatchUp, Pass};
use super::timing::{Dropped, Timing};
use super::wire::{self, Codec, Hello, ToHost, ToViewer};
use super::{Handover, Rect, fit};

/// kbit/s: below, a remote desktop is barely readable.
const FLOOR_KBPS: u32 = 1_000;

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
    const AGAIN: Duration = super::pace::ASK_AGAIN;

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

/// What a session needs to know of this device's settings.
#[derive(Clone)]
struct Policy {
    /// Whether remote desktop is on (a session ends when it's switched off).
    allowed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Why a session isn't allowed, or ends, when `allowed` says no.
    off: &'static str,
    /// When `allowed` turns false during a session, it ends without saying
    /// so: the viewer connects again (the login screen's, when someone
    /// logs in: their session follows, once RemoteSync started for it).
    quietly: bool,
    /// The computer's sound goes along (not at the login screen, which has
    /// none to send, nor its user's).
    sound: bool,
    /// None in the console agent: its node locks.
    lock: Option<Arc<LockOnEnd>>,
    /// The viewer may control this computer, if it asks: not where a host
    /// device's Remote Desktop gives it View only.
    control: bool,
    /// Tells the person at the computer that a session started (with
    /// whether the viewer controls it) and ended: a host device's.
    announce: Option<Announce>,
}

/// Told the viewer's name and `Some(controls)` as a session starts, `None`
/// as it ends.
type Announce = Arc<dyn Fn(&str, Option<bool>) + Send + Sync>;

/// Announces a session's end when it goes, however it ends.
struct Announced(Announce, String);

impl Drop for Announced {
    fn drop(&mut self) {
        (self.0)(&self.1, None);
    }
}

const OFF: &str = "Remote Desktop is disabled on the remote computer";
/// A login screen's session refused once someone logged in (a session that
/// runs ends quietly, and the viewer connects again to their session).
#[cfg(target_os = "linux")]
const LOGGED_IN: &str = "A user logged in on the remote computer. Connect again in a minute.";

/// Locks this computer's screen, on a thread of its own.
fn lock_screen() {
    let run = || match lock_now() {
        Ok(()) => log::info!("desktop: locked the screen: the last session ended"),
        Err(e) => log::warn!("desktop: the screen was not locked: {e:#}"),
    };
    let thread = std::thread::Builder::new().name("desktop-lock".into());
    if let Err(e) = thread.spawn(run) {
        log::warn!("desktop: the screen was not locked: {e}");
    }
}

fn lock_now() -> Result<()> {
    // Session 0 isn't the one on the screen: the console agent is.
    #[cfg(windows)]
    if remotesync_core::winservice::in_session_zero() {
        return ask_agent(crate::console::Call::Lock).map(|_| ());
    }
    // A host device's node has no session: the login-screen helper locks
    // the one on the display.
    #[cfg(target_os = "linux")]
    if remotesync_core::desktop::part().is_some_and(|p| p.host()) {
        return ask_agent(crate::console::Call::Lock).map(|_| ());
    }
    remotesync_input::lock::lock()
}

/// Registers the service: the account's own devices may view this screen
/// and control it (grants for collaborators come later).
pub fn serve(node: &Arc<Node>) {
    super::audio::restore_after_crash(&node.home);
    let home = node.home.clone();
    // Weak: the node holds this handler.
    let (me, us) = (Arc::downgrade(node), Arc::downgrade(node));
    let policy = Policy {
        allowed: Arc::new(move || {
            me.upgrade()
                .is_some_and(|n| n.config.locked().remote_desktop.allow)
        }),
        off: OFF,
        quietly: false,
        sound: true,
        lock: Some(LockOnEnd::new(
            node.rt.clone(),
            move || {
                us.upgrade()
                    .is_some_and(|n| n.config.locked().remote_desktop.lock_on_disconnect)
            },
            lock_screen,
        )),
        control: true,
        announce: None,
    };
    // A host device's node has no desktop of its own: the login-screen
    // helper shows the console, whoever's session is on it.
    #[cfg(target_os = "linux")]
    let host = node.host.load(Ordering::Relaxed);
    let levels = Arc::downgrade(node);
    node.register_service(super::SERVICE, Flow::Any, Who::Own, move |conn| {
        let (home, mut policy) = (home.clone(), policy.clone());
        // A host device's: what its Remote Desktop gives this viewer (the
        // node admitted it only with View or Control).
        let level = levels
            .upgrade()
            .and_then(|n| n.config.locked().desktop(&conn.peer_id));
        if let Some(level) = level {
            policy.control = level == remotesync_core::service::Desktop::Control;
        }
        async move {
            let peer = conn.peer_name.clone();
            // A node in Windows' session 0 (the service's) has no desktop:
            // the console agent hosts the session, through this node. At
            // Linux's login screen, the login-screen helper does.
            #[cfg(windows)]
            let done = if remotesync_core::winservice::in_session_zero() {
                through_agent(conn, policy).await
            } else {
                direct(conn, home, policy).await
            };
            #[cfg(target_os = "linux")]
            let done = if host {
                through_agent(conn, policy).await
            } else if crate::console::at_login_screen()
                && !remotesync_core::loginscreen::greeter_active()
            {
                // Someone logged in, and this daemon hasn't their session
                // yet (it starts again with it): not refused, which would
                // end the viewer's window; it connects again.
                log::info!("desktop: {peer}: waiting for the desktop session");
                Ok(())
            } else if crate::console::at_login_screen() {
                // Nothing to lock there.
                through_agent(
                    conn,
                    Policy {
                        lock: None,
                        ..policy
                    },
                )
                .await
            } else if wayland_session() && remotesync_core::loginscreen::mine() {
                // X11 can't capture a Wayland desktop: the login-screen
                // helper (root) shows it through KMS.
                through_agent(conn, policy).await
            } else {
                direct(conn, home, policy).await
            };
            #[cfg(not(any(windows, target_os = "linux")))]
            let done = direct(conn, home, policy).await;
            match done {
                Ok(()) => log::info!("desktop: {peer} stopped viewing this screen"),
                Err(e) => log::info!("desktop: the session with {peer} ended: {e:#}"),
            }
        }
    });
}

/// The session's sound: captured on a thread of its own, packets waiting
/// for the connection (dropped when it falls behind), the speakers muted.
struct Sound {
    codec: wire::AudioCodec,
    /// The codec's configuration (AAC's AudioSpecificConfig).
    config: Vec<u8>,
    packets: mpsc::Receiver<(u64, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    _muted: super::audio::MuteGuard,
}

impl Sound {
    fn start(codec: wire::AudioCodec, kbps: u32, home: &std::path::Path) -> Result<Sound> {
        let capture = super::audio::AudioCapture::start(codec, kbps)?;
        let config = capture.config();
        let muted = super::audio::mute(home);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, packets) = mpsc::channel(100);
        let halt = stop.clone();
        std::thread::Builder::new()
            .name("desktop-sound".into())
            .spawn(move || {
                while !halt.load(Ordering::Relaxed) {
                    match capture.next(Duration::from_millis(100)) {
                        Ok(Some(p)) => {
                            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(p) {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("desktop: {e:#}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Sound {
            codec,
            config,
            packets,
            stop,
            _muted: muted,
        })
    }
}

/// Starts the session's sound in `codec` and announces it: None (logged)
/// if it doesn't start.
async fn open_sound(
    codec: wire::AudioCodec,
    kbps: u32,
    home: &std::path::Path,
    wr: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<Option<Sound>> {
    let home = home.to_path_buf();
    match tokio::task::spawn_blocking(move || Sound::start(codec, kbps, &home)).await? {
        Ok(s) => {
            put(
                wr,
                &ToViewer::AudioFormat {
                    codec: s.codec,
                    rate: super::audio::RATE,
                    channels: super::audio::CHANNELS,
                    config: s.config.clone(),
                },
            )
            .await?;
            Ok(Some(s))
        }
        Err(e) => {
            log::info!("desktop: no sound: {e:#}");
            Ok(None)
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Has the login-screen helper (root) turn a display on, where none is.
#[cfg(target_os = "linux")]
fn ask_display() -> Result<()> {
    use crate::console::{Call, Msg, read_frame, write_frame};
    let mut s = std::os::unix::net::UnixStream::connect(remotesync_core::loginscreen::SOCKET)
        .context("the login-screen helper")?;
    write_frame(&mut s, &Call::Display)?;
    match read_frame::<Msg>(&mut s).context("the login-screen helper did not answer")? {
        Msg::Done => Ok(()),
        Msg::Failed(e) => anyhow::bail!("{e}"),
        other => anyhow::bail!("the login-screen helper answered {other:?}"),
    }
}

/// A session on this node's own connection.
async fn direct(conn: ServiceConn, home: std::path::PathBuf, policy: Policy) -> Result<()> {
    let peer = conn.peer_name.clone();
    // The monitor left its port as it went to sleep: X has none, and the
    // desktop draws nothing. Without the helper, the session goes on with
    // what there is.
    #[cfg(target_os = "linux")]
    if (policy.allowed)() && !wayland_session() {
        tokio::task::spawn_blocking(|| {
            if super::capture::has_monitor(Duration::ZERO) {
                return;
            }
            match ask_display() {
                Ok(()) => {
                    super::capture::has_monitor(Duration::from_secs(5));
                }
                Err(e) => log::info!("desktop: X shows no monitor: {e:#}"),
            }
        })
        .await?;
    }
    let route = Route::Path(conn.stream.path());
    let report = conn.stream.path_report();
    let report = move || report.as_ref().map(|r| r());
    let (rd, wr) = tokio::io::split(conn.stream);
    session(rd, wr, peer, route, home, policy, report).await
}

/// How a session knows whether it runs through the relay.
enum Route {
    /// From its connection's path.
    Path(remotesync_core::transport::PathWatch),
    /// As the node tells it (the console agent: see `through_agent`).
    // Made by Windows' console agent and Linux's login-screen helper only.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    Told(Arc<AtomicBool>),
}

impl Route {
    fn relayed(&self) -> bool {
        match self {
            Route::Path(p) => p.kind() == remotesync_core::transport::Kind::Relay,
            Route::Told(t) => t.load(Ordering::Relaxed),
        }
    }
}

/// Sends a message to the viewer, at once (a pipe's writer may buffer).
async fn put(wr: &mut (impl tokio::io::AsyncWrite + Unpin), msg: &ToViewer) -> Result<()> {
    wr.write_all(&wire::frame(msg)?).await?;
    wr.flush().await?;
    Ok(())
}

/// The session itself: the viewer's messages on `rd`, the host's on `wr`.
async fn session(
    mut rd: impl tokio::io::AsyncRead + Unpin,
    mut wr: impl tokio::io::AsyncWrite + Unpin,
    peer: String,
    route: Route,
    home: std::path::PathBuf,
    policy: Policy,
    // The connection's state, for the log, where it's known.
    report: impl Fn() -> Option<String>,
) -> Result<()> {
    let mut hello: Hello = tokio::time::timeout(Duration::from_secs(10), wire::hello(&mut rd))
        .await
        .context("the viewing device sent no request")??;
    hello.control &= policy.control;
    let refuse = |why: String| ToViewer::Refused(why);
    if !(policy.allowed)() {
        put(&mut wr, &refuse(policy.off.into())).await?;
        return Ok(());
    }
    if wayland_session() {
        put(
            &mut wr,
            &refuse(
                "this computer's Wayland desktop is shared through the login-screen helper: \
                 an administrator turns on Type at the Login Screen on it"
                    .into(),
            ),
        )
        .await?;
        return Ok(());
    }
    if !hello.codecs.contains(&Codec::H264) {
        put(&mut wr, &refuse("no codec in common".into())).await?;
        return Ok(());
    }
    // 0: the screen's own size.
    let limits = (
        if hello.max_width == 0 {
            u32::MAX
        } else {
            hello.max_width.max(320)
        },
        if hello.max_height == 0 {
            u32::MAX
        } else {
            hello.max_height.max(240)
        },
        hello.fps.clamp(1, wire::FPS_MOST),
        hello.kbps.clamp(500, 50_000),
    );
    // With no display turned on (Windows), a virtual one, held for the
    // session.
    let size = hello.display;
    let _display =
        match tokio::task::spawn_blocking(move || super::capture::ensure_display(size)).await? {
            Ok(d) => d,
            Err(e) => {
                put(&mut wr, &refuse(format!("{e:#}"))).await?;
                return Err(e);
            }
        };
    // The viewer's keyframe requests, for whichever pipeline runs.
    let want_keyframe = Arc::new(AtomicBool::new(false));
    let key = want_keyframe.clone();
    let asked = hello.monitor.map(|m| m as usize);
    let started = tokio::task::spawn_blocking(move || Pipeline::start(limits, key, asked)).await?;
    let (pipeline, frames) = match started {
        Ok(p) => p,
        Err(e) => {
            put(&mut wr, &refuse(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    let input = if hello.control {
        tokio::task::spawn_blocking(open_input)
            .await?
            .and_then(|d| {
                // macOS drops input without its permission, and says nothing.
                if cfg!(target_os = "macos") && !d.access().inject {
                    anyhow::bail!(
                        "macOS does not permit RemoteSync to control this Mac (Accessibility)"
                    );
                }
                Ok(d)
            })
            .map_err(|e| log::warn!("desktop: no input for {peer}: {e:#}"))
            .ok()
    } else {
        None
    };
    let (width, height) = pipeline.size;
    put(
        &mut wr,
        &ToViewer::Granted {
            codec: Codec::H264,
            width,
            height,
            input: input.is_some(),
            platform: std::env::consts::OS.into(),
            monitor: u32::try_from(pipeline.monitor).unwrap_or(0),
            monitors: pipeline.monitors.clone(),
            live: true,
            acks: true,
            fps_most: wire::FPS_MOST,
        },
    )
    .await?;
    log::info!(
        "desktop: {peer} is viewing this screen ({}, {width}×{height})",
        pipeline.encoder.name
    );
    let _announced = policy.announce.clone().map(|a| {
        a(&peer, Some(input.is_some()));
        Announced(a, peer.clone())
    });

    // This computer locks some time after the last one that controlled it.
    let controlling = match (&input, &policy.lock) {
        (Some(_), Some(l)) => Some(l.control()),
        _ => None,
    };

    let relayed = || route.relayed();
    let audio_kbps = match hello.audio_kbps {
        0 => 128,
        k => k.clamp(32, 256),
    };
    let mut sound = match super::audio::choose(&hello.audio, relayed()).filter(|_| policy.sound) {
        Some(codec) => open_sound(codec, audio_kbps, &home, &mut wr).await?,
        None => None,
    };

    // Where the picture is on the desktop, for input (a new resolution
    // moves it).
    let rect = std::sync::Mutex::new(pipeline.rect);
    let rect_now = || *rect.lock().unwrap_or_else(|e| e.into_inner());
    // The frames the viewer has yet to acknowledge, where it does.
    let acks = std::sync::Mutex::new(Acks::default());
    // The session menu's requests, for the side that sends.
    let (menu, mut asked_menu) = mpsc::unbounded_channel::<Menu>();
    let from_viewer = async {
        loop {
            match wire::read_async::<ToHost>(&mut rd).await {
                Ok(ToHost::End) => {
                    if let Some(c) = &controlling {
                        c.closed();
                    }
                    break;
                }
                Err(_) => break,
                Ok(ToHost::Keyframe) => want_keyframe.store(true, Ordering::Relaxed),
                // From the node only (a viewer's is ignored).
                Ok(ToHost::Relayed(r)) => {
                    if let Route::Told(t) = &route {
                        t.store(r, Ordering::Relaxed);
                    }
                }
                Ok(ToHost::Bitrate(kbps)) => {
                    let _ = menu.send(Menu::Bitrate(kbps));
                }
                Ok(ToHost::FrameRate(fps)) => {
                    let _ = menu.send(Menu::FrameRate(fps));
                }
                Ok(ToHost::Sound(on)) => {
                    let _ = menu.send(Menu::Sound(on));
                }
                Ok(ToHost::Ping(id)) => {
                    let _ = menu.send(Menu::Ping(id));
                }
                Ok(ToHost::Received(micros)) => acks.locked().received(micros, Instant::now()),
                Ok(ToHost::SecureAttention) => {
                    if input.is_none() {
                        log::info!("desktop: {peer} asked for Ctrl+Alt+Del without control");
                    } else if let Err(e) = secure_attention(input.as_deref()) {
                        log::warn!("desktop: Ctrl+Alt+Del for {peer}: {e:#}");
                    } else {
                        log::info!("desktop: Ctrl+Alt+Del for {peer}");
                    }
                }
                Ok(msg) => {
                    if let Some(d) = &input {
                        apply(&**d, rect_now(), msg);
                    }
                }
            }
        }
    };
    let to_viewer = async {
        // Owned here: replaced when capture stops (the screen changed), and
        // stopped when dropped.
        let (mut pipeline, mut frames) = (pipeline, frames);
        // The bitrate changes with the session menu (and holds for a new
        // pipeline).
        let mut limits = limits;
        // The viewer turned the sound off.
        let mut muted = false;
        let mut timing = Timing::new(Instant::now());
        // Pipelines started again in a row without a frame between.
        let mut failed_restarts = 0;
        // Time spent on the relay, in all; checked every second.
        let mut relay = RelayClock::default();
        // Frames held back while the viewer is behind (where it
        // acknowledges them).
        let mut catch_up = CatchUp::default();
        // The encoder's bitrate, following whether the viewer keeps up
        // (where it acknowledges frames).
        let mut adapt = Adapt::new(limits.3, FLOOR_KBPS);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            // The sound's codec the route calls for, when it changed.
            let mut switch_to = None;
            let mut restart = false;
            // Why it starts again: a new frame rate, not a changed screen.
            let mut new_rate = false;
            tokio::select! {
                Some((micros, data)) = async {
                    match &mut sound {
                        Some(s) => s.packets.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    put(&mut wr, &ToViewer::Audio { micros, data }).await?;
                }
                Some(m) = asked_menu.recv() => match m {
                    Menu::Ping(id) => put(&mut wr, &ToViewer::Pong(id)).await?,
                    Menu::Bitrate(kbps) => {
                        let kbps = kbps.clamp(500, 50_000);
                        limits.3 = kbps;
                        adapt.asked(kbps);
                        match pipeline.encoder.set_kbps(kbps) {
                            Ok(()) => log::info!("desktop: {peer}: {kbps} kbit/s"),
                            Err(e) => log::warn!("desktop: {peer}: the bitrate: {e:#}"),
                        }
                    }
                    // The encoder divides the bitrate by the rate it was
                    // started with: another one is started.
                    Menu::FrameRate(fps) => {
                        let fps = fps.clamp(1, wire::FPS_MOST);
                        if fps != limits.2 {
                            log::info!("desktop: {peer}: {fps} frames a second");
                            limits.2 = fps;
                            (restart, new_rate) = (true, true);
                        }
                    }
                    Menu::Sound(on) => {
                        muted = !on;
                        if !on {
                            // Dropped: its capture stops, and this
                            // computer's speakers play again.
                            sound = None;
                        } else if sound.is_none()
                            && let Some(codec) = super::audio::choose(&hello.audio, relayed())
                                .filter(|_| policy.sound)
                        {
                            sound = open_sound(codec, audio_kbps, &home, &mut wr).await?;
                        }
                    }
                },
                f = frames.recv() => {
                    match f {
                        Some(f) => {
                            failed_restarts = 0;
                            let (keyframe, bytes, micros) = (f.keyframe, f.data.len(), f.micros);
                            let started = Instant::now();
                            let pass = if hello.acks {
                                let was_behind = catch_up.behind_since;
                                let margin = if catch_up.behind_since.is_some() {
                                    BEHIND / 3
                                } else {
                                    BEHIND
                                };
                                let behind = acks.locked().behind(started, margin);
                                let pass = catch_up.pass(keyframe, behind, started);
                                match (was_behind, catch_up.behind_since) {
                                    (None, Some(_)) => {
                                        log::info!(
                                            "desktop: {peer} fell behind: frames are dropped until it catches up"
                                        );
                                        if let Some(kbps) = adapt.fell_behind(started) {
                                            limits.3 = kbps;
                                            match pipeline.encoder.set_kbps(kbps) {
                                                Ok(()) => log::info!("desktop: {peer}: {kbps} kbit/s, to keep up"),
                                                Err(e) => log::warn!("desktop: {peer}: the bitrate: {e:#}"),
                                            }
                                        }
                                    }
                                    (Some(t), None) => log::info!(
                                        "desktop: {peer} caught up after {} ms",
                                        started.saturating_duration_since(t).as_millis()
                                    ),
                                    _ => {}
                                }
                                pass
                            } else {
                                Pass::Send
                            };
                            match pass {
                                Pass::Send => {
                                    let msg = ToViewer::Frame {
                                        micros,
                                        keyframe,
                                        data: f.data,
                                    };
                                    put(&mut wr, &msg).await?;
                                    let now = Instant::now();
                                    if hello.acks {
                                        acks.locked().sent(micros, bytes, limits.3, now);
                                    }
                                    timing.frame(now, keyframe, bytes, now - started);
                                }
                                Pass::Drop => pipeline.dropped.one(),
                                Pass::DropAndAsk => {
                                    pipeline.dropped.one();
                                    want_keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                        // Capture stopped: most likely the screen changed
                        // (a new resolution). Start again at its size.
                        None => restart = true,
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    if hello.acks
                        && catch_up.behind_since.is_none()
                        && let Some(kbps) = adapt.keeping_up(now)
                    {
                        limits.3 = kbps;
                        match pipeline.encoder.set_kbps(kbps) {
                            Ok(()) => log::info!("desktop: {peer}: {kbps} kbit/s, keeping up"),
                            Err(e) => log::warn!("desktop: {peer}: the bitrate: {e:#}"),
                        }
                    }
                    if timing.due(now) && let Some(line) = timing.line(now) {
                        let dropped = pipeline.dropped.take();
                        let path = report().map(|r| format!("; {r}")).unwrap_or_default();
                        let acked = if hello.acks {
                            format!("; {}", acks.locked().report())
                        } else {
                            String::new()
                        };
                        log::info!("desktop: sent {peer} {line}; {dropped} dropped{acked}{path}");
                    }
                    if !(policy.allowed)() {
                        if !policy.quietly {
                            put(&mut wr, &ToViewer::Ended(policy.off.into())).await?;
                        }
                        break;
                    }
                    let relayed = relayed();
                    if let Some(s) = sound.as_ref().filter(|_| !muted)
                        && let Some(want) = super::audio::choose(&hello.audio, relayed).filter(|_| policy.sound)
                        && want != s.codec
                    {
                        switch_to = Some(want);
                    }
                    match relay.update(relayed, Instant::now()) {
                        Some(RouteNews::Left(seconds_left)) => {
                            put(&mut wr, &ToViewer::Route { seconds_left }).await?;
                        }
                        Some(RouteNews::TimeUp) => {
                            let why = format!(
                                "Sessions through the relay end after {} minutes",
                                wire::RELAY_SECONDS / 60
                            );
                            put(&mut wr, &ToViewer::Ended(why.clone())).await?;
                            log::info!("desktop: {peer}: {why}");
                            break;
                        }
                        None => {}
                    }
                }
            }
            if let Some(codec) = switch_to {
                // The new capture mutes before the old one lets go.
                if let Some(s) = open_sound(codec, audio_kbps, &home, &mut wr).await? {
                    sound = Some(s);
                }
            }
            if restart {
                pipeline.stop();
                if failed_restarts >= 3 {
                    let why = "This computer's screen can no longer be captured".to_string();
                    put(&mut wr, &ToViewer::Ended(why.clone())).await?;
                    log::info!("desktop: {peer}: {why}");
                    break;
                }
                if !new_rate {
                    failed_restarts += 1;
                    // A display that is changing settles first.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let key = want_keyframe.clone();
                let same = Some(pipeline.monitor);
                match tokio::task::spawn_blocking(move || Pipeline::start(limits, key, same))
                    .await?
                {
                    Ok((p, rx)) => {
                        *rect.lock().unwrap_or_else(|e| e.into_inner()) = p.rect;
                        let (width, height) = p.size;
                        if p.size != pipeline.size {
                            put(&mut wr, &ToViewer::Resized { width, height }).await?;
                        }
                        log::info!(
                            "desktop: capture started again: {width}×{height} for {peer} ({})",
                            p.encoder.name
                        );
                        (pipeline, frames) = (p, rx);
                    }
                    Err(e) => log::info!("desktop: capture did not start again: {e:#}"),
                }
            }
        }
        anyhow::Ok(())
    };
    let result = tokio::select! {
        () = from_viewer => Ok(()),
        r = to_viewer => r,
    };
    if let Some(d) = &input {
        d.release_all();
    }
    result
}

/// A session hosted by the console agent (this node runs in Windows'
/// session 0, which has no desktop), or at Linux's login screen by the
/// login-screen helper: a line to it, then the viewer's messages relayed to it one by one (with the
/// route, which only this node knows) and the agent's bytes back.
#[cfg(any(windows, target_os = "linux"))]
async fn through_agent(conn: ServiceConn, policy: Policy) -> Result<()> {
    use std::io::{Read as _, Write as _};
    let peer = conn.peer_name.clone();
    let path = conn.stream.path();
    let (mut rd, mut wr) = tokio::io::split(conn.stream);
    let who = peer.clone();
    // The viewer's hello first, as the agent's session expects.
    let mut hello: Hello = tokio::time::timeout(Duration::from_secs(10), wire::hello(&mut rd))
        .await
        .context("the viewing device sent no request")??;
    hello.control &= policy.control;
    if !(policy.allowed)() {
        put(&mut wr, &ToViewer::Refused(policy.off.into())).await?;
        return Ok(());
    }
    log::info!("desktop: {who} is viewing this screen, through the console's helper");
    #[cfg(target_os = "linux")]
    if let Err(e) = tokio::task::spawn_blocking(ask_display).await? {
        put(&mut wr, &ToViewer::Refused(format!("{e:#}"))).await?;
        return Err(e);
    }
    let line = tokio::task::spawn_blocking(move || agent_screen(&who)).await?;
    let (mut from_agent, mut to_agent) = match line {
        Ok(l) => l,
        Err(e) => {
            put(&mut wr, &ToViewer::Refused(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    // To the agent: on a thread of its own (the line is a blocking pipe).
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("desktop-to-agent".into())
        .spawn(move || {
            while let Ok(bytes) = rx.recv() {
                if to_agent
                    .write_all(&bytes)
                    .and_then(|()| to_agent.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
    // From the agent: its answer, then its bytes, as they come. The answer
    // tells whether the viewer controls this computer.
    let (back, mut from) = mpsc::channel::<Vec<u8>>(64);
    let controlling = Arc::new(std::sync::Mutex::new(None));
    let (locks, holds) = (policy.lock.clone(), Arc::downgrade(&controlling));
    std::thread::Builder::new()
        .name("desktop-from-agent".into())
        .spawn(move || {
            // (One from an agent of an earlier version may lack fields.)
            let Ok(first) = wire::read_viewer(&mut from_agent) else {
                return;
            };
            // (Gone if the session ended meanwhile.)
            if let (ToViewer::Granted { input: true, .. }, Some(l), Some(c)) =
                (&first, &locks, holds.upgrade())
            {
                *c.locked() = Some(l.control());
            }
            let Ok(first) = wire::frame(&first) else {
                return;
            };
            if back.blocking_send(first).is_err() {
                return;
            }
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match from_agent.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if back
                            .blocking_send(buf.get(..n).unwrap_or_default().to_vec())
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        })?;
    tx.send(wire::frame(&hello)?)?;
    let relayed = || path.kind() == remotesync_core::transport::Kind::Relay;
    tx.send(wire::frame(&ToHost::Relayed(relayed()))?)?;
    let to = tx.clone();
    let ends = &controlling;
    let viewer = async move {
        loop {
            match wire::read_async::<ToHost>(&mut rd).await {
                // The route is this node's to tell.
                Ok(ToHost::Relayed(_)) => {}
                Ok(msg) => {
                    let end = matches!(msg, ToHost::End);
                    if end && let Some(c) = ends.locked().as_ref() {
                        c.closed();
                    }
                    if to.send(wire::frame(&msg)?).is_err() || end {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        anyhow::Ok(())
    };
    let agent = async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                bytes = from.recv() => {
                    let Some(bytes) = bytes else { break };
                    wr.write_all(&bytes).await?;
                }
                _ = tick.tick() => {
                    // (Its line closes, which ends the agent's session.)
                    if !(policy.allowed)()
                        || tx.send(wire::frame(&ToHost::Relayed(relayed()))?).is_err()
                    {
                        break;
                    }
                }
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        r = viewer => r,
        r = agent => r,
    }
}

/// How long [`agent_screen`] asks again for.
#[cfg(any(windows, target_os = "linux"))]
const AGENT_WAIT: Duration = Duration::from_secs(8);

/// The agent or helper answered, and said no: why, for the viewer.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Debug)]
struct AgentRefused(String);

#[cfg(any(windows, target_os = "linux"))]
impl std::fmt::Display for AgentRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl std::error::Error for AgentRefused {}

/// A line on which the computer's screen comes, for `peer`. One that goes
/// away before it answers is no refusal, which would close the viewer's
/// window: the user is logging out, or the computer restarts (this node
/// then ends too, and the viewer connects again).
#[cfg(any(windows, target_os = "linux"))]
fn agent_screen(
    peer: &str,
) -> Result<(
    Box<dyn std::io::Read + Send>,
    Box<dyn std::io::Write + Send>,
)> {
    until_answered(AGENT_WAIT, Duration::from_millis(500), || {
        ask_agent(crate::console::Call::Screen { peer: peer.into() })
    })
}

/// `ask`, again every `pause` until it succeeds or is refused; after
/// `limit`, an error for the viewer (the reason goes to the log).
#[cfg(any(windows, target_os = "linux"))]
fn until_answered<T>(
    limit: Duration,
    pause: Duration,
    mut ask: impl FnMut() -> Result<T>,
) -> Result<T> {
    let until = Instant::now() + limit;
    loop {
        match ask() {
            Err(e) if e.downcast_ref::<AgentRefused>().is_none() => {
                log::info!("desktop: the screen is not available yet: {e:#}");
                if Instant::now() + pause > until {
                    anyhow::bail!(
                        "The screen of the remote computer is not available. Try again in a minute."
                    );
                }
                std::thread::sleep(pause);
            }
            done => return done,
        }
    }
}

/// A line to the console agent, through the service (Windows), or to the
/// login-screen helper (Linux), on which it has answered `call`.
#[cfg(any(windows, target_os = "linux"))]
fn ask_agent(
    call: crate::console::Call,
) -> Result<(
    Box<dyn std::io::Read + Send>,
    Box<dyn std::io::Write + Send>,
)> {
    use crate::console::{Call, Msg, VERSION, read_frame, write_frame};
    #[cfg(windows)]
    let (mut r, mut w) = remotesync_core::winservice::connect_console()?;
    #[cfg(target_os = "linux")]
    let (mut r, mut w): (
        Box<dyn std::io::Read + Send>,
        Box<dyn std::io::Write + Send>,
    ) = {
        let s = std::os::unix::net::UnixStream::connect(remotesync_core::loginscreen::SOCKET)
            .context("the login-screen helper")?;
        (Box::new(s.try_clone()?), Box::new(s))
    };
    for call in [Call::Hello { version: VERSION }, call] {
        write_frame(&mut w, &call)?;
        let answer = read_frame::<Msg>(&mut r)
            .context("the console agent or login-screen helper did not answer")?;
        match answer {
            Msg::Done => {}
            // Shown to the viewer.
            Msg::Failed(e) => return Err(AgentRefused(e).into()),
            other => anyhow::bail!("the console agent answered {other:?}"),
        }
    }
    Ok((r, w))
}

/// The console agent's (Windows) or the login-screen helper's (Linux) side
/// of [`through_agent`]: the session on this process's standard input and
/// output (the line to the node), until the node goes away. On Windows it
/// runs as SYSTEM in the console session, on whichever desktop has the
/// input (the lock screen and UAC prompts included), with the sound; on
/// Linux as root at the login screen's X display, until someone logs in.
#[cfg(any(windows, target_os = "linux"))]
pub fn serve_on_stdio(peer: String, sound: bool) -> Result<()> {
    #[cfg(windows)]
    AGENT.store(true, Ordering::Relaxed);
    // SYSTEM's: the speakers' mute marker goes where only it and
    // administrators write.
    #[cfg(windows)]
    let home = std::path::PathBuf::from(
        std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()),
    )
    .join("RemoteSync");
    #[cfg(target_os = "linux")]
    let home = std::path::PathBuf::from("/run/remotesync");
    let _ = std::fs::create_dir_all(&home);
    if sound {
        super::audio::restore_after_crash(&home);
    }
    // The node's to decide; at the login screen, until someone logs in.
    #[cfg(windows)]
    let (allowed, off): (Arc<dyn Fn() -> bool + Send + Sync>, &str) = (Arc::new(|| true), OFF);
    // At the login screen, or the owner's own Wayland session (which the
    // helper shows through KMS): not once someone else's session shows.
    #[cfg(target_os = "linux")]
    let (allowed, off): (Arc<dyn Fn() -> bool + Send + Sync>, &str) = (
        Arc::new(|| {
            use remotesync_core::loginscreen;
            loginscreen::owner().is_some_and(|o| loginscreen::shows(&o))
        }),
        LOGGED_IN,
    );
    // A host device's sessions are announced to whoever's session is on
    // the display.
    #[cfg(target_os = "linux")]
    let announce: Option<Announce> = remotesync_core::loginscreen::owner()
        .filter(|o| o.host)
        .map(|_| Arc::new(crate::console::announce) as Announce);
    #[cfg(windows)]
    let announce: Option<Announce> = remotesync_core::winservice::host::is()
        .then(|| Arc::new(crate::console::announce) as Announce);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(session(
        tokio::io::stdin(),
        tokio::io::stdout(),
        peer,
        Route::Told(Arc::new(AtomicBool::new(false))),
        home,
        Policy {
            allowed,
            off,
            // At the login screen: the viewer connects again, to the session
            // of whoever logged in.
            quietly: cfg!(target_os = "linux"),
            sound,
            lock: None,
            // The node cut the viewer's hello to what it may do.
            control: true,
            announce,
        },
        || None,
    ))
}

/// This process is the console agent (it switches the virtual display on
/// itself, as SYSTEM).
#[cfg(windows)]
pub static AGENT: AtomicBool = AtomicBool::new(false);

/// Time a session spent on the relay, against [`wire::RELAY_SECONDS`].
#[derive(Default)]
struct RelayClock {
    /// Before the current stretch on the relay.
    used: Duration,
    /// Since when the current stretch has run.
    since: Option<Instant>,
    /// What the viewer was last told (seconds left), to tell it again only
    /// when that changes by the minute, or the path changes.
    told: Option<Option<u32>>,
}

/// What the viewer needs to know.
#[derive(Debug, PartialEq, Eq)]
enum RouteNews {
    /// Through the relay with this much time left, or direct (None).
    Left(Option<u32>),
    TimeUp,
}

impl RelayClock {
    fn update(&mut self, relayed: bool, now: Instant) -> Option<RouteNews> {
        match (relayed, self.since) {
            (true, None) => self.since = Some(now),
            (false, Some(since)) => {
                self.used += now.saturating_duration_since(since);
                self.since = None;
            }
            _ => {}
        }
        let used = self.used
            + self
                .since
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
        let limit = Duration::from_secs(u64::from(wire::RELAY_SECONDS));
        if relayed && used >= limit {
            return Some(RouteNews::TimeUp);
        }
        let left = relayed.then(|| (limit - used).as_secs() as u32);
        // Told again on a change of path, and once a minute on the relay
        // (the viewer counts down by itself in between).
        let news = match (self.told, left) {
            (None, None) => None,
            (Some(None), None) => None,
            (Some(Some(was)), Some(now)) if was.div_ceil(60) == now.div_ceil(60) => None,
            _ => Some(RouteNews::Left(left)),
        };
        if news.is_some() {
            self.told = Some(left);
        }
        news
    }
}

/// Puts the pointer at `to`.
fn move_to(desktop: &dyn remotesync_input::Desktop, to: (i32, i32)) -> Result<()> {
    // On macOS, a warp moves the pointer without telling any program:
    // nothing would be dragged, or notice the pointer over it.
    if cfg!(target_os = "macos") {
        let from = desktop.pointer()?;
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        if (dx, dy) != (0, 0) {
            desktop.inject(&remotesync_input::Event::Motion { dx, dy })?;
        }
        return Ok(());
    }
    desktop.warp(to.0, to.1)
}

/// A session menu's request, for the side of the session that sends.
enum Menu {
    Bitrate(u32),
    FrameRate(u32),
    Sound(bool),
    Ping(u64),
}

/// Ctrl+Alt+Del, for a viewer in control: Windows' secure attention
/// sequence, which only SYSTEM may send (the console agent, which hosts the
/// session where the service runs); elsewhere the three keys (a Mac has no
/// such sequence).
fn secure_attention(desktop: Option<&dyn remotesync_input::Desktop>) -> Result<()> {
    #[cfg(windows)]
    {
        let _ = desktop;
        super::sas::send()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = desktop;
        anyhow::bail!("a Mac has no Ctrl+Alt+Del")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let desktop = desktop.context("no input")?;
        // Left Control, Left Alt, Delete (USB HID usages).
        let keys = [0xE0u16, 0xE2, 0x4C];
        for usage in keys {
            desktop.inject(&remotesync_input::Event::Key { usage, down: true })?;
        }
        for usage in keys.iter().rev() {
            desktop.inject(&remotesync_input::Event::Key {
                usage: *usage,
                down: false,
            })?;
        }
        Ok(())
    }
}

/// The viewer's input, on this screen.
pub(crate) fn apply(desktop: &dyn remotesync_input::Desktop, rect: Rect, msg: ToHost) {
    let done = match msg {
        ToHost::Pointer { x, y } => {
            let at = |frac: f32, origin: i32, size: u32| {
                origin + (frac.clamp(0.0, 1.0) * size.saturating_sub(1) as f32).round() as i32
            };
            let to = (at(x, rect.x, rect.width), at(y, rect.y, rect.height));
            move_to(desktop, to)
        }
        // Motion arrives as positions.
        ToHost::Input(remotesync_input::Event::Motion { .. }) => Ok(()),
        ToHost::Input(e) => desktop.inject(&e).map(|_| ()),
        ToHost::ReleaseAll => {
            desktop.release_all();
            Ok(())
        }
        ToHost::Keyframe
        | ToHost::End
        | ToHost::Relayed(_)
        | ToHost::Bitrate(_)
        | ToHost::Sound(_)
        | ToHost::Ping(_)
        | ToHost::SecureAttention
        | ToHost::RequestControl
        | ToHost::ReleaseControl
        | ToHost::Received(_)
        | ToHost::FrameRate(_) => Ok(()),
    };
    if let Err(e) = done {
        // Once for each reason in a row: every event may fail.
        static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        let why = format!("{e:#}");
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if *last != why {
            log::warn!("desktop: input: {why}");
            *last = why;
        }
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
    std::thread::Builder::new()
        .name("desktop-encode".into())
        .spawn(move || {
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

/// Capture and encoding, on threads of their own, until stopped.
struct Pipeline {
    stop: Arc<AtomicBool>,
    encoder: Arc<Encoder>,
    dropped: Arc<Dropped>,
    rect: Rect,
    size: (u32, u32),
    /// Which monitor, in `monitors`.
    monitor: usize,
    monitors: Vec<wire::Monitor>,
}

/// This node runs in a Wayland session (whose screen X11 can't capture).
fn wayland_session() -> bool {
    cfg!(target_os = "linux") && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}

/// The desktop that takes the viewer's input: with KMS capture (root, no
/// X display), the login-screen helper's virtual keyboard and absolute
/// pointer over the DRM display; else the session's own.
fn open_input() -> Result<Box<dyn remotesync_input::Desktop>> {
    #[cfg(target_os = "linux")]
    if use_kms() {
        return Ok(Box::new(remotesync_input::login::LoginScreen::open()?));
    }
    remotesync_input::open()
}

/// Whether the screen is captured through KMS: where there's no X display
/// to capture (a Wayland desktop or login screen, from the root helper), or
/// when `REMOTESYNC_CAPTURE=kms` says so.
#[cfg(target_os = "linux")]
fn use_kms() -> bool {
    match std::env::var("REMOTESYNC_CAPTURE").as_deref() {
        Ok("kms") => true,
        Ok("x11") => false,
        _ => std::env::var_os("DISPLAY").is_none() && super::capture_kms::Capture::possible(),
    }
}

impl Pipeline {
    /// Starts capture and encoding; `want_keyframe`, set by the session,
    /// asks the encoder for one. Where the encoder does not start at the
    /// frame rate asked for (too many pixels a second, say), at a lower one.
    fn start(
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
        let (max_width, max_height, fps, kbps) = limits;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(queue(fps));

        #[cfg(target_os = "linux")]
        let kms = use_kms();

        // Capture is opened on its thread (Windows' objects stay on the
        // thread that made them), which says the monitor's size, then gets
        // the encoder for it.
        type Opened = (Rect, (u32, u32), usize, Vec<wire::Monitor>);
        let (opened, report) = std::sync::mpsc::channel::<Result<Opened>>();
        let (give, encoder_for) = std::sync::mpsc::channel::<Arc<Encoder>>();
        let halt = stop.clone();
        // KMS (Linux, where X11 can't capture): the GPU draws each picture,
        // scaled, into the encoder (its own frames with VA-API).
        #[cfg(target_os = "linux")]
        if kms {
            let (sized, size_for) = std::sync::mpsc::channel::<(u32, u32)>();
            std::thread::Builder::new()
                .name("desktop-capture".into())
                .spawn(move || {
                    let mut capture = match super::capture_kms::Capture::open(monitor) {
                        Ok(c) => {
                            let _ =
                                opened.send(Ok((c.rect(), c.size(), c.monitor(), c.monitors())));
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
                    let done = loop {
                        if halt.load(Ordering::Relaxed) {
                            break Ok(());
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
            return Ok((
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
            ));
        }
        std::thread::Builder::new()
            .name("desktop-capture".into())
            .spawn(move || {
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

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_screen_that_goes_away_is_asked_for_again_and_a_refusal_is_final() {
        let ms = Duration::from_millis;
        // Gone twice (the computer logs out), then there.
        let mut asked = 0;
        let got = until_answered(ms(500), ms(1), || {
            asked += 1;
            anyhow::ensure!(asked > 2, "gone");
            Ok(asked)
        });
        assert_eq!(got.unwrap(), 3);
        // Refused: at once, in its words.
        let mut asked = 0;
        let refused = until_answered::<()>(ms(500), ms(1), || {
            asked += 1;
            Err(AgentRefused("No".into()).into())
        });
        assert_eq!((refused.unwrap_err().to_string(), asked), ("No".into(), 1));
        // Never there: said without the cause.
        let never = until_answered::<()>(ms(5), ms(1), || anyhow::bail!("whole buffer"));
        assert!(!format!("{:#}", never.unwrap_err()).contains("buffer"));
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
    fn relay_time_adds_up_across_stretches_and_ends_the_session() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut c = RelayClock::default();
        assert_eq!(c.update(false, at(0)), None, "direct: nothing to say");
        assert_eq!(c.update(true, at(10)), Some(RouteNews::Left(Some(300))));
        assert_eq!(c.update(true, at(30)), None, "same minute");
        assert_eq!(c.update(true, at(70)), Some(RouteNews::Left(Some(240))));
        assert_eq!(
            c.update(false, at(100)),
            Some(RouteNews::Left(None)),
            "direct again"
        );
        // 90 s used; 210 s more on the relay end it.
        assert_eq!(c.update(true, at(200)), Some(RouteNews::Left(Some(210))));
        assert_eq!(c.update(true, at(409)), Some(RouteNews::Left(Some(1))));
        assert_eq!(c.update(true, at(410)), Some(RouteNews::TimeUp));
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
