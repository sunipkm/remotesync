//! The viewer: a window of its own for each of the host's monitors (winit),
//! which shows the host's H.264 (`super::screen`: each system's decoder and
//! drawing), plays its sound (`super::playback`), and sends the keyboard and
//! mouse back when input is granted.

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{Window, WindowId};

use super::pointer::LocalPointer;
use super::screen::Screen;
use super::timing::Timing;
use super::wire::{self, Hello, ToHost, ToViewer};

/// The windows' event loop has run: on macOS, AppKit can't show a dialog in
/// this process any more (the window library still handles its events, and
/// aborts once it has finished).
pub static LOOP_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long a window waits for its computer again after the connection was
/// lost (someone logged in, RemoteSync started again for their session, the
/// computer restarted and shows its login screen, the network changed),
/// trying every [`RETRY`].
const RECONNECT_FOR: Duration = Duration::from_secs(180);

/// A [`Connect`]'s answer that no new connection will come (a call's share
/// is not reconnected): the session ends at once, with these words.
#[derive(Debug)]
pub struct NoReconnect(pub String);

impl std::fmt::Display for NoReconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoReconnect {}
const RETRY: Duration = Duration::from_secs(2);

/// Opens a connection to the host.
pub type Connect = Arc<dyn Fn() -> Result<Connection> + Send + Sync>;

/// What became of a frame given to a [`Screen`].
#[derive(Debug, PartialEq, Eq)]
pub enum Shown {
    /// The decoder took it.
    Yes,
    /// The decoder lost its state, or never had it: only a keyframe helps.
    NeedsKeyframe,
}

/// Where a picture of `size` is in a window of `window`, both in pixels: as
/// large as fits, its shape kept, in the middle (x, y, width, height).
pub fn picture_rect(size: (u32, u32), window: (u32, u32)) -> (f64, f64, f64, f64) {
    let (pw, ph) = (f64::from(size.0), f64::from(size.1));
    let (ww, wh) = (f64::from(window.0), f64::from(window.1));
    let scale = f64::min(ww / pw.max(1.0), wh / ph.max(1.0));
    let (w, h) = (pw * scale, ph * scale);
    ((ww - w) / 2.0, (wh - h) / 2.0, w, h)
}

/// Sends bytes to the host.
pub type Sender = Arc<dyn Fn(&[u8]) -> std::io::Result<()> + Send + Sync>;

/// The connection to the host: what it sends, and a way to send to it.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub send: Sender,
}

