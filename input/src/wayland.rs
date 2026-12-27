//! Wayland: a program can't see or move the pointer, or take the keyboard
//! and mouse, by itself. The desktop's portals do it, with the user's
//! consent:
//!
//! - Receiving: the remote desktop portal (with screen casting, for the
//!   monitors to place the pointer on) injects. Its consent is remembered
//!   (a restore token), so it's asked once.
//! - Sharing: the input capture portal puts barriers where the pointer can
//!   leave ([`Desktop::set_exits`]); pressing against one hands input to
//!   this program, over libei, until it's released. Asked when the barriers
//!   are first set in each run (the portal can't remember it). Desktops
//!   without that portal (COSMIC, wlroots): edge strips instead
//!   ([`strips`]).
//!
//! With one monitor, input from elsewhere goes through a virtual keyboard
//! and pointer instead ([`uinput`]), where the system allows it: those
//! reach the lock screen, which the portal's input doesn't.
//!
//! The monitors' layout comes from the compositor (xdg-output), in the
//! same logical coordinates the portals use. Where the pointer is, is known
//! only while it's at a barrier, or while input injected here moves it:
//! this computer's own mouse moving it isn't seen.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::input_capture::{self as ic, InputCapture};
use ashpd::desktop::remote_desktop::{self as rd, Axis, DeviceType, KeyState, RemoteDesktop};
use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::mpsc;

use crate::{Access, Bounds, Button, Capture, Desktop, Event, Exit, Side, around, confine, keymap};

mod strips;
use crate::uinput;

/// One wheel notch.
const NOTCH: i32 = 120;
/// libinput's pixels of smooth scrolling per wheel notch.
const PIXELS_PER_NOTCH: f32 = 15.0;
/// Pressing against a barrier with nothing taking input (the device
/// beyond isn't reachable): let go after this.
const UNCLAIMED: Duration = Duration::from_millis(150);
/// How long where input put the pointer counts as where it is: this
/// computer's own mouse moves it unseen.
const PLACED_FOR: Duration = Duration::from_secs(1);
/// Making the virtual keyboard and pointer is tried again after this.
const UINPUT_RETRY: Duration = Duration::from_secs(60);
/// How often the monitors' layout is read again.
const OUTPUTS_EVERY: Duration = Duration::from_secs(3);

// evdev button codes.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

pub struct WaylandDesktop {
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Cmd>,
}

#[derive(Default)]
struct Shared {
    st: Mutex<St>,
}

impl Shared {
    fn st(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Default)]
struct St {
    /// The monitors, from xdg-output.
    outputs: Vec<Bounds>,

    // Receiving: the remote desktop portal.
    rd: Portal,
    /// The monitors the portal lets input go to: (PipeWire node, where).
    streams: Vec<(u32, Bounds)>,
    /// Where injected input put the pointer (None when none is coming in),
    /// and when.
    pos: Option<(i32, i32)>,
    placed: Option<Instant>,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
    /// Scrolling not yet a whole notch (x, y).
    wheel: (i32, i32),

    // Sharing: the input capture portal.
    ic: Portal,
    /// The barriers asked for last (set or not): asked again only when
    /// they change, or the user asks for access.
    exits: Option<Vec<Exit>>,
    /// The pointer pressing against a barrier: input is this program's.
    activation: Option<Activation>,
    /// Where captured input goes, while it's claimed.
    sink: Option<Box<dyn FnMut(Event) + Send>>,
    /// Edge strips, where the desktop has no input capture portal.
    strips: Option<Arc<strips::Strips>>,
    /// The compositor went away (the session ended).
    gone: bool,
    /// The virtual keyboard and pointer (one monitor only), preferred to
    /// the portal for input from elsewhere: it reaches the lock screen.
    uinput: Option<uinput::Uinput>,
    /// The monitor making them was last tried for, and when (tried again
    /// when that changes, or a while after failing).
    uinput_tried: Option<(Bounds, Instant)>,
}

impl St {
    /// The virtual devices for the monitors now: made for one monitor
    /// (again if it changed), dropped for several.
    fn sync_uinput(&mut self) {
        let one = match self.outputs.as_slice() {
            [one] => *one,
            _ => {
                if self.uinput.take().is_some() {
                    log::info!("wayland: several monitors: input through the portal");
                }
                self.uinput_tried = None;
                return;
            }
        };
        if self.uinput.as_ref().is_some_and(|u| u.monitor == one)
            || self
                .uinput_tried
                .is_some_and(|(m, t)| m == one && t.elapsed() < UINPUT_RETRY)
        {
            return;
        }
        let retry = self.uinput_tried.is_some_and(|(m, _)| m == one);
        self.uinput_tried = Some((one, Instant::now()));
        self.uinput = None;
        match uinput::Uinput::new(one) {
            Ok(u) => {
                log::info!("wayland: input through a virtual keyboard and pointer");
                self.uinput = Some(u);
            }
            Err(e) if !retry => log::info!(
                "wayland: no virtual keyboard and pointer ({e:#}): input through the portal"
            ),
            Err(_) => {}
        }
    }
}

