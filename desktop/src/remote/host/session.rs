//! A session: the viewer's messages on one half of its line, the picture,
//! the sound and the session's news on the other.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use remotesync_core::Locked;
use remotesync_input::Desktop;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use super::clipboard::Clipboard;
use super::input::{apply, open_input, secure_attention};
use super::pipeline::Pipeline;
use super::relay_clock::{RelayClock, RouteNews};
use super::sound::{Sound, open_sound};
#[cfg(target_os = "linux")]
use super::sound_user::{Change, Follow};
use super::{Announced, Policy, Route, put, wayland_session};
use crate::remote::encode::Encoded;
use crate::remote::lock::Controlling;
use crate::remote::pace::{Acks, Adapt, BEHIND, CatchUp, Pass};
use crate::remote::timing::Timing;
use crate::remote::wire::{self, AudioCodec, Codec, Hello, ToHost, ToViewer};
use crate::remote::{Rect, audio, capture};

/// kbit/s: below, a remote desktop is barely readable.
const FLOOR_KBPS: u32 = 1_000;

/// The session itself: the viewer's messages on `rd`, the host's on `wr`.
pub(super) async fn session(
    mut rd: impl AsyncRead + Unpin,
    mut wr: impl AsyncWrite + Unpin,
    peer: String,
    route: Route,
    home: PathBuf,
    policy: Policy,
    // The connection's state, for the log, where it's known.
    report: impl Fn() -> Option<String>,
) -> Result<()> {
    let mut hello: Hello = tokio::time::timeout(Duration::from_secs(10), wire::hello(&mut rd))
        .await
        .context("the viewing device sent no request")??;
    hello.control &= policy.control;
    let refuse = |why: String| ToViewer::Refused(why);
    if let Some(why) = refusal(&hello, &policy) {
        put(&mut wr, &refuse(why)).await?;
        return Ok(());
    }
    let limits = limits(&hello);
    // With no display turned on (Windows), a virtual one, held for the
    // session.
    let size = hello.display;
    let _display = match tokio::task::spawn_blocking(move || capture::ensure_display(size)).await? {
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
        viewer_input(&peer).await?
    } else {
        None
    };
    // The clipboard goes with control only.
    let clipboard = hello.clipboard && input.is_some();
    put(&mut wr, &granted(&pipeline, input.is_some(), clipboard)).await?;
    let (width, height) = pipeline.size;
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

    let audio_kbps = match hello.audio_kbps {
        0 => 128,
        k => k.clamp(32, 256),
    };
    let mut sound = match audio::choose(&hello.audio, route.relayed()) {
        Some(codec) => open_sound(codec, audio_kbps, &home, policy.sound, &mut wr).await?,
        None => None,
    };

    let shared = Shared {
        peer: &peer,
        route: &route,
        want_keyframe,
        rect: Mutex::new(pipeline.rect),
        acks: Mutex::new(Acks::default()),
    };
    // The session menu's requests, for the side that sends.
    let (menu, mut asked_menu) = mpsc::unbounded_channel::<Menu>();
    let from_viewer = take_messages(
        &mut rd,
        &shared,
        input.as_deref(),
        controlling.as_ref(),
        &menu,
    );
    // (Without a clipboard, its channel is closed.)
    let (copies, copied) = mpsc::unbounded_channel();
    let clipboard = clipboard.then(|| Clipboard::new(policy.sound, copies));
    let to_viewer = async {
        let sending = Sending {
            timing: Timing::new(Instant::now()),
            failed_restarts: 0,
            relay: RelayClock::default(),
            catch_up: CatchUp::default(),
            adapt: Adapt::new(limits.3, FLOOR_KBPS),
            muted: false,
            #[cfg(target_os = "linux")]
            follow: Follow::default(),
            limits,
            frames,
            pipeline,
            sound: &mut sound,
            clipboard,
            copied,
            wr: &mut wr,
            shared: &shared,
            hello: &hello,
            policy: &policy,
            home: &home,
            audio_kbps,
            report: &report,
        };
        sending.run(&mut asked_menu).await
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

/// Why this computer doesn't take the session, if it doesn't.
fn refusal(hello: &Hello, policy: &Policy) -> Option<String> {
    if !(policy.allowed)() {
        return Some(policy.off.into());
    }
    if wayland_session() {
        return Some(
            "this computer's Wayland desktop is shared through the login-screen helper: \
             an administrator turns on Type at the Login Screen on it"
                .into(),
        );
    }
    if !hello.codecs.contains(&Codec::H264) {
        return Some("no codec in common".into());
    }
    None
}

/// The picture's largest width and height, frames a second and kbit/s, as
/// the viewer asks for them.
fn limits(hello: &Hello) -> (u32, u32, u32, u32) {
    // 0: the screen's own size.
    (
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
    )
}

/// What takes the viewer's input: None (logged) if it can't be given.
async fn viewer_input(peer: &str) -> Result<Option<Box<dyn Desktop>>> {
    Ok(tokio::task::spawn_blocking(open_input)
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
        .ok())
}

/// The answer to a viewer that may watch, and control if `input`.
fn granted(pipeline: &Pipeline, input: bool, clipboard: bool) -> ToViewer {
    let (width, height) = pipeline.size;
    ToViewer::Granted {
        codec: Codec::H264,
        width,
        height,
        input,
        platform: std::env::consts::OS.into(),
        monitor: u32::try_from(pipeline.monitor).unwrap_or(0),
        monitors: pipeline.monitors.clone(),
        live: true,
        acks: true,
        fps_most: wire::FPS_MOST,
        clipboard,
    }
}

/// A session menu's request, for the side of the session that sends.
enum Menu {
    Bitrate(u32),
    FrameRate(u32),
    Sound(bool),
    Ping(u64),
    Clipboard(String),
    ShareClipboard(bool),
}

/// What both directions of a session use.
struct Shared<'a> {
    peer: &'a str,
    route: &'a Route,
    /// The viewer's keyframe requests, for whichever pipeline runs.
    want_keyframe: Arc<AtomicBool>,
    /// Where the picture is on the desktop, for input (a new resolution
    /// moves it).
    rect: Mutex<Rect>,
    /// The frames the viewer has yet to acknowledge, where it does.
    acks: Mutex<Acks>,
}

/// The viewer's messages, until it ends the session or goes away.
async fn take_messages(
    rd: &mut (impl AsyncRead + Unpin),
    shared: &Shared<'_>,
    input: Option<&dyn Desktop>,
    controlling: Option<&Controlling>,
    menu: &mpsc::UnboundedSender<Menu>,
) {
    let peer = shared.peer;
    loop {
        match wire::read_async::<ToHost>(rd).await {
            Ok(ToHost::End) => {
                if let Some(c) = controlling {
                    c.closed();
                }
                break;
            }
            Err(_) => break,
            Ok(ToHost::Keyframe) => shared.want_keyframe.store(true, Ordering::Relaxed),
            // From the node only (a viewer's is ignored).
            Ok(ToHost::Relayed(r)) => {
                if let Route::Told(t) = shared.route {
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
            Ok(ToHost::Clipboard(text)) => {
                let _ = menu.send(Menu::Clipboard(text));
            }
            Ok(ToHost::ShareClipboard(on)) => {
                let _ = menu.send(Menu::ShareClipboard(on));
            }
            Ok(ToHost::Received(micros)) => shared.acks.locked().received(micros, Instant::now()),
            Ok(ToHost::SecureAttention) => {
                if input.is_none() {
                    log::info!("desktop: {peer} asked for Ctrl+Alt+Del without control");
                } else if let Err(e) = secure_attention(input) {
                    log::warn!("desktop: Ctrl+Alt+Del for {peer}: {e:#}");
                } else {
                    log::info!("desktop: Ctrl+Alt+Del for {peer}");
                }
            }
            Ok(msg) => {
                if let Some(d) = input {
                    let rect = *shared.rect.locked();
                    apply(d, rect, msg);
                }
            }
        }
    }
}

/// The side of a session that sends. (Its fields go in the order they are
/// written: the frames' receiver before the pipeline, which stops.)
struct Sending<'a, W, R> {
    timing: Timing,
    /// Pipelines started again in a row without a frame between.
    failed_restarts: u32,
    /// Time spent on the relay, in all; checked every second.
    relay: RelayClock,
    /// Frames held back while the viewer is behind (where it acknowledges
    /// them).
    catch_up: CatchUp,
    /// The encoder's bitrate, following whether the viewer keeps up (where
    /// it acknowledges frames).
    adapt: Adapt,
    /// The viewer turned the sound off.
    muted: bool,
    /// The sound of whoever is on the display, as that changes.
    #[cfg(target_os = "linux")]
    follow: Follow,
    /// The bitrate changes with the session menu (and holds for a new
    /// pipeline).
    limits: (u32, u32, u32, u32),
    /// Owned here, with the pipeline: replaced when capture stops (the
    /// screen changed), and stopped when dropped.
    frames: mpsc::Receiver<Encoded>,
    pipeline: Pipeline,
    /// The session's: it goes after the input was released.
    sound: &'a mut Option<Sound>,
    /// This computer's clipboard, if the session shares it, and the text
    /// copied there.
    clipboard: Option<Clipboard>,
    copied: mpsc::UnboundedReceiver<String>,
    wr: &'a mut W,
    shared: &'a Shared<'a>,
    hello: &'a Hello,
    policy: &'a Policy,
    home: &'a Path,
    audio_kbps: u32,
    /// The connection's state, for the log.
    report: &'a R,
}

/// How the sending side goes on after an event.
enum Next {
    Wait,
    /// The sound in another codec, which the route calls for.
    Sound(AudioCodec),
    /// Capture and encoding start again: for a new frame rate, or because
    /// the screen changed.
    Restart {
        new_rate: bool,
    },
    End,
}

impl<W, R> Sending<'_, W, R>
where
    W: AsyncWrite + Unpin,
    R: Fn() -> Option<String>,
{
    async fn run(mut self, asked_menu: &mut mpsc::UnboundedReceiver<Menu>) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            let next = tokio::select! {
                Some((micros, data)) = async {
                    match &mut self.sound {
                        Some(s) => s.packets.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    put(self.wr, &ToViewer::Audio { micros, data }).await?;
                    Next::Wait
                }
                Some(text) = self.copied.recv() => {
                    put(self.wr, &ToViewer::Clipboard(text)).await?;
                    Next::Wait
                }
                Some(m) = asked_menu.recv() => self.menu(m).await?,
                f = self.frames.recv() => match f {
                    Some(f) => {
                        self.frame(f).await?;
                        Next::Wait
                    }
                    // Capture stopped: most likely the screen changed
                    // (a new resolution). Start again at its size.
                    None => Next::Restart { new_rate: false },
                },
                _ = tick.tick() => self.every_second().await?,
            };
            match next {
                Next::Wait => {}
                Next::Sound(codec) => {
                    // The new capture mutes before the old one lets go.
                    if let Some(s) = self.open_sound(codec).await? {
                        *self.sound = Some(s);
                    }
                }
                Next::Restart { new_rate } => {
                    if !self.restart(new_rate).await? {
                        break;
                    }
                }
                Next::End => break,
            }
        }
        Ok(())
    }

    /// The sound's codec that the route calls for, if this session has sound.
    fn sound_codec(&self, relayed: bool) -> Option<AudioCodec> {
        audio::choose(&self.hello.audio, relayed)
    }

    async fn open_sound(&mut self, codec: AudioCodec) -> Result<Option<Sound>> {
        open_sound(
            codec,
            self.audio_kbps,
            self.home,
            self.policy.sound,
            self.wr,
        )
        .await
    }

    /// Sets the encoder's bitrate; `why` goes to the log, after it.
    fn set_kbps(&mut self, kbps: u32, why: &str) {
        let peer = self.shared.peer;
        self.limits.3 = kbps;
        match self.pipeline.encoder.set_kbps(kbps) {
            Ok(()) => log::info!("desktop: {peer}: {kbps} kbit/s{why}"),
            Err(e) => log::warn!("desktop: {peer}: the bitrate: {e:#}"),
        }
    }

    /// The session menu's request.
    async fn menu(&mut self, asked: Menu) -> Result<Next> {
        match asked {
            Menu::Clipboard(text) => {
                if let Some(c) = &mut self.clipboard {
                    c.bring(text);
                }
            }
            Menu::ShareClipboard(on) => {
                if let Some(c) = &mut self.clipboard {
                    c.share(on);
                }
            }
            Menu::Ping(id) => put(self.wr, &ToViewer::Pong(id)).await?,
            Menu::Bitrate(kbps) => {
                let kbps = kbps.clamp(500, 50_000);
                self.adapt.asked(kbps);
                self.set_kbps(kbps, "");
            }
            // The encoder divides the bitrate by the rate it was
            // started with: another one is started.
            Menu::FrameRate(fps) => {
                let fps = fps.clamp(1, wire::FPS_MOST);
                if fps != self.limits.2 {
                    log::info!("desktop: {}: {fps} frames a second", self.shared.peer);
                    self.limits.2 = fps;
                    return Ok(Next::Restart { new_rate: true });
                }
            }
            Menu::Sound(on) => {
                self.muted = !on;
                if !on {
                    // Dropped: its capture stops, and this
                    // computer's speakers play again.
                    *self.sound = None;
                } else if self.sound.is_none()
                    && let Some(codec) = self.sound_codec(self.shared.route.relayed())
                {
                    *self.sound = self.open_sound(codec).await?;
                }
            }
        }
        Ok(Next::Wait)
    }

    /// A frame from the encoder: sent, or dropped while the viewer is
    /// behind.
    async fn frame(&mut self, f: Encoded) -> Result<()> {
        self.failed_restarts = 0;
        let (keyframe, bytes, micros) = (f.keyframe, f.data.len(), f.micros);
        let started = Instant::now();
        let pass = if self.hello.acks {
            self.pass(keyframe, started)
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
                put(self.wr, &msg).await?;
                let now = Instant::now();
                if self.hello.acks {
                    let mut acks = self.shared.acks.locked();
                    acks.sent(micros, bytes, self.limits.3, now);
                }
                self.timing.frame(now, keyframe, bytes, now - started);
            }
            Pass::Drop => self.pipeline.dropped.one(),
            Pass::DropAndAsk => {
                self.pipeline.dropped.one();
                self.shared.want_keyframe.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Whether a frame goes to a viewer that acknowledges them, by how far
    /// behind it is.
    fn pass(&mut self, keyframe: bool, started: Instant) -> Pass {
        let peer = self.shared.peer;
        let was_behind = self.catch_up.behind_since;
        let margin = if self.catch_up.behind_since.is_some() {
            BEHIND / 3
        } else {
            BEHIND
        };
        let behind = self.shared.acks.locked().behind(started, margin);
        let pass = self.catch_up.pass(keyframe, behind, started);
        match (was_behind, self.catch_up.behind_since) {
            (None, Some(_)) => {
                log::info!("desktop: {peer} fell behind: frames are dropped until it catches up");
                if let Some(kbps) = self.adapt.fell_behind(started) {
                    self.set_kbps(kbps, ", to keep up");
                }
            }
            (Some(t), None) => log::info!(
                "desktop: {peer} caught up after {} ms",
                started.saturating_duration_since(t).as_millis()
            ),
            _ => {}
        }
        pass
    }

    /// The bitrate, the log, whether the session may go on, and the route.
    async fn every_second(&mut self) -> Result<Next> {
        let peer = self.shared.peer;
        let now = Instant::now();
        if self.hello.acks
            && self.catch_up.behind_since.is_none()
            && let Some(kbps) = self.adapt.keeping_up(now)
        {
            self.set_kbps(kbps, ", keeping up");
        }
        if self.timing.due(now)
            && let Some(line) = self.timing.line(now)
        {
            let dropped = self.pipeline.dropped.take();
            let path = (self.report)()
                .map(|r| format!("; {r}"))
                .unwrap_or_default();
            let acked = if self.hello.acks {
                format!("; {}", self.shared.acks.locked().report())
            } else {
                String::new()
            };
            log::info!("desktop: sent {peer} {line}; {dropped} dropped{acked}{path}");
        }
        if !(self.policy.allowed)() {
            if !self.policy.quietly {
                put(self.wr, &ToViewer::Ended(self.policy.off.into())).await?;
            }
            return Ok(Next::End);
        }
        if let Some(c) = &mut self.clipboard {
            c.every_second();
        }
        let mut next = Next::Wait;
        let relayed = self.shared.route.relayed();
        if let Some(s) = self.sound.as_ref().filter(|_| !self.muted)
            && let Some(want) = self.sound_codec(relayed)
            && want != s.codec
        {
            next = Next::Sound(want);
        }
        #[cfg(target_os = "linux")]
        if let super::SoundOf::Display(user) = self.policy.sound
            && !self.muted
            && let Some(codec) = self.sound_codec(relayed)
        {
            let playing = self.sound.as_ref().and_then(Sound::user);
            match self.follow.second(user(), playing) {
                Change::Keep => {}
                Change::Stop => *self.sound = None,
                Change::Start => {
                    *self.sound = None;
                    next = Next::Sound(codec);
                }
            }
        }
        match self.relay.update(relayed, Instant::now()) {
            Some(RouteNews::Left(seconds_left)) => {
                put(self.wr, &ToViewer::Route { seconds_left }).await?;
            }
            Some(RouteNews::TimeUp) => {
                let why = format!(
                    "Sessions through the relay end after {} minutes",
                    wire::RELAY_SECONDS / 60
                );
                put(self.wr, &ToViewer::Ended(why.clone())).await?;
                log::info!("desktop: {peer}: {why}");
                return Ok(Next::End);
            }
            None => {}
        }
        Ok(next)
    }

    /// Capture and encoding again, at the screen's size: false if the
    /// session ends instead.
    async fn restart(&mut self, new_rate: bool) -> Result<bool> {
        let peer = self.shared.peer;
        self.pipeline.stop();
        if self.failed_restarts >= 3 {
            let why = "This computer's screen can no longer be captured".to_string();
            put(self.wr, &ToViewer::Ended(why.clone())).await?;
            log::info!("desktop: {peer}: {why}");
            return Ok(false);
        }
        if !new_rate {
            self.failed_restarts += 1;
            // A display that is changing settles first.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let key = self.shared.want_keyframe.clone();
        let (limits, same) = (self.limits, Some(self.pipeline.monitor));
        match tokio::task::spawn_blocking(move || {
            // A display that turned off meanwhile is woken.
            #[cfg(target_os = "linux")]
            if !new_rate
                && super::pipeline::use_kms()
                && let Err(e) = remotesync_input::login::light_display(&|| ())
            {
                log::info!("desktop: the display was not woken: {e:#}");
            }
            Pipeline::start(limits, key, same)
        })
        .await?
        {
            Ok((p, rx)) => {
                *self.shared.rect.locked() = p.rect;
                let (width, height) = p.size;
                if p.size != self.pipeline.size {
                    put(self.wr, &ToViewer::Resized { width, height }).await?;
                }
                log::info!(
                    "desktop: capture started again: {width}×{height} for {peer} ({})",
                    p.encoder.name
                );
                (self.pipeline, self.frames) = (p, rx);
            }
            Err(e) => log::info!("desktop: capture did not start again: {e:#}"),
        }
        Ok(true)
    }
}