/// From a session's reader thread to its window.
enum Incoming {
    Frame {
        micros: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    /// Through the relay with this many seconds left, or direct (None).
    Route(Option<u32>),
    /// The host's picture has a new size.
    Resized(u32, u32),
    /// The sound that follows.
    AudioFormat {
        codec: wire::AudioCodec,
        rate: u32,
        channels: u8,
        config: Vec<u8>,
    },
    Audio(Vec<u8>),
    /// The connection was lost (the host didn't end the session).
    Lost(String),
    /// A new session after one was lost.
    Again(Box<Granted>),
    /// The screen has a decoded picture to draw.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Decoded,
    Ended(String),
    /// The answer to a ping (the round trip's time, for the statistics).
    Pong(u64),
    /// A call's share: control may be asked for, or not.
    Controllable(bool),
    /// A call's share: control granted, or taken back.
    Control(bool),
    /// The session button was pressed (macOS: its target says so).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    OpenMenu,
    /// The sessions were granted, the first monitor's first (to
    /// [`CONNECTING`]).
    Ready(Vec<Granted>),
    /// The first session failed: why (to [`CONNECTING`]).
    Failed(String),
}

/// The index of the events about connecting, before any view exists.
const CONNECTING: usize = usize::MAX;

/// A granted session, before its window opens.
struct Granted {
    reader: Box<dyn Read + Send>,
    send: Sender,
    size: (u32, u32),
    input: bool,
    monitor: u32,
    monitors: Vec<wire::Monitor>,
    /// The host takes the session menu's requests.
    live: bool,
    /// The host takes acknowledgements of frames.
    acks: bool,
    /// The host takes another frame rate, up to this (0: none).
    fps_most: u32,
    /// The host's system.
    platform: String,
}

/// Says hello on `conn` and reads the host's answer: an error if the
/// connection failed; within, the host's refusal.
fn ask(conn: Connection, hello: &Hello) -> Result<std::result::Result<Granted, String>> {
    let Connection { mut reader, send } = conn;
    send(&wire::frame(hello)?)?;
    Ok(match wire::read_viewer(&mut reader)? {
        ToViewer::Granted {
            width,
            height,
            input,
            monitor,
            monitors,
            live,
            acks,
            fps_most,
            platform,
            ..
        } => Ok(Granted {
            reader,
            send,
            size: (width, height),
            input,
            monitor,
            monitors,
            live,
            // Only where this viewer said it sends them.
            acks: acks && hello.acks,
            fps_most,
            platform,
        }),
        ToViewer::Refused(why) | ToViewer::Ended(why) => Err(why),
        ToViewer::Frame { .. }
        | ToViewer::Resized { .. }
        | ToViewer::Route { .. }
        | ToViewer::AudioFormat { .. }
        | ToViewer::Audio { .. }
        | ToViewer::Controllable(_)
        | ToViewer::Control(_)
        | ToViewer::Pong(_) => Err("the remote computer sent an invalid answer".into()),
    })
}

/// [`ask`], with a refusal as an error.
fn granted(conn: Connection, hello: &Hello) -> Result<Granted> {
    ask(conn, hello)?.map_err(|why| anyhow::anyhow!("{why}"))
}

/// Shows the device's screens, each monitor in a window of its own, until
/// they're closed or the host ends the sessions. The window opens at once,
/// with a spinner ([`super::connecting`]), while `connect` opens the first
/// session (the primary monitor, with the sound, asked with `hello`) in the
/// background; `connect` then opens a connection for each other monitor,
/// and again for a window whose connection was lost (see
/// [`RECONNECT_FOR`]).
pub fn run(title: &str, hello: Hello, connect: Connect) -> Result<()> {
    // Kept on time while another window covers the viewer's (macOS's App
    // Nap would otherwise slow it, and the picture lag behind).
    let _awake = remotesync_core::power::Activity::latency_critical("Showing a remote screen");
    let mut event_loop = EventLoop::<(usize, Incoming)>::with_user_event();
    // Tests don't run on the main thread.
    #[cfg(all(test, target_os = "linux"))]
    winit::platform::x11::EventLoopBuilderExtX11::with_any_thread(&mut event_loop, true);
    let event_loop = event_loop.build()?;
    {
        let (hello, connect, proxy) = (hello.clone(), connect.clone(), event_loop.create_proxy());
        std::thread::Builder::new()
            .name("viewer-connect".into())
            .spawn(move || {
                let event = match sessions(&hello, &connect) {
                    Ok(s) => Incoming::Ready(s),
                    Err(e) => Incoming::Failed(format!("{e:#}")),
                };
                let _ = proxy.send_event((CONNECTING, event));
            })?;
    }
    let mut app = App {
        views: Vec::new(),
        connecting: None,
        pending: Some(Pending {
            title: title.to_string(),
            hello: hello.clone(),
            connect,
            proxy: event_loop.create_proxy(),
        }),
        sound: None,
        ended: None,
        kbps: hello.kbps,
        fps: hello.fps,
        sound_on: true,
        sounds: hello.audio.clone(),
        show_stats: false,
        button_shown: true,
        pointer_shown: false,
        modifiers: winit::keyboard::ModifiersState::empty(),
        monitor_names: Vec::new(),
    };
    LOOP_RAN.store(true, std::sync::atomic::Ordering::Relaxed);
    event_loop.run_app(&mut app)?;
    match app.ended {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}

/// Opens the first session (the primary monitor, with the sound), then one
/// for each other monitor (a refusal of one of those is logged, and the
/// others go on).
fn sessions(hello: &Hello, connect: &Connect) -> Result<Vec<Granted>> {
    let first = granted(connect()?, hello)?;
    let monitors = first.monitors.clone();
    let shown = first.monitor;
    let mut sessions = vec![first];
    for other in (0..monitors.len() as u32).filter(|&m| m != shown) {
        let more = Hello {
            monitor: Some(other),
            // The sound comes with the first session.
            audio: Vec::new(),
            ..hello.clone()
        };
        match connect().and_then(|c| granted(c, &more)) {
            Ok(g) => sessions.push(g),
            Err(e) => log::warn!("viewer: monitor {}: {e:#}", other + 1),
        }
    }
    Ok(sessions)
}

/// What the views need once their sessions are granted.
struct Pending {
    title: String,
    hello: Hello,
    connect: Connect,
    proxy: EventLoopProxy<(usize, Incoming)>,
}

/// Reads a session's messages until the end, handing them to its window.
fn read_frames(
    mut reader: Box<dyn Read + Send>,
    view: usize,
    proxy: EventLoopProxy<(usize, Incoming)>,
) {
    loop {
        let msg = match wire::read::<ToViewer>(&mut reader) {
            Ok(m) => m,
            Err(e) => {
                let lost = Incoming::Lost(format!("the connection ended: {e:#}"));
                let _ = proxy.send_event((view, lost));
                return;
            }
        };
        let event = match msg {
            ToViewer::Frame {
                micros,
                keyframe,
                data,
            } => Incoming::Frame {
                micros,
                keyframe,
                data,
            },
            ToViewer::Route { seconds_left } => Incoming::Route(seconds_left),
            ToViewer::Resized { width, height } => Incoming::Resized(width, height),
            ToViewer::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            },
            ToViewer::Audio { data, .. } => Incoming::Audio(data),
            ToViewer::Ended(why) | ToViewer::Refused(why) => Incoming::Ended(why),
            ToViewer::Pong(id) => Incoming::Pong(id),
            ToViewer::Controllable(c) => Incoming::Controllable(c),
            ToViewer::Control(on) => Incoming::Control(on),
            ToViewer::Granted { .. } => continue,
        };
        let ended = matches!(event, Incoming::Ended(_));
        if proxy.send_event((view, event)).is_err() || ended {
            return;
        }
    }
}

/// The windows, one a monitor, and the sound.
struct App {
    views: Vec<View>,
    /// The window while the first session connects.
    connecting: Option<super::connecting::Connecting>,
    /// Until the first session is granted (or refused).
    pending: Option<Pending>,
    /// The host's sound, playing (it comes with the first session).
    sound: Option<super::playback::Player>,
    /// Why the last session ended, when the host ended it.
    ended: Option<String>,
    /// The session menu's settings: the bitrate (kbit/s), the sound, the
    /// statistics in the titles, the session button.
    kbps: u32,
    /// The frame rate asked for.
    fps: u32,
    sound_on: bool,
    /// The sound's codecs asked for (the first session's).
    sounds: Vec<wire::AudioCodec>,
    show_stats: bool,
    button_shown: bool,
    /// This device's own pointer shows over the picture (else only the
    /// host's, which is in it).
    pointer_shown: bool,
    /// The keyboard's modifiers, for the menu's shortcut.
    modifiers: winit::keyboard::ModifiersState,
    /// The monitors, as the menu lists them.
    monitor_names: Vec<String>,
}

/// One session's statistics, for its title: frames and bytes in the last
/// second, and the last round trip.
#[derive(Default)]
struct Stats {
    /// Shown in the title.
    on: bool,
    frames: u32,
    bytes: u64,
    since: Option<Instant>,
    /// Frames a second and Mbit/s over the last second.
    shown: Option<(f64, f64)>,
    /// The ping in flight, and the last round trip.
    ping: Option<(u64, Instant)>,
    rtt: Option<Duration>,
    next_ping: Option<Instant>,
    /// Pings sent.
    seq: u64,
}

impl Stats {
    fn frame(&mut self, bytes: usize, now: Instant) {
        self.frames += 1;
        self.bytes += bytes as u64;
        self.tick(now);
    }

    /// The last second's numbers, once it's over (frames or not: a still
    /// screen sends few).
    fn tick(&mut self, now: Instant) {
        let since = *self.since.get_or_insert(now);
        let span = now.duration_since(since).as_secs_f64();
        if span >= 1.0 {
            self.shown = Some((
                f64::from(self.frames) / span,
                self.bytes as f64 * 8.0 / span / 1e6,
            ));
            (self.frames, self.bytes, self.since) = (0, 0, Some(now));
        }
    }

    fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some((fps, mbps)) = self.shown {
            parts.push(format!("{fps:.0} fps · {mbps:.1} Mbit/s"));
        }
        if let Some(rtt) = self.rtt {
            parts.push(format!("{} ms", rtt.as_millis()));
        }
        parts.join(" · ")
    }
}

/// One monitor's session and window.
struct View {
    title: String,
    /// Which of the host's monitors it shows.
    monitor: usize,
    /// The host takes the session menu's requests.
    live: bool,
    /// The host takes acknowledgements of frames ([`ToHost::Received`]).
    acks: bool,
    /// The host takes another frame rate, up to this (0: none).
    fps_most: u32,
    platform: String,
    /// The session button (dropped before the window).
    button: Option<super::menu::Button>,
    stats: Stats,
    /// This device's pointer in the window, and whether it is hidden.
    local: LocalPointer,
    hidden: bool,
    /// The picture's size, in pixels.
    size: (u32, u32),
    input: bool,
    /// Control was asked for (if `input` is false, the host couldn't take
    /// input).
    asked_control: bool,
    /// A call's share whose screen may be controlled, and whether control
    /// was requested and waits for the sharer's answer.
    controllable: bool,
    requested: bool,
    send: Sender,
    /// Before its window: it is dropped first (it draws there).
    screen: Option<Screen>,
    window: Option<Arc<Window>>,
    /// The decoder lost its state: frames are skipped until a keyframe.
    wait_for_keyframe: bool,
    /// Through the relay: when the host ends the session.
    relay_ends: Option<Instant>,
    /// The session runs (its window wasn't closed, the host didn't end it).
    open: bool,
    /// Frames as they arrived, and pictures as they were drawn (not known
    /// on macOS, whose layer draws by itself).
    arrived: Timing,
    drawn: Timing,
    /// For the screen: a decoded picture waits to be drawn.
    decoded: Arc<dyn Fn() + Send + Sync>,
    /// Its connection was lost: a new one is being opened, the last picture
    /// stays meanwhile.
    reconnecting: bool,
    /// What opens its session again.
    again: Hello,
    connect: Connect,
    proxy: EventLoopProxy<(usize, Incoming)>,
}

impl View {
    /// The window's title: the device (and monitor), and through the relay,
    /// the time left.
    fn retitle(&self) {
        let Some(window) = &self.window else { return };
        let title = match self.relay_ends {
            Some(ends) => {
                let left = ends.saturating_duration_since(Instant::now()).as_secs();
                format!(
                    "{} — Through the relay: ends in {}:{:02}",
                    self.title,
                    left / 60,
                    left % 60
                )
            }
            None => self.title.clone(),
        };
        let title = if self.reconnecting {
            format!("{title} — Reconnecting…")
        } else {
            title
        };
        let title = if self.asked_control && !self.input && !self.reconnecting {
            format!("{title} — View only: that computer does not accept input")
        } else if self.controllable && self.input {
            format!("{title} — In control")
        } else if self.controllable && self.requested {
            format!("{title} — Control requested")
        } else {
            title
        };
        let line = self.stats.line();
        let title = if self.stats.on && !line.is_empty() {
            format!("{title} — {line}")
        } else {
            title
        };
        window.set_title(&title);
    }

    fn tell(&self, msg: &ToHost) {
        if let Ok(bytes) = wire::frame(msg) {
            let _ = (self.send)(&bytes);
        }
    }