#[derive(Default, Clone, PartialEq)]
enum Portal {
    #[default]
    Off,
    Starting,
    On,
    Failed(String),
}

struct Activation {
    id: Option<u32>,
    at: (i32, i32),
    since: Instant,
    claimed: bool,
}

enum Cmd {
    StartRemoteDesktop {
        ask: bool,
    },
    Motion {
        stream: u32,
        x: f64,
        y: f64,
    },
    Button {
        code: u32,
        down: bool,
    },
    Key {
        code: u32,
        down: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    ScrollSteps {
        axis: Axis,
        steps: i32,
    },
    Exits(Vec<Exit>),
    Release {
        id: Option<u32>,
        at: Option<(i32, i32)>,
    },
}

/// Where the remote desktop portal's restore token is kept.
fn token_path() -> Option<PathBuf> {
    Some(
        dirs_config()?
            .join("remotesync")
            .join("wayland-remote-desktop-token"),
    )
}

fn dirs_config() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

impl WaylandDesktop {
    pub fn open() -> Result<WaylandDesktop> {
        let outputs = outputs::read().context("reading the monitors from the compositor")?;
        let shared = Arc::new(Shared::default());
        {
            let mut st = shared.st();
            st.outputs = outputs;
            st.sync_uinput();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("wayland-input".into())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        // libei's events aren't Send: they stay on this thread.
                        Ok(rt) => tokio::task::LocalSet::new().block_on(&rt, worker(shared, rx)),
                        Err(e) => log::warn!("wayland input: {e}"),
                    }
                })?;
        }
        // The session ending closes the compositor's socket: noticed at
        // once by a connection that's otherwise idle.
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("wayland-alive".into())
                .spawn(move || {
                    let gone = match wayland_client::Connection::connect_to_env() {
                        Ok(conn) => {
                            let mut queue = conn.new_event_queue::<()>();
                            loop {
                                if let Err(e) = queue.blocking_dispatch(&mut ()) {
                                    break format!("{e}");
                                }
                            }
                        }
                        Err(e) => format!("{e}"),
                    };
                    log::warn!("wayland: the compositor went away ({gone})");
                    shared.st().gone = true;
                })?;
        }
        // Consent given before: start receiving without asking.
        if token_path().is_some_and(|p| p.exists()) {
            let _ = tx.send(Cmd::StartRemoteDesktop { ask: false });
        }
        Ok(WaylandDesktop { shared, tx })
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    /// The monitors input can be injected onto.
    fn stream_bounds(st: &St) -> Vec<Bounds> {
        st.streams.iter().map(|s| s.1).collect()
    }

    /// Each monitor as the compositor lays it out (where edges are looked
    /// for, and input comes in), with the portal stream input is placed
    /// through. The two can differ in scale (a portal may give a scaled
    /// monitor's stream in pixels): positions are kept in the layout's
    /// units and converted for the stream.
    fn targets(st: &St) -> Vec<(Bounds, u32, Bounds)> {
        if st.outputs.is_empty() || st.outputs.len() != st.streams.len() {
            return st.streams.iter().map(|&(n, b)| (b, n, b)).collect();
        }
        // The same monitors in the same order: by position.
        let mut outs = st.outputs.clone();
        outs.sort_by_key(|b| (b.x, b.y));
        let mut streams = st.streams.clone();
        streams.sort_by_key(|(_, b)| (b.x, b.y));
        outs.into_iter()
            .zip(streams)
            .map(|(o, (n, s))| (o, n, s))
            .collect()
    }

    /// Where the pointer can go: the monitors, in the layout's units.
    fn layout(st: &St) -> Vec<Bounds> {
        if st.uinput.is_some() {
            return st.outputs.clone();
        }
        Self::targets(st).into_iter().map(|t| t.0).collect()
    }

    /// Moves the pointer to (x, y) (onto the nearest monitor the portal
    /// allows).
    fn place(&self, st: &mut St, x: i32, y: i32) -> Result<(i32, i32)> {
        if let Some(u) = st.uinput.as_mut() {
            let (x, y) = u.monitor.clamp(x, y);
            u.place(x, y)?;
            st.pos = Some((x, y));
            st.placed = Some(Instant::now());
            return Ok((x, y));
        }
        if st.rd != Portal::On {
            bail!("permission to move the pointer has not been granted");
        }
        let Some((o, node, s)) = Self::targets(st).into_iter().min_by_key(|(o, _, _)| {
            let (cx, cy) = o.clamp(x, y);
            (cx - x).abs() + (cy - y).abs()
        }) else {
            bail!("no monitors to move the pointer on");
        };
        let (x, y) = o.clamp(x, y);
        st.pos = Some((x, y));
        st.placed = Some(Instant::now());
        let scale = |v: i32, from: i32, to: i32| v as f64 * to as f64 / from.max(1) as f64;
        self.send(Cmd::Motion {
            stream: node,
            x: scale(x - o.x, o.width, s.width),
            y: scale(y - o.y, o.height, s.height),
        });
        Ok((x, y))
    }
}

