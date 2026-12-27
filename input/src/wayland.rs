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

mod capture;
mod outputs;
mod remote_desktop;
mod strips;
mod worker;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::remote_desktop::Axis;
use tokio::sync::mpsc;

use crate::{
    Access, Bounds, Button, Capture, Desktop, Event, Exit, around, confine, keymap, uinput,
};
use remote_desktop::token_path;
use worker::{Cmd, worker};

/// One wheel notch.
const NOTCH: i32 = 120;
/// libinput's pixels of smooth scrolling per wheel notch.
const PIXELS_PER_NOTCH: f32 = 15.0;

/// How long where input put the pointer counts as where it is: this
/// computer's own mouse moves it unseen.
const PLACED_FOR: Duration = Duration::from_secs(1);
/// Making the virtual keyboard and pointer is tried again after this.
const UINPUT_RETRY: Duration = Duration::from_secs(60);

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