    /// Opens the window, the `n`th, set off from the ones before it; or
    /// takes `adopt` over (the window it opened in while connecting), sized
    /// for the picture unless the user gave it a size meanwhile.
    fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        n: usize,
        adopt: Option<Arc<Window>>,
    ) -> Result<()> {
        let size = fit_window(event_loop.primary_monitor(), self.size);
        let window = match adopt {
            Some(w) => {
                if !super::connecting::keeps_size(&w) {
                    let _ = w.request_inner_size(size);
                }
                w
            }
            None => {
                let step = 40.0 * n as f64;
                let attrs = super::connecting::with_app_icon(
                    Window::default_attributes()
                        .with_title(&self.title)
                        .with_inner_size(size)
                        .with_position(winit::dpi::LogicalPosition::new(60.0 + step, 60.0 + step)),
                );
                Arc::new(event_loop.create_window(attrs)?)
            }
        };
        self.screen = Some(Screen::new(&window, self.size, self.decoded.clone())?);
        self.button = self.new_button(event_loop, &window, n);
        self.window = Some(window);
        self.retitle();
        Ok(())
    }

    /// The session button, where the system has one (not Wayland).
    fn new_button(
        &self,
        event_loop: &ActiveEventLoop,
        window: &Window,
        n: usize,
    ) -> Option<super::menu::Button> {
        #[cfg(target_os = "macos")]
        let made = {
            let _ = event_loop;
            let proxy = self.proxy.clone();
            super::menu::Button::new(
                window,
                Box::new(move || {
                    let _ = proxy.send_event((n, Incoming::OpenMenu));
                }),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let made = {
            let _ = n;
            super::menu::Button::new(event_loop, window)
        };
        made.map_err(|e| {
            log::info!("viewer: no session button ({e:#}): Ctrl+Shift+M opens the menu")
        })
        .ok()
    }

    /// Opens its session again, in the background: on success it continues
    /// ([`Incoming::Again`]); a refusal, or no answer for
    /// [`RECONNECT_FOR`], ends it.
    fn reconnect(&mut self, n: usize, lost: String) {
        log::info!("viewer: {}: {lost}; connecting again", self.title);
        self.reconnecting = true;
        self.relay_ends = None;
        // Nothing it sends arrives meanwhile.
        self.send = Arc::new(|_: &[u8]| Ok(()));
        self.retitle();
        let (connect, hello, proxy) =
            (self.connect.clone(), self.again.clone(), self.proxy.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("viewer-reconnect-{n}"))
            .spawn(move || {
                let until = Instant::now() + RECONNECT_FOR;
                let outcome = loop {
                    match connect().and_then(|c| ask(c, &hello)) {
                        Ok(Ok(g)) => break Incoming::Again(Box::new(g)),
                        // The host answered, and said no.
                        Ok(Err(why)) => break Incoming::Ended(why),
                        // No connection will come.
                        Err(e) if e.downcast_ref::<NoReconnect>().is_some() => {
                            break Incoming::Ended(e.to_string());
                        }
                        // Not there yet (starting again, the network).
                        Err(e) if Instant::now() + RETRY > until => {
                            break Incoming::Ended(format!("could not connect again: {e:#}"));
                        }
                        Err(_) => std::thread::sleep(RETRY),
                    }
                };
                let _ = proxy.send_event((n, outcome));
            });
        if let Err(e) = spawned {
            let _ = self.proxy.send_event((n, Incoming::Ended(e.to_string())));
        }
    }

    /// Continues with a new session.
    fn resume(&mut self, n: usize, g: Granted) -> Result<()> {
        let proxy = self.proxy.clone();
        let reader = g.reader;
        std::thread::Builder::new()
            .name(format!("viewer-read-{n}"))
            .spawn(move || read_frames(reader, n, proxy))?;
        log::info!("viewer: {}: connected again", self.title);
        self.reconnecting = false;
        self.send = g.send;
        self.input = g.input;
        self.live = g.live;
        self.acks = g.acks;
        self.fps_most = g.fps_most;
        self.wait_for_keyframe = false;
        if g.size != self.size {
            self.size = g.size;
            if let Some(s) = &mut self.screen {
                s.picture(self.size);
            }
            if let Some(w) = &self.window {
                fit_to(w, self.size);
            }
        }
        self.retitle();
        Ok(())
    }

    /// Closes the window (the session is over).
    fn close(&mut self) {
        self.open = false;
        self.report(Instant::now());
        self.button = None;
        self.screen = None;
        self.window = None;
    }

    /// How it went, to the log.
    fn report(&mut self, now: Instant) {
        if let Some(line) = self.arrived.line(now) {
            log::info!("viewer: {}: received {line}", self.title);
        }
        if let Some(line) = self.drawn.line(now) {
            log::info!("viewer: {}: drew {line}", self.title);
        }
    }

    /// One frame (Annex B) to the decoder.
    fn show(&mut self, keyframe: bool, data: &[u8]) {
        if self.wait_for_keyframe && !keyframe {
            return;
        }
        let Some(screen) = &mut self.screen else {
            return;
        };
        let started = Instant::now();
        let shown = screen.show(keyframe, data).unwrap_or_else(|e| {
            log::warn!("viewer: {e:#}");
            Shown::NeedsKeyframe
        });
        let now = Instant::now();
        self.arrived.frame(now, keyframe, data.len(), now - started);
        self.stats.frame(data.len(), now);
        if self.arrived.due(now) {
            self.report(now);
        }
        self.wait_for_keyframe = shown == Shown::NeedsKeyframe;
        if self.wait_for_keyframe {
            self.tell(&ToHost::Keyframe);
        } else {
            self.local.picture();
        }
    }

    /// Hides this device's pointer, or shows it.
    fn hide_pointer(&mut self, hide: bool) {
        if let Some(w) = self.window.as_ref().filter(|_| self.hidden != hide) {
            w.set_cursor_visible(!hide);
            self.hidden = hide;
        }
    }

    /// Hides this device's pointer while the host's, in the picture, stands
    /// in for it, unless it is to be `shown`. Returns when to look again.
    fn update_pointer(&mut self, shown: bool, now: Instant) -> Option<Instant> {
        let stands_in = !shown
            && self.input
            && !self.reconnecting
            && self.window.as_ref().is_some_and(|w| w.has_focus());
        self.hide_pointer(stands_in && self.local.hidden(now));
        self.local.shows_at().filter(|_| self.hidden)
    }

    /// This device's pointer moved in the window, or left it.
    fn track_pointer(&mut self, event: &WindowEvent, button_shown: bool) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let Some(window) = &self.window else { return };
                let button = self
                    .button
                    .as_ref()
                    .filter(|_| button_shown)
                    .map(|_| super::menu::button_rect(window));
                let size = window.inner_size();
                self.local.moved(
                    (position.x, position.y),
                    (size.width, size.height),
                    self.size,
                    button,
                    Instant::now(),
                );
            }
            WindowEvent::CursorLeft { .. } => self.local.left(),
            _ => {}
        }
    }

    fn pointer(&self, at: PhysicalPosition<f64>) {
        let Some(window) = &self.window else { return };
        let window = window.inner_size();
        let (x, y, w, h) = picture_rect(self.size, (window.width, window.height));
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.tell(&ToHost::Pointer {
            x: ((at.x - x) / w) as f32,
            y: ((at.y - y) / h) as f32,
        });
    }

    fn key(&self, key: PhysicalKey, down: bool) {
        let Some(usage) = key.to_scancode().and_then(usage) else {
            return;
        };
        self.tell(&ToHost::Input(remotesync_input::Event::Key { usage, down }));
    }

    /// The window's input, for the host.
    fn input_event(&self, event: WindowEvent) {
        if !self.input {
            return;
        }
        match event {
            WindowEvent::Focused(false) => self.tell(&ToHost::ReleaseAll),
            WindowEvent::CursorMoved { position, .. } => self.pointer(position),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => remotesync_input::Button::Left,
                    MouseButton::Right => remotesync_input::Button::Right,
                    MouseButton::Middle => remotesync_input::Button::Middle,
                    MouseButton::Back => remotesync_input::Button::Back,
                    MouseButton::Forward => remotesync_input::Button::Forward,
                    MouseButton::Other(_) => return,
                };
                self.tell(&ToHost::Input(remotesync_input::Event::Button {
                    button,
                    down: state == ElementState::Pressed,
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // 120ths of a notch; a trackpad's pixels, about 16 a notch.
                let (dx, dy, trackpad) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0, false),
                    MouseScrollDelta::PixelDelta(p) => {
                        ((p.x * 7.5) as f32, (p.y * 7.5) as f32, true)
                    }
                };
                let (dx, dy) = (dx.round() as i32, dy.round() as i32);
                if dx != 0 || dy != 0 {
                    self.tell(&ToHost::Input(remotesync_input::Event::Wheel {
                        dx,
                        dy,
                        trackpad,
                    }));
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                self.key(event.physical_key, event.state == ElementState::Pressed);
            }
            _ => {}
        }
    }
}