impl Desktop for WaylandDesktop {
    fn bounds(&self) -> Result<Bounds> {
        around(&self.displays()?).ok_or_else(|| anyhow!("no monitors"))
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        let st = self.shared.st();
        if !st.outputs.is_empty() {
            return Ok(st.outputs.clone());
        }
        let streams = Self::stream_bounds(&st);
        if streams.is_empty() {
            bail!("no monitors");
        }
        Ok(streams)
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        let st = self.shared.st();
        if let Some(a) = &st.activation {
            return Ok(a.at);
        }
        st.pos
            .filter(|_| st.placed.is_some_and(|t| t.elapsed() < PLACED_FOR))
            .ok_or_else(|| anyhow!("the position of the pointer is unknown"))
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        let mut st = self.shared.st();
        self.place(&mut st, x, y).map(|_| ())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        let mut st = self.shared.st();
        if st.rd != Portal::On && st.uinput.is_none() {
            bail!("permission to control this computer has not been granted");
        }
        let here = match st.pos {
            Some(p) => p,
            None => {
                // Input just arrived: start in the middle of the first
                // monitor (Enter warps to where it really comes in).
                let b = *Self::layout(&st)
                    .first()
                    .ok_or_else(|| anyhow!("no monitors"))?;
                (b.x + b.width / 2, b.y + b.height / 2)
            }
        };
        match *event {
            Event::Motion { dx, dy } => {
                let to = confine(&Self::layout(&st), here, (here.0 + dx, here.1 + dy));
                return self.place(&mut st, to.0, to.1);
            }
            Event::Button { button, down } => {
                let code = button_code(button);
                if down {
                    st.buttons.insert(code);
                } else {
                    st.buttons.remove(&code);
                }
                match st.uinput.as_mut() {
                    Some(u) => u.button(code, down)?,
                    None => self.send(Cmd::Button { code, down }),
                }
            }
            Event::Wheel { dx, dy, .. } if st.uinput.is_some() => {
                if let Some(u) = st.uinput.as_mut() {
                    u.wheel(dx, dy)?;
                }
            }
            Event::Wheel { dx, dy, trackpad } => {
                if trackpad {
                    // Smooth: Wayland's positive is down and right.
                    let k = PIXELS_PER_NOTCH as f64 / NOTCH as f64;
                    self.send(Cmd::Scroll {
                        dx: dx as f64 * k,
                        dy: -dy as f64 * k,
                    });
                } else {
                    st.wheel.0 += dx;
                    st.wheel.1 += dy;
                    let (nx, ny) = (st.wheel.0 / NOTCH, st.wheel.1 / NOTCH);
                    st.wheel.0 -= nx * NOTCH;
                    st.wheel.1 -= ny * NOTCH;
                    if ny != 0 {
                        self.send(Cmd::ScrollSteps {
                            axis: Axis::Vertical,
                            steps: -ny,
                        });
                    }
                    if nx != 0 {
                        self.send(Cmd::ScrollSteps {
                            axis: Axis::Horizontal,
                            steps: nx,
                        });
                    }
                }
            }
            Event::Key { usage, down } => {
                if let Some(code) = keymap::to_evdev(usage) {
                    let code = code as u32;
                    if down {
                        st.keys.insert(code);
                    } else {
                        st.keys.remove(&code);
                    }
                    match st.uinput.as_mut() {
                        Some(u) => u.key(code, down)?,
                        None => self.send(Cmd::Key { code, down }),
                    }
                }
            }
        }
        st.pos = Some(here);
        Ok(here)
    }

    fn release_all(&self) {
        let mut st = self.shared.st();
        let keys = std::mem::take(&mut st.keys);
        let buttons = std::mem::take(&mut st.buttons);
        match st.uinput.as_mut() {
            Some(u) => {
                for code in keys {
                    let _ = u.key(code, false);
                }
                for code in buttons {
                    let _ = u.button(code, false);
                }
            }
            None => {
                for code in keys {
                    self.send(Cmd::Key { code, down: false });
                }
                for code in buttons {
                    self.send(Cmd::Button { code, down: false });
                }
            }
        }
        st.wheel = (0, 0);
        st.pos = None;
    }

    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        let mut st = self.shared.st();
        let Some(a) = st.activation.as_mut().filter(|a| !a.claimed) else {
            bail!("the pointer is not at an edge");
        };
        a.claimed = true;
        let id = a.id;
        st.sink = Some(sink);
        let strips = st.strips.clone();
        drop(st);
        if let Some(s) = &strips {
            s.claim();
        }
        Ok(Box::new(WaylandCapture {
            shared: self.shared.clone(),
            tx: self.tx.clone(),
            id,
            at: None,
            strips,
        }))
    }

    fn access(&self) -> Access {
        let st = self.shared.st();
        Access {
            inject: st.rd == Portal::On || st.uinput.is_some(),
            capture: !matches!(st.ic, Portal::Failed(_)),
        }
    }

    fn request_access(&self) {
        let mut st = self.shared.st();
        if st.rd != Portal::On && st.rd != Portal::Starting {
            self.send(Cmd::StartRemoteDesktop { ask: true });
        }
        // Ask for the barriers again (it may have been refused).
        if let Some(exits) = st.exits.take() {
            self.send(Cmd::Exits(exits));
        }
    }

    fn alive(&self) -> bool {
        !self.shared.st().gone
    }

    fn locked(&self) -> bool {
        // The virtual devices reach the lock screen: input stays.
        self.shared.st().uinput.is_none() && crate::lock::is_locked()
    }

    fn set_exits(&self, exits: &[Exit]) {
        if self.shared.st().exits.as_deref() != Some(exits) {
            self.shared.st().exits = Some(exits.to_vec());
            self.send(Cmd::Exits(exits.to_vec()));
        }
    }
}

pub(crate) fn button_code(b: Button) -> u32 {
    match b {
        Button::Left => BTN_LEFT,
        Button::Right => BTN_RIGHT,
        Button::Middle => BTN_MIDDLE,
        Button::Back => BTN_SIDE,
        Button::Forward => BTN_EXTRA,
    }
}

fn button_from(code: u32) -> Option<Button> {
    Some(match code {
        BTN_LEFT => Button::Left,
        BTN_RIGHT => Button::Right,
        BTN_MIDDLE => Button::Middle,
        BTN_SIDE => Button::Back,
        BTN_EXTRA => Button::Forward,
        _ => return None,
    })
}

struct WaylandCapture {
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Cmd>,
    id: Option<u32>,
    at: Option<(i32, i32)>,
    strips: Option<Arc<strips::Strips>>,
}

impl Capture for WaylandCapture {
    fn release_to(&mut self, x: i32, y: i32) -> bool {
        self.at = Some((x, y));
        // Strips: the caller puts the pointer back (remote desktop portal).
        self.strips.is_none()
    }

    fn ended(&self) -> bool {
        // The compositor took input back (Deactivated, or the session
        // went away).
        !self
            .shared
            .st()
            .activation
            .as_ref()
            .is_some_and(|a| a.claimed && a.id == self.id)
    }
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        let ours = {
            let mut st = self.shared.st();
            st.sink = None;
            let ours = st.activation.as_ref().is_some_and(|a| a.id == self.id);
            if ours {
                st.activation = None;
            }
            ours
        };
        match &self.strips {
            // Let go before the caller moves the pointer (a locked pointer
            // wouldn't move).
            Some(s) => s.release(),
            None if ours => {
                let _ = self.tx.send(Cmd::Release {
                    id: self.id,
                    at: self.at,
                });
            }
            None => {}
        }
    }
}