impl App {
    /// Ends the viewer once no session runs.
    /// The sessions were granted: a view for each, the first in the window
    /// that opened while connecting.
    fn start(&mut self, event_loop: &ActiveEventLoop, sessions: Vec<Granted>) {
        let Some(Pending {
            title,
            hello,
            connect,
            proxy,
        }) = self.pending.take()
        else {
            return;
        };
        let monitors = sessions
            .first()
            .map(|g| g.monitors.clone())
            .unwrap_or_default();
        self.monitor_names = monitors
            .iter()
            .enumerate()
            .map(|(i, m)| format!("Monitor {} ({})", i + 1, m.name))
            .collect();
        let several = sessions.len() > 1;
        for (n, g) in sessions.into_iter().enumerate() {
            let decoded = proxy.clone();
            let reader = g.reader;
            let reading = proxy.clone();
            if let Err(e) = std::thread::Builder::new()
                .name(format!("viewer-read-{n}"))
                .spawn(move || read_frames(reader, n, reading))
            {
                log::warn!("viewer: monitor {}: {e}", g.monitor + 1);
                continue;
            }
            // Asked again as it was, for its own monitor: the sound with the
            // first only.
            let again = Hello {
                monitor: Some(g.monitor),
                audio: if n == 0 {
                    hello.audio.clone()
                } else {
                    Vec::new()
                },
                ..hello.clone()
            };
            let name = monitors
                .get(g.monitor as usize)
                .map(|m| m.name.clone())
                .unwrap_or_default();
            self.views.push(View {
                title: if several {
                    format!("{title} — Monitor {} ({name})", g.monitor + 1)
                } else {
                    title.clone()
                },
                monitor: g.monitor as usize,
                live: g.live,
                acks: g.acks,
                fps_most: g.fps_most,
                platform: g.platform,
                button: None,
                stats: Stats::default(),
                local: LocalPointer::default(),
                hidden: false,
                size: g.size,
                input: g.input,
                asked_control: hello.control,
                controllable: false,
                requested: false,
                send: g.send,
                window: None,
                screen: None,
                wait_for_keyframe: false,
                relay_ends: None,
                open: true,
                arrived: Timing::new(Instant::now()),
                drawn: Timing::new(Instant::now()),
                decoded: Arc::new(move || {
                    let _ = decoded.send_event((n, Incoming::Decoded));
                }),
                reconnecting: false,
                again,
                connect: connect.clone(),
                proxy: proxy.clone(),
            });
        }
        let mut adopt = self.connecting.take().map(|c| c.into_window());
        for (n, view) in self.views.iter_mut().enumerate() {
            if let Err(e) = view.open_window(event_loop, n, adopt.take()) {
                self.ended = Some(format!("could not open the window: {e:#}"));
                view.close();
            }
        }
        self.exit_if_done(event_loop);
    }

    fn exit_if_done(&self, event_loop: &ActiveEventLoop) {
        if self.pending.is_none() && self.views.iter().all(|v| !v.open) {
            exit(event_loop);
        }
    }

    /// Opens the session menu in view `n`'s window, at `at` (logical
    /// pixels from its top left), and does what was chosen.
    fn open_menu(&mut self, event_loop: &ActiveEventLoop, n: usize, at: (f64, f64)) {
        // The menu needs the pointer, and opens over the picture.
        if let Some(v) = self.views.get_mut(n) {
            v.local.left();
            v.hide_pointer(false);
        }
        let Some(view) = self.views.get(n) else {
            return;
        };
        let Some(window) = view.window.clone() else {
            return;
        };
        let state = super::menu::State {
            live: view.live,
            input: view.input,
            cad: view.platform != "macos",
            kbps: self.kbps,
            fps: self.fps,
            fps_most: view.fps_most,
            sound: self
                .views
                .first()
                .filter(|_| !self.sounds.is_empty())
                .map(|_| self.sound_on),
            stats: self.show_stats,
            fullscreen: window.fullscreen().is_some(),
            monitors: if self.views.len() > 1 {
                self.monitor_names.clone()
            } else {
                Vec::new()
            },
            current: view.monitor,
            button: self.button_shown,
            pointer: self.pointer_shown,
            control: view.controllable.then_some(view.input),
        };
        let chosen = match super::menu::show(&window, at, &state) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("viewer: the session menu: {e:#}");
                None
            }
        };
        // The shortcut's keys went to the host before the menu took them.
        if let Some(v) = self.views.get(n) {
            v.tell(&ToHost::ReleaseAll);
        }
        let Some(choice) = chosen else { return };
        use super::menu::Choice;
        match choice {
            Choice::CtrlAltDel => {
                if let Some(v) = self.views.get(n) {
                    v.tell(&ToHost::SecureAttention);
                }
            }
            Choice::Bitrate(kbps) => {
                self.kbps = kbps;
                for v in &mut self.views {
                    v.again.kbps = kbps;
                    if v.live {
                        v.tell(&ToHost::Bitrate(kbps));
                    }
                }
            }
            Choice::FrameRate(fps) => {
                self.fps = fps;
                for v in &mut self.views {
                    v.again.fps = fps;
                    if v.fps_most > 0 {
                        v.tell(&ToHost::FrameRate(fps));
                    }
                }
            }
            Choice::Sound(on) => {
                self.sound_on = on;
                if !on {
                    self.sound = None;
                }
                if let Some(v) = self.views.first_mut() {
                    v.again.audio = if on { self.sounds.clone() } else { Vec::new() };
                    v.tell(&ToHost::Sound(on));
                }
            }
            Choice::Stats(on) => {
                self.show_stats = on;
                for v in &mut self.views {
                    v.stats.on = on;
                    v.stats.next_ping = None;
                    v.retitle();
                }
            }
            Choice::Fullscreen(on) => {
                window.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
            }
            Choice::Monitor(m) => {
                if let Some(w) = self
                    .views
                    .iter()
                    .find(|v| v.monitor == m)
                    .and_then(|v| v.window.as_ref())
                {
                    w.focus_window();
                }
            }
            Choice::ReleaseKeys => {
                for v in &self.views {
                    v.tell(&ToHost::ReleaseAll);
                }
            }
            Choice::RequestControl => {
                if let Some(v) = self.views.get_mut(n) {
                    v.tell(&ToHost::RequestControl);
                    v.requested = true;
                    v.retitle();
                }
            }
            Choice::ReleaseControl => {
                if let Some(v) = self.views.get_mut(n) {
                    v.tell(&ToHost::ReleaseAll);
                    v.tell(&ToHost::ReleaseControl);
                    v.input = false;
                    v.requested = false;
                    v.retitle();
                }
            }
            // Applied before the loop waits again (`about_to_wait`).
            Choice::Pointer(on) => self.pointer_shown = on,
            Choice::Button(on) => {
                self.button_shown = on;
                for v in &self.views {
                    if let Some(b) = &v.button {
                        b.set_visible(on);
                    }
                }
            }
            Choice::Disconnect => {
                for v in &mut self.views {
                    if v.open {
                        v.tell(&ToHost::End);
                        v.close();
                    }
                }
                self.exit_if_done(event_loop);
            }
        }
    }
}