/// The portal side, on its own thread: calls in order, and the input
/// capture session's signals and events.
async fn worker(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    let mut rd: Option<(RemoteDesktop, Session<RemoteDesktop>)> = None;
    let mut capture: Option<CaptureSession> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut outputs_read = Instant::now();
    loop {
        let cmd = tokio::select! {
            c = rx.recv() => match c {
                Some(c) => c,
                None => break,
            },
            _ = tick.tick() => {
                // An activation nobody took: let go.
                let stale = {
                    let mut st = shared.st();
                    match &st.activation {
                        Some(a) if !a.claimed && a.since.elapsed() > UNCLAIMED => {
                            st.activation.take().map(|a| a.id)
                        }
                        _ => None,
                    }
                };
                if let (Some(id), Some(c)) = (stale, &capture) {
                    c.release(id, None).await;
                }
                if outputs_read.elapsed() > OUTPUTS_EVERY {
                    outputs_read = Instant::now();
                    if let Ok(Ok(o)) = tokio::task::spawn_blocking(outputs::read).await
                        && !o.is_empty()
                    {
                        let mut st = shared.st();
                        st.outputs = o;
                        st.sync_uinput();
                    }
                }
                continue;
            }
        };
        match cmd {
            Cmd::StartRemoteDesktop { ask } => {
                if rd.is_some() {
                    continue;
                }
                shared.st().rd = Portal::Starting;
                match start_remote_desktop(ask).await {
                    Ok((proxy, session, streams)) => {
                        let mut st = shared.st();
                        // Both layouts: the portal's streams (where input
                        // is placed) and the compositor's monitors (where
                        // edges are looked for) must agree.
                        log::info!(
                            "wayland: remote desktop portal on: streams {:?}; monitors {:?}",
                            streams.iter().map(|s| s.1).collect::<Vec<_>>(),
                            st.outputs
                        );
                        st.rd = Portal::On;
                        st.streams = streams;
                        rd = Some((proxy, session));
                    }
                    Err(e) => {
                        log::warn!("wayland: remote desktop portal: {e:#}");
                        shared.st().rd = Portal::Failed(format!("{e:#}"));
                    }
                }
            }
            Cmd::Motion { stream, x, y } => {
                if let Some((p, s)) = &rd {
                    let _ = p
                        .notify_pointer_motion_absolute(s, stream, x, y, Default::default())
                        .await;
                }
            }
            Cmd::Button { code, down } => {
                if let Some((p, s)) = &rd {
                    let state = if down {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let _ = p
                        .notify_pointer_button(s, code as i32, state, Default::default())
                        .await;
                }
            }
            Cmd::Key { code, down } => {
                if let Some((p, s)) = &rd {
                    let state = if down {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let _ = p
                        .notify_keyboard_keycode(s, code as i32, state, Default::default())
                        .await;
                }
            }
            Cmd::Scroll { dx, dy } => {
                if let Some((p, s)) = &rd {
                    let _ = p
                        .notify_pointer_axis(s, dx, dy, rd::NotifyPointerAxisOptions::default())
                        .await;
                }
            }
            Cmd::ScrollSteps { axis, steps } => {
                if let Some((p, s)) = &rd {
                    let _ = p
                        .notify_pointer_axis_discrete(s, axis, steps, Default::default())
                        .await;
                }
            }
            Cmd::Exits(exits) => {
                {
                    let mut st = shared.st();
                    st.activation = None;
                    st.sink = None;
                }
                let strips = shared.st().strips.clone();
                if let Some(s) = strips {
                    s.set_exits(exits);
                    continue;
                }
                // One session for the run, its barriers changed in place:
                // a new session asks the user again (GNOME asks for each).
                if exits.is_empty() {
                    if let Some(c) = &capture {
                        c.pause().await;
                    }
                    shared.st().ic = Portal::Off;
                    continue;
                }
                if let Some(c) = &capture {
                    match c.set_barriers(&exits).await {
                        Ok(()) => {
                            shared.st().ic = Portal::On;
                            continue;
                        }
                        Err(e) => {
                            log::info!(
                                "wayland: input capture: new barriers: {e:#}; a new session"
                            );
                            if let Some(old) = capture.take() {
                                old.close().await;
                            }
                        }
                    }
                }
                shared.st().ic = Portal::Starting;
                match CaptureSession::start(&shared, &exits).await {
                    Ok(c) => {
                        shared.st().ic = Portal::On;
                        capture = Some(c);
                    }
                    Err(e) if no_portal(&e) => match strips::Strips::start(shared.clone()) {
                        Ok(s) => {
                            log::info!("wayland: no input capture portal: edge strips instead");
                            s.set_exits(exits);
                            let mut st = shared.st();
                            st.strips = Some(s);
                            st.ic = Portal::On;
                        }
                        Err(e2) => {
                            log::warn!(
                                "wayland: no input capture portal, and no edge strips: {e2:#}"
                            );
                            shared.st().ic = Portal::Failed(format!("{e2:#}"));
                        }
                    },
                    Err(e) => {
                        log::warn!("wayland: input capture portal: {e:#}");
                        shared.st().ic = Portal::Failed(format!("{e:#}"));
                    }
                }
            }
            Cmd::Release { id, at } => {
                if let Some(c) = &capture {
                    c.release(id, at).await;
                }
            }
        }
    }
}

/// Starts the remote desktop portal's session, with every monitor's
/// screen cast for placing the pointer. `ask`: the user asked; otherwise
/// only with consent remembered.
async fn start_remote_desktop(
    ask: bool,
) -> Result<(RemoteDesktop, Session<RemoteDesktop>, Vec<(u32, Bounds)>)> {
    let path = token_path();
    let token = path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if token.is_none() && !ask {
        bail!("permission has not been granted");
    }
    let proxy = RemoteDesktop::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy
        .select_devices(
            &session,
            rd::SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?
        .response()?;
    Screencast::new()
        .await?
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_multiple(true),
        )
        .await?
        .response()?;
    let started = proxy
        .start(&session, None, Default::default())
        .await?
        .response()?;
    if !started.devices().contains(DeviceType::POINTER) {
        bail!("permission to use the pointer was declined");
    }
    if let (Some(path), Some(t)) = (path, started.restore_token()) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, t);
    }
    let streams = started
        .streams()
        .iter()
        .filter_map(|s| {
            let (x, y) = s.position()?;
            let (width, height) = s.size()?;
            Some((
                s.pipe_wire_node_id(),
                Bounds {
                    x,
                    y,
                    width,
                    height,
                },
            ))
        })
        .collect::<Vec<_>>();
    if streams.is_empty() {
        bail!("no monitors were shared");
    }
    Ok((proxy, session, streams))
}

/// An input capture session with barriers set and enabled, and the tasks
/// following it.
struct CaptureSession {
    proxy: InputCapture,
    session: Session<InputCapture>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The monitors, as the portal's zones give them (where an activation
    /// puts the pointer); read again with each set of barriers.
    regions: Arc<std::sync::Mutex<Vec<Bounds>>>,
}

/// The monitors in the portal's zones.
fn regions_of(zones: &ic::Zones) -> Vec<Bounds> {
    zones
        .regions()
        .iter()
        .map(|r| Bounds {
            x: r.x_offset(),
            y: r.y_offset(),
            width: r.width() as i32,
            height: r.height() as i32,
        })
        .collect()
}

/// A barrier along each exit, numbered from 1.
fn barriers_of(exits: &[Exit]) -> Vec<ic::Barrier> {
    exits
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let id = NonZeroU32::new(i as u32 + 1)?;
            Some(ic::Barrier::new(id, barrier(e)))
        })
        .collect()
}

impl CaptureSession {
    /// Replaces the barriers (for the zones as they are now), and enables
    /// the session again; the user is not asked again.
    async fn set_barriers(&self, exits: &[Exit]) -> Result<()> {
        let _ = self.proxy.disable(&self.session, Default::default()).await;
        let zones = self
            .proxy
            .zones(&self.session, Default::default())
            .await?
            .response()?;
        *self.regions.lock().unwrap_or_else(|p| p.into_inner()) = regions_of(&zones);
        let barriers = barriers_of(exits);
        let set = self
            .proxy
            .set_pointer_barriers(
                &self.session,
                &barriers,
                zones.zone_set(),
                Default::default(),
            )
            .await?
            .response()?;
        if !set.failed_barriers().is_empty() {
            log::warn!("wayland: barriers refused: {:?}", set.failed_barriers());
        }
        self.proxy.enable(&self.session, Default::default()).await?;
        log::info!(
            "wayland: input capture barriers changed ({})",
            barriers.len()
        );
        Ok(())
    }

    /// No exits for now: the session stays, disabled.
    async fn pause(&self) {
        if let Err(e) = self.proxy.disable(&self.session, Default::default()).await {
            log::info!("wayland: input capture: disabling: {e}");
        }
    }