/// Ends the event loop, and with it the viewer.
fn exit(event_loop: &ActiveEventLoop) {
    #[cfg(target_os = "macos")]
    super::screen::keep_closed_windows();
    event_loop.exit();
}

/// The session menu's shortcut: ⌘⇧M on a Mac, Ctrl+Shift+M elsewhere.
fn is_menu_shortcut(event: &winit::event::KeyEvent, mods: winit::keyboard::ModifiersState) -> bool {
    use winit::keyboard::{KeyCode, PhysicalKey};
    let main = if cfg!(target_os = "macos") {
        mods.super_key()
    } else {
        mods.control_key()
    };
    event.state == ElementState::Pressed
        && !event.repeat
        && main
        && mods.shift_key()
        && event.physical_key == PhysicalKey::Code(KeyCode::KeyM)
}

impl ApplicationHandler<(usize, Incoming)> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Once the app is in the Dock, which gives it the bundle's icon.
        #[cfg(target_os = "macos")]
        super::connecting::dock_icon();
        if let Some(p) = &self.pending
            && self.connecting.is_none()
        {
            match super::connecting::Connecting::open(event_loop, &p.title) {
                Ok(c) => self.connecting = Some(c),
                Err(e) => log::warn!("viewer: no window while connecting: {e:#}"),
            }
        }
        for (n, view) in self.views.iter_mut().enumerate() {
            if view.open
                && view.window.is_none()
                && let Err(e) = view.open_window(event_loop, n, None)
            {
                self.ended = Some(format!("could not open the window: {e:#}"));
                view.close();
            }
        }
        self.exit_if_done(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, (n, event): (usize, Incoming)) {
        if n == CONNECTING {
            match event {
                Incoming::Ready(sessions) => self.start(event_loop, sessions),
                Incoming::Failed(why) => {
                    self.pending = None;
                    self.connecting = None;
                    self.ended = Some(why);
                    self.exit_if_done(event_loop);
                }
                _ => {}
            }
            return;
        }
        let Some(view) = self.views.get_mut(n) else {
            return;
        };
        match event {
            Incoming::Frame {
                micros,
                keyframe,
                data,
            } => {
                view.show(keyframe, &data);
                // Taken: the host holds frames back while these lag.
                if view.acks {
                    view.tell(&ToHost::Received(micros));
                }
            }
            Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => {
                if !self.sound_on {
                    return;
                }
                self.sound = super::playback::Player::new(codec, rate, channels, &config)
                    .map_err(|e| log::warn!("viewer: no sound: {e:#}"))
                    .ok();
            }
            Incoming::Audio(data) => {
                if let Some(p) = self.sound.as_mut().filter(|_| self.sound_on) {
                    p.play(&data);
                }
            }
            Incoming::Pong(id) => {
                if let Some((sent, at)) = view.stats.ping
                    && sent == id
                {
                    view.stats.rtt = Some(at.elapsed());
                    view.stats.ping = None;
                    view.retitle();
                }
            }
            Incoming::Controllable(c) => {
                view.controllable = c;
                // For tests without anyone at the menu.
                if c && std::env::var_os("REMOTESYNC_REQUEST_CONTROL").is_some() {
                    view.tell(&ToHost::RequestControl);
                    view.requested = true;
                }
                view.retitle();
            }
            Incoming::Control(on) => {
                view.input = on;
                view.requested = false;
                view.retitle();
            }
            Incoming::OpenMenu => {
                if let Some(w) = view.window.clone() {
                    let at = super::menu::below_button(&w);
                    self.open_menu(event_loop, n, at);
                }
            }
            // Only ever to `CONNECTING`.
            Incoming::Ready(_) | Incoming::Failed(_) => {}
            Incoming::Decoded => {
                if let Some(w) = &view.window {
                    w.request_redraw();
                }
            }
            Incoming::Resized(width, height) => {
                view.size = (width, height);
                if let Some(s) = &mut view.screen {
                    s.picture(view.size);
                }
                if let Some(w) = &view.window {
                    fit_to(w, view.size);
                }
            }
            Incoming::Route(left) => {
                view.relay_ends = left.map(|s| Instant::now() + Duration::from_secs(u64::from(s)));
                view.retitle();
            }
            Incoming::Lost(why) => {
                // Closed here already, or waiting for its computer already.
                if view.open && !view.reconnecting {
                    view.reconnect(n, why);
                }
            }
            Incoming::Again(g) => {
                if view.open
                    && let Err(e) = view.resume(n, *g)
                {
                    self.ended = Some(format!("{e:#}"));
                    view.close();
                    self.exit_if_done(event_loop);
                }
            }
            Incoming::Ended(why) => {
                // Closed here already: nothing to say.
                if view.open {
                    self.ended = Some(why);
                    view.close();
                }
                self.exit_if_done(event_loop);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Through the relay, the titles count down each second; with the
        // statistics shown, they change each second, and a ping goes every
        // two.
        let mut counting = false;
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        for view in self.views.iter_mut() {
            let look = view.update_pointer(self.pointer_shown, now);
            wake = [wake, look].into_iter().flatten().min();
            if view.stats.on && view.open {
                view.stats.tick(now);
                if view.live && view.stats.next_ping.is_none_or(|t| t <= now) {
                    view.stats.seq += 1;
                    let id = view.stats.seq;
                    view.stats.ping = Some((id, now));
                    view.stats.next_ping = Some(now + Duration::from_secs(2));
                    view.tell(&ToHost::Ping(id));
                }
                view.retitle();
                counting = true;
            } else if view.relay_ends.is_some() {
                view.retitle();
                counting = true;
            }
        }
        if let Some(c) = &self.connecting {
            c.tick();
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + super::connecting::FRAME,
            ));
            return;
        }
        let count = counting.then(|| Instant::now() + Duration::from_secs(1));
        event_loop.set_control_flow(
            [wake, count]
                .into_iter()
                .flatten()
                .min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
        );
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let WindowEvent::ModifiersChanged(m) = &event {
            self.modifiers = m.state();
        }
        // The window while connecting: closed, the viewer gives up.
        if let Some(c) = self.connecting.as_mut().filter(|c| c.id() == id) {
            match event {
                WindowEvent::CloseRequested => {
                    self.connecting = None;
                    self.pending = None;
                    exit(event_loop);
                }
                WindowEvent::RedrawRequested => c.draw(),
                _ => {}
            }
            return;
        }
        // The session button's own window (Windows, X11).
        if let Some(n) = self
            .views
            .iter()
            .position(|v| v.button.as_ref().and_then(|b| b.id()) == Some(id))
        {
            match event {
                WindowEvent::RedrawRequested => {
                    if let Some(b) = self.views.get_mut(n).and_then(|v| v.button.as_mut()) {
                        b.draw();
                    }
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(w) = self.views.get(n).and_then(|v| v.window.clone()) {
                        let at = super::menu::below_button(&w);
                        self.open_menu(event_loop, n, at);
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(n) = self
            .views
            .iter()
            .position(|v| v.window.as_ref().is_some_and(|w| w.id() == id))
        else {
            return;
        };
        if let WindowEvent::KeyboardInput { event: key, .. } = &event
            && is_menu_shortcut(key, self.modifiers)
        {
            if let Some(w) = self.views.get(n).and_then(|v| v.window.clone()) {
                let at = super::menu::below_button(&w);
                self.open_menu(event_loop, n, at);
            }
            return;
        }
        let Some(view) = self.views.get_mut(n) else {
            return;
        };
        if let WindowEvent::CloseRequested = event {
            view.tell(&ToHost::End);
            view.close();
            self.exit_if_done(event_loop);
            return;
        }
        if let (WindowEvent::Resized(_), Some(b), Some(w)) = (&event, &view.button, &view.window) {
            b.place(w);
        }
        match (&event, &mut view.screen) {
            (WindowEvent::Resized(size), Some(s)) => s.resized(*size),
            (WindowEvent::RedrawRequested, Some(s)) => {
                let started = Instant::now();
                s.draw();
                let now = Instant::now();
                view.drawn.frame(now, false, 0, now - started);
            }
            _ => {}
        }
        view.track_pointer(&event, self.button_shown);
        view.input_event(event);
    }
}

/// Whether the window is maximized or fills the screen.
pub fn fills_screen(window: &Window) -> bool {
    window.fullscreen().is_some() || window.is_maximized()
}

/// Sizes the window for a picture of a new `size`. One that fills the screen
/// stays as it is: macOS would shrink its content, and Windows end its
/// maximized state.
fn fit_to(window: &Window, size: (u32, u32)) {
    if !fills_screen(window) {
        let _ = window.request_inner_size(fit_window(window.current_monitor(), size));
    }
}

/// The window for a picture of `size`: at most 90% of the screen, the
/// picture's shape kept.
fn fit_window(
    monitor: Option<winit::monitor::MonitorHandle>,
    size: (u32, u32),
) -> LogicalSize<f64> {
    let (w, h) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let fit = monitor
        .map(|m| {
            let s = m.size().to_logical::<f64>(m.scale_factor());
            f64::min(1.0, f64::min(s.width * 0.9 / w, s.height * 0.9 / h))
        })
        .unwrap_or(1.0);
    LogicalSize::new(w * fit, h * fit)
}

/// The key (USB HID usage) of a scan code of this system's.
fn usage(code: u32) -> Option<u16> {
    #[cfg(target_os = "macos")]
    return remotesync_input::keymap::from_mac(u16::try_from(code).ok()?);
    #[cfg(target_os = "linux")]
    return remotesync_input::keymap::from_evdev(u16::try_from(code).ok()?);
    #[cfg(windows)]
    {
        // Extended ones come with an E0 prefix. Pause is Num Lock's code
        // without it.
        let (scan, extended) = ((code & 0xFF) as u16, code & 0xFF00 == 0xE000);
        if (scan, extended) == (0x45, false) {
            return Some(0x48);
        }
        remotesync_input::keymap::from_pc_scan(scan, extended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_fits_the_window_in_its_own_shape() {
        assert_eq!(
            picture_rect((200, 100), (400, 400)),
            (0.0, 100.0, 400.0, 200.0),
            "bars above and below"
        );
        assert_eq!(
            picture_rect((200, 100), (400, 100)),
            (100.0, 0.0, 200.0, 100.0),
            "bars at the sides"
        );
    }

    /// Gives the window under the pointer the keyboard, as a window
    /// manager would.
    #[cfg(target_os = "linux")]
    fn focus_under_pointer() {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let at = conn.query_pointer(root).unwrap().reply().unwrap();
        conn.set_input_focus(InputFocus::PARENT, at.child, 0u32)
            .unwrap()
            .check()
            .unwrap();
    }

    /// Whether the pointer on the display shows nothing.
    #[cfg(target_os = "linux")]
    fn pointer_is_hidden() -> bool {
        use x11rb::protocol::xfixes::ConnectionExt as _;
        let (conn, _) = x11rb::connect(None).unwrap();
        conn.xfixes_query_version(5, 0).unwrap().reply().unwrap();
        let image = conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
        image.cursor_image.iter().all(|px| px >> 24 == 0)
    }

    /// On an Xvfb of its own: a host's pictures appear in the window, in
    /// their colour and shape, the window goes on with a new connection
    /// when one is lost, the pointer and keys go back, this device's pointer
    /// is hidden while pictures arrive, and the reason the host gives for
    /// ending is returned.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs Xvfb and GStreamer; run it alone (it sets DISPLAY)"]
    fn a_session_is_shown_and_controlled() {
        use super::super::{capture::Capture, encode::Encoder};
        use std::sync::Mutex;
        const DISPLAY: &str = ":96";
        struct Stop(std::process::Child);
        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _x = Stop(
            std::process::Command::new("Xvfb")
                .args([DISPLAY, "-screen", "0", "1000x800x24", "-nolisten", "tcp"])
                .spawn()
                .unwrap(),
        );
        // SAFETY: this test runs alone, before its threads start.
        unsafe {
            std::env::set_var("DISPLAY", DISPLAY);
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("WAYLAND_SOCKET");
        }
        let desk = (0..100)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(50));
                remotesync_input::open_x11(DISPLAY).ok()
            })
            .expect("Xvfb");

        // Two connections: the first is lost partway (the host restarted),
        // the window goes on with the second.
        let connection = || {
            let (reader, writer) = std::io::pipe().unwrap();
            let heard: Arc<Mutex<Vec<u8>>> = Arc::default();
            let sent = heard.clone();
            let conn = Connection {
                reader: Box::new(reader),
                send: Arc::new(move |b: &[u8]| {
                    sent.lock().unwrap().extend_from_slice(b);
                    Ok(())
                }),
            };
            (conn, writer, heard)
        };
        let (conn, first_writer, first_heard) = connection();
        let (second, mut writer, heard) = connection();
        let (first, second) = (Mutex::new(Some(conn)), Mutex::new(Some(second)));
        let tries = std::sync::atomic::AtomicU32::new(0);
        // The first session; then, lost, refused once (RemoteSync starting
        // again), then the second.
        let connect: Connect = Arc::new(move || {
            let held = match tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                0 => &first,
                1 => bail!("not yet"),
                _ => &second,
            };
            held.lock()
                .unwrap()
                .take()
                .ok_or_else(|| anyhow::anyhow!("only two"))
        });
        let hello = Hello {
            codecs: vec![wire::Codec::H264],
            max_width: 0,
            max_height: 0,
            fps: 30,
            kbps: 2000,
            control: true,
            audio: vec![],
            display: (0, 0),
            monitor: None,
            audio_kbps: 0,
            acks: false,
        };
        let host = std::thread::spawn(move || {
            use std::io::Write;
            let granted = ToViewer::Granted {
                codec: wire::Codec::H264,
                width: 1280,
                height: 720,
                input: true,
                platform: "linux".into(),
                monitor: 0,
                monitors: vec![],
                live: true,
                acks: false,
                fps_most: 0,
            };
            let mut first = Some(first_writer);
            let write = |w: &mut std::io::PipeWriter, m: &ToViewer| {
                w.write_all(&wire::frame(m).unwrap()).unwrap()
            };
            write(first.as_mut().unwrap(), &granted);
            let enc = Encoder::start((1280, 720), (1280, 720), 30, 4000).unwrap();
            let mut seen = None;
            for i in 0..90 {
                if i == 30 {
                    // Lost: the second connection's session starts afresh.
                    first = None;
                    write(&mut writer, &granted);
                    enc.keyframe();
                }
                enc.push([20u8, 100, 200, 0].repeat(1280 * 720)).unwrap();
                std::thread::sleep(Duration::from_millis(33));
                while let Some(f) = enc.next(Duration::ZERO).unwrap() {
                    let frame = ToViewer::Frame {
                        micros: f.micros,
                        keyframe: f.keyframe,
                        data: f.data,
                    };
                    match &mut first {
                        Some(w) => write(w, &frame),
                        None => write(&mut writer, &frame),
                    }
                }
                match i {
                    60 => {
                        let px = Capture::open(None, 30).unwrap().grab().unwrap();
                        // The middle of the window (900×506 at 60, 60: 90% of
                        // the screen's width).
                        let at = (313 * 1000 + 510) * 4;
                        seen = Some([px[at], px[at + 1], px[at + 2]]);
                        desk.warp(60 + 225, 60 + 253).unwrap();
                        focus_under_pointer();
                    }
                    65 => assert!(pointer_is_hidden(), "the picture has the host's"),
                    75 => {
                        // The frames sent so far are shown first.
                        std::thread::sleep(Duration::from_millis(200));
                        desk.warp(60 + 325, 60 + 253).unwrap();
                        std::thread::sleep(Duration::from_millis(200));
                        assert!(pointer_is_hidden(), "a picture may still come");
                        std::thread::sleep(Duration::from_millis(600));
                        assert!(!pointer_is_hidden(), "the picture stands still");
                    }
                    80 => assert!(pointer_is_hidden(), "pictures come again"),
                    70 => {
                        for down in [true, false] {
                            let button = remotesync_input::Button::Left;
                            desk.inject(&remotesync_input::Event::Button { button, down })
                                .unwrap();
                            let key = remotesync_input::Event::Key { usage: 0x04, down };
                            desk.inject(&key).unwrap();
                        }
                    }
                    _ => {}
                }
            }
            write(&mut writer, &ToViewer::Ended("done here".into()));
            seen.unwrap()
        });
        let ended = run("RemoteSync: host@ann", hello, connect);
        assert_eq!(format!("{:#}", ended.unwrap_err()), "done here");
        let px = host.join().unwrap();
        for (got, want) in px.iter().zip([20i32, 100, 200]) {
            assert!((i32::from(*got) - want).abs() <= 12, "the picture: {px:?}");
        }
        let first: Hello = wire::read(&mut first_heard.lock().unwrap().as_slice()).unwrap();
        assert_eq!(first.monitor, None);
        let heard = heard.lock().unwrap().clone();
        let mut r = heard.as_slice();
        let again: Hello = wire::read(&mut r).unwrap();
        assert_eq!(again.monitor, Some(0), "the same monitor again");
        let mut said = Vec::new();
        while let Ok(m) = wire::read::<ToHost>(&mut r) {
            said.push(m);
        }
        println!("{said:?}");
        assert!(said.iter().any(|m| matches!(m, ToHost::Pointer { x, y }
            if (x - 0.25).abs() < 0.01 && (y - 0.5).abs() < 0.01)));
        for down in [true, false] {
            let button = remotesync_input::Button::Left;
            assert!(
                said.contains(&ToHost::Input(remotesync_input::Event::Button {
                    button,
                    down
                }))
            );
            assert!(said.contains(&ToHost::Input(remotesync_input::Event::Key {
                usage: 0x04,
                down
            })));
        }
    }
}