    async fn start(shared: &Arc<Shared>, exits: &[Exit]) -> Result<CaptureSession> {
        let proxy = InputCapture::new().await?;
        let (session, caps) = proxy
            .create_session(
                None,
                ic::CreateSessionOptions::default()
                    .set_capabilities(ic::Capabilities::KEYBOARD | ic::Capabilities::POINTER),
            )
            .await?;
        if !caps.contains(ic::Capabilities::POINTER) {
            bail!("permission to use the pointer was declined");
        }
        let zones = proxy
            .zones(&session, Default::default())
            .await?
            .response()?;
        let regions = Arc::new(std::sync::Mutex::new(regions_of(&zones)));
        let barriers = barriers_of(exits);
        let set = proxy
            .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
            .await?
            .response()?;
        if !set.failed_barriers().is_empty() {
            log::warn!(
                "wayland: barriers refused: {:?} of {:?}",
                set.failed_barriers(),
                barriers.iter().map(|b| b.position()).collect::<Vec<_>>()
            );
        }
        let fd = proxy.connect_to_eis(&session, Default::default()).await?;
        let context = ei::Context::new(UnixStream::from(fd))?;
        let (connection, events) = context
            .handshake_tokio("RemoteSync", ei::handshake::ContextType::Receiver)
            .await
            .map_err(|e| anyhow!("libei: {e:?}"))?;

        // The signals, each on its own proxy (a signal stream borrows its
        // proxy), subscribed before enabling.
        let mut tasks = Vec::new();
        let mut ready = Vec::new();
        {
            let shared = shared.clone();
            let regions = regions.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut activated) = p.receive_activated().await else {
                    return;
                };
                let _ = ok.send(());
                while let Some(a) = activated.next().await {
                    let Some((x, y)) = a.cursor_position() else {
                        continue;
                    };
                    let (x, y) = (x.round() as i32, y.round() as i32);
                    // Onto the monitor the barrier is on.
                    let regions = regions.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let at = regions
                        .iter()
                        .min_by_key(|r| {
                            let (cx, cy) = r.clamp(x, y);
                            (cx - x).abs() + (cy - y).abs()
                        })
                        .map(|r| r.clamp(x, y))
                        .unwrap_or((x, y));
                    shared.st().activation = Some(Activation {
                        id: a.activation_id(),
                        at,
                        since: Instant::now(),
                        claimed: false,
                    });
                }
            }));
        }
        {
            let shared = shared.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut deactivated) = p.receive_deactivated().await else {
                    return;
                };
                let _ = ok.send(());
                while let Some(d) = deactivated.next().await {
                    let mut st = shared.st();
                    if st
                        .activation
                        .as_ref()
                        .is_some_and(|a| a.id == d.activation_id())
                    {
                        st.activation = None;
                        st.sink = None;
                    }
                }
            }));
        }
        {
            // Disabled (e.g. the monitors changed): set up again on the
            // next barriers.
            let shared = shared.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut disabled) = p.receive_disabled().await else {
                    return;
                };
                let _ = ok.send(());
                if disabled.next().await.is_some() {
                    log::info!("wayland: input capture disabled by the desktop");
                    let mut st = shared.st();
                    st.activation = None;
                    st.sink = None;
                    st.exits = None;
                    st.ic = Portal::Off;
                }
            }));
        }
        {
            let shared = shared.clone();
            tasks.push(tokio::task::spawn_local(receive_events(
                shared, context, connection, events,
            )));
        }
        for r in ready {
            if r.await.is_err() {
                bail!("could not follow the input capture portal's signals");
            }
        }
        proxy.enable(&session, Default::default()).await?;
        log::info!("wayland: input capture on ({} barriers)", barriers.len());
        Ok(CaptureSession {
            proxy,
            session,
            tasks,
            regions,
        })
    }

    async fn release(&self, id: Option<u32>, at: Option<(i32, i32)>) {
        let mut o = ic::ReleaseOptions::default().set_activation_id(id);
        if let Some((x, y)) = at {
            o = o.set_cursor_position((x as f64, y as f64));
        }
        if let Err(e) = self.proxy.release(&self.session, o).await {
            log::info!("wayland: release: {e}");
        }
    }

    async fn close(self) {
        for t in &self.tasks {
            t.abort();
        }
        let _ = self.proxy.disable(&self.session, Default::default()).await;
        let _ = self.session.close().await;
    }
}

/// The desktop has no input capture portal at all (not refused).
fn no_portal(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("InputCapture")
        && (s.contains("No such interface") || s.contains("UnknownInterface"))
}

/// The barrier along an exit, in the portal's terms: on the monitor's
/// edge, the right and bottom ones just past its last pixel.
fn barrier(e: &Exit) -> (i32, i32, i32, i32) {
    let d = &e.display;
    match e.side {
        Side::Left => (d.x, e.from, d.x, e.to),
        Side::Right => (d.x + d.width, e.from, d.x + d.width, e.to),
        Side::Top => (e.from, d.y, e.to, d.y),
        Side::Bottom => (e.from, d.y + d.height, e.to, d.y + d.height),
    }
}

/// Captured input, from libei, to the sink while input is claimed.
async fn receive_events(
    shared: Arc<Shared>,
    context: ei::Context,
    // Kept for as long as events come.
    _connection: reis::event::Connection,
    mut events: reis::tokio::EiConvertEventStream,
) {
    let mut motion = (0f32, 0f32);
    let mut smooth = (0f32, 0f32);
    let mut discrete = false;
    let mut keys_down = HashSet::new();
    while let Some(Ok(event)) = events.next().await {
        let out: Vec<Event> = match event {
            EiEvent::SeatAdded(s) => {
                s.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Scroll
                        | DeviceCapability::Button,
                );
                let _ = context.flush();
                continue;
            }
            EiEvent::PointerMotion(m) => {
                motion.0 += m.dx;
                motion.1 += m.dy;
                let (dx, dy) = (motion.0.trunc(), motion.1.trunc());
                motion.0 -= dx;
                motion.1 -= dy;
                if (dx, dy) == (0.0, 0.0) {
                    continue;
                }
                vec![Event::Motion {
                    dx: dx as i32,
                    dy: dy as i32,
                }]
            }
            EiEvent::Button(b) => {
                let Some(button) = button_from(b.button) else {
                    continue;
                };
                vec![Event::Button {
                    button,
                    down: b.state == ei::button::ButtonState::Press,
                }]
            }
            EiEvent::ScrollDiscrete(s) => {
                discrete = true;
                // libei: 120 a notch, positive down and right.
                vec![Event::Wheel {
                    dx: s.discrete_dx,
                    dy: -s.discrete_dy,
                    trackpad: false,
                }]
            }
            EiEvent::ScrollDelta(s) => {
                smooth.0 += s.dx;
                smooth.1 += s.dy;
                continue;
            }
            EiEvent::Frame(_) => {
                let s = std::mem::take(&mut smooth);
                let was_discrete = std::mem::take(&mut discrete);
                if was_discrete || s == (0.0, 0.0) {
                    continue;
                }
                // A wheel sends both; a trackpad, smooth scrolling alone.
                let k = NOTCH as f32 / PIXELS_PER_NOTCH;
                vec![Event::Wheel {
                    dx: (s.0 * k).round() as i32,
                    dy: (-s.1 * k).round() as i32,
                    trackpad: true,
                }]
            }
            EiEvent::KeyboardKey(k) => {
                let Some(usage) = u16::try_from(k.key).ok().and_then(keymap::from_evdev) else {
                    continue;
                };
                let down = k.state == ei::keyboard::KeyState::Press;
                if down && !keys_down.insert(usage) {
                    continue;
                }
                if !down {
                    keys_down.remove(&usage);
                }
                vec![Event::Key { usage, down }]
            }
            EiEvent::Disconnected(_) => break,
            _ => continue,
        };
        let mut st = shared.st();
        if !st.activation.as_ref().is_some_and(|a| a.claimed) {
            continue;
        }
        if let Some(sink) = st.sink.as_mut() {
            for e in out {
                sink(e);
            }
        }
    }
}

/// The monitors' layout, from the compositor (xdg-output's logical
/// positions and sizes: the coordinates the portals use).
mod outputs {
    use anyhow::{Context, Result};
    use wayland_client::protocol::{wl_output, wl_registry};
    use wayland_client::{Connection, Dispatch, QueueHandle};
    use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
    use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};

    use crate::Bounds;

    #[derive(Default)]
    struct State {
        outputs: Vec<wl_output::WlOutput>,
        manager: Option<ZxdgOutputManagerV1>,
        found: Vec<Bounds>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_output" => state
                        .outputs
                        .push(registry.bind(name, version.min(4), qh, ())),
                    "zxdg_output_manager_v1" => {
                        state.manager = Some(registry.bind(name, version.min(3), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, ()> for State {
        fn event(
            _: &mut Self,
            _: &wl_output::WlOutput,
            _: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZxdgOutputManagerV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &ZxdgOutputManagerV1,
            _: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZxdgOutputV1, usize> for State {
        fn event(
            state: &mut Self,
            _: &ZxdgOutputV1,
            event: zxdg_output_v1::Event,
            i: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let Some(b) = state.found.get_mut(*i) else {
                return;
            };
            match event {
                zxdg_output_v1::Event::LogicalPosition { x, y } => {
                    b.x = x;
                    b.y = y;
                }
                zxdg_output_v1::Event::LogicalSize { width, height } => {
                    b.width = width;
                    b.height = height;
                }
                _ => {}
            }
        }
    }

    pub fn read() -> Result<Vec<Bounds>> {
        let conn = Connection::connect_to_env().context("connecting to the compositor")?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        let manager = state
            .manager
            .clone()
            .context("the compositor does not say where its monitors are (no xdg-output)")?;
        let outputs = state.outputs.clone();
        state.found = vec![
            Bounds {
                x: 0,
                y: 0,
                width: 0,
                height: 0
            };
            outputs.len()
        ];
        let xdg: Vec<ZxdgOutputV1> = outputs
            .iter()
            .enumerate()
            .map(|(i, o)| manager.get_xdg_output(o, &qh, i))
            .collect();
        queue.roundtrip(&mut state)?;
        for x in xdg {
            x.destroy();
        }
        Ok(state
            .found
            .into_iter()
            .filter(|b| b.width > 0 && b.height > 0)
            .collect())
    }
}
