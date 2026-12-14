//! Keyboard and mouse sharing: one computer's keyboard and mouse used on
//! the account's other devices, arranged around its screen the way a
//! system's display settings arrange monitors. Each device is a rectangle
//! the size of its screen, placed anywhere flush against the others; the
//! pointer crosses wherever two of them touch, at the same point. The
//! clipboard's text follows. Modelled on Deskflow's behaviour (no code or
//! protocol of its own).
//!
//! The account's own devices only, never collaborators', and only over
//! direct paths (LAN, or hole-punched): never through the relay.
//!
//! - The sharing side owns the arrangement ([`KeyboardMouse::screens`]):
//!   a watcher thread polls the pointer; at an edge with a screen beyond it
//!   it takes the keyboard and mouse ([`remotesync_input::Desktop::capture`])
//!   and streams what they do there. When the pointer reaches an edge over
//!   there, that device says where ([`ToSource::AtEdge`]) and the sharer
//!   decides where it goes next: back here, on to another device, or
//!   nowhere (no screen beyond that point).
//! - The receiving side: the `remotesync.input/1` service injects what
//!   arrives, if the user allowed it ([`KeyboardMouse::allow_control`]).
//!
//! On the wire: length-prefixed (u32 big-endian) postcard frames of
//! [`ToTarget`] and [`ToSource`], one stream per pair of devices.

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_input::{Bounds, Desktop, Event};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::Locked;
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use crate::transport::{Kind, PathProbe};

pub const SERVICE: &str = "remotesync.input/1";
/// How often the sharing side looks at the pointer.
const POLL: Duration = Duration::from_millis(8);
/// How often links to the arranged devices are (re)made.
const RELINK: Duration = Duration::from_secs(5);
/// Clipboard text larger than this doesn't follow the pointer.
const CLIPBOARD_MAX: usize = 1 << 20;
/// Frames larger than this are refused.
const FRAME_MAX: usize = 2 << 20;
/// Screens this close count as touching (layout units).
const TOUCH: i32 = 2;
/// A screen whose size isn't known yet.
pub const DEFAULT_SIZE: (i32, i32) = (1920, 1080);

/// A side of a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

const EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

impl Edge {
    /// Whether the local point (x, y) is on this edge of a `w`×`h` screen.
    fn holds(self, (w, h): (i32, i32), (x, y): (i32, i32)) -> bool {
        match self {
            Edge::Left => x <= 0,
            Edge::Right => x >= w - 1,
            Edge::Top => y <= 0,
            Edge::Bottom => y >= h - 1,
        }
    }

    /// Whether moving by (dx, dy) pushes out through this edge.
    fn outward(self, dx: i32, dy: i32) -> bool {
        match self {
            Edge::Left => dx < 0,
            Edge::Right => dx > 0,
            Edge::Top => dy < 0,
            Edge::Bottom => dy > 0,
        }
    }
}

/// A screen in the arrangement: where its top-left corner is, in layout
/// units (this computer's screen is at 0, 0), and its size, in its own
/// pointer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn contains_y(&self, y: i32) -> bool {
        (self.y..self.y + self.height).contains(&y)
    }
    fn contains_x(&self, x: i32) -> bool {
        (self.x..self.x + self.width).contains(&x)
    }
}

/// Where the pointer goes from `from` when it leaves through `edge` at the
/// local point `at`: the screen beyond (its key in `screens`) and the
/// local point it enters at, just inside its facing edge. None if no screen
/// touches that edge there.
fn crossing<K: Clone>(
    from: &Rect,
    edge: Edge,
    at: (i32, i32),
    screens: &[(K, Rect)],
) -> Option<(K, (i32, i32))> {
    let (gx, gy) = (from.x + at.0, from.y + at.1);
    screens.iter().find_map(|(k, r)| {
        let entry = match edge {
            Edge::Right if (r.x - (from.x + from.width)).abs() <= TOUCH && r.contains_y(gy) => {
                (1, gy - r.y)
            }
            Edge::Left if (r.x + r.width - from.x).abs() <= TOUCH && r.contains_y(gy) => {
                (r.width - 2, gy - r.y)
            }
            Edge::Bottom if (r.y - (from.y + from.height)).abs() <= TOUCH && r.contains_x(gx) => {
                (gx - r.x, 1)
            }
            Edge::Top if (r.y + r.height - from.y).abs() <= TOUCH && r.contains_x(gx) => {
                (gx - r.x, r.height - 2)
            }
            _ => return None,
        };
        Some((k.clone(), entry))
    })
}

/// The settings, in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyboardMouse {
    /// The account's other devices arranged around this screen (which is at
    /// 0, 0, its own size): this computer's keyboard and mouse go to them.
    #[serde(default)]
    pub screens: Vec<Screen>,
    /// Let the account's other devices use this computer with their
    /// keyboard and mouse.
    #[serde(default)]
    pub allow_control: bool,
    /// Scroll other devices in the "natural" direction (content follows
    /// the fingers), whatever this computer does for itself.
    #[serde(default)]
    pub natural_scrolling: bool,
}

/// An arranged device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    /// The device's ID.
    pub device: String,
    pub x: i32,
    pub y: i32,
    /// Its screen's size, as it last said ([`DEFAULT_SIZE`] until then).
    pub width: i32,
    pub height: i32,
}

impl Screen {
    fn rect(&self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// From the sharing side to the receiving one.
#[derive(Debug, Serialize, Deserialize)]
enum ToTarget {
    /// Input is now on the receiver, entering at the local point (x, y)
    /// (from its screen's top-left). The sharer's clipboard text comes
    /// along.
    Enter {
        x: i32,
        y: i32,
        clipboard: Option<String>,
    },
    Input(Event),
    /// Input left the receiver: release everything.
    Leave,
}

/// From the receiving side to the sharing one.
#[derive(Debug, Serialize, Deserialize)]
enum ToSource {
    /// Ready, with the size of the receiver's screen.
    Ready {
        width: i32,
        height: i32,
    },
    Refused(String),
    /// The pointer is pushing out through `edge`, at the local point
    /// (x, y); the receiver's clipboard text, if it changed since input
    /// came. Input stays until a [`ToTarget::Leave`].
    AtEdge {
        edge: Edge,
        x: i32,
        y: i32,
        clipboard: Option<String>,
    },
}

/// A link to an arranged device (the sharing side).
struct Link {
    tx: mpsc::UnboundedSender<ToTarget>,
    probe: PathProbe,
}

/// What the UI shows for an arranged device.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum LinkStatus {
    /// Not reachable now.
    Offline,
    /// `path`: the connection's kind as transfers report it ("QUIC",
    /// "TCP", "direct").
    Connected { path: String },
    /// Only reachable through the relay, which this doesn't use.
    RelayOnly,
    /// The device said no (sharing not allowed there, or it can't inject).
    Refused { why: String },
}

/// What's going on, for the UI.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// Why this computer can't share or receive input at all (e.g. a
    /// Wayland session), if so.
    pub unavailable: Option<String>,
    /// macOS permissions (true elsewhere).
    pub can_inject: bool,
    pub can_capture: bool,
    /// This computer's screen size.
    pub size: Option<(i32, i32)>,
    pub links: HashMap<String, LinkStatus>,
    /// The device this computer's keyboard and mouse are on now.
    pub controlling: Option<String>,
    /// The device whose keyboard and mouse are on this computer now.
    pub controlled_by: Option<String>,
}

/// Runtime state, on the node.
#[derive(Default)]
pub struct State {
    desktop: OnceLock<std::result::Result<Arc<dyn Desktop>, String>>,
    links: Mutex<HashMap<String, Link>>,
    status: Mutex<Status>,
    /// Messages from arranged devices for the watcher: (device, message).
    events: Mutex<Option<std_mpsc::Sender<(String, ToSource)>>>,
    started: std::sync::atomic::AtomicBool,
}

impl State {
    fn desktop(&self) -> std::result::Result<Arc<dyn Desktop>, String> {
        self.desktop
            .get_or_init(|| {
                remotesync_input::open()
                    .map(Arc::from)
                    .map_err(|e| format!("{e:#}"))
            })
            .clone()
    }
}

async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, v: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin, T: for<'a> Deserialize<'a>>(r: &mut R) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}

fn clipboard_to_send() -> Option<String> {
    remotesync_input::clipboard_text().filter(|t| !t.is_empty() && t.len() <= CLIPBOARD_MAX)
}

/// Where input is, on the sharing side.
enum Where {
    Here,
    /// On `device`, with the capture that keeps it from this desktop.
    Away {
        device: String,
        _capture: Box<dyn remotesync_input::Capture>,
    },
}

/// The key for this computer in the arrangement's lookups.
const ME: &str = "";

impl Node {
    /// Starts keyboard and mouse sharing: the receiving service, the links
    /// to arranged devices and the pointer watcher. Once per process.
    pub fn start_keyboard_mouse(self: &Arc<Self>) {
        if self
            .kvm
            .started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Both, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.receive_input(conn).await
                {
                    log::info!("keyboard and mouse: {e:#}");
                }
            }
        });
        {
            let mut st = self.kvm.status.locked();
            match self.kvm.desktop() {
                Ok(d) => {
                    let a = d.access();
                    st.can_inject = a.inject;
                    st.can_capture = a.capture;
                    st.size = d.bounds().ok().map(|b| (b.width, b.height));
                }
                Err(e) => st.unavailable = Some(e),
            }
        }
        let (tx, rx) = std_mpsc::channel();
        *self.kvm.events.locked() = Some(tx);
        let node = self.clone();
        self.rt.spawn(async move { node.keep_links().await });
        let node = self.clone();
        let _ = std::thread::Builder::new()
            .name("keyboard-mouse".into())
            .spawn(move || node.watch(rx));
    }

    /// Uses `desktop` for keyboard and mouse sharing instead of this
    /// computer's own (tests: a virtual display per node). Before
    /// [`Node::start_keyboard_mouse`]; false if it's too late.
    pub fn use_input_desktop(&self, desktop: Arc<dyn Desktop>) -> bool {
        self.kvm.desktop.set(Ok(desktop)).is_ok()
    }

    pub fn keyboard_mouse_status(&self) -> Status {
        let mut st = self.kvm.status.locked().clone();
        if let Ok(d) = self.kvm.desktop() {
            let a = d.access();
            st.can_inject = a.inject;
            st.can_capture = a.capture;
            if let Ok(b) = d.bounds() {
                st.size = Some((b.width, b.height));
            }
        }
        st
    }

    /// Asks the system for the permissions sharing needs (macOS).
    pub fn request_keyboard_mouse_access(&self) {
        if let Ok(d) = self.kvm.desktop() {
            d.request_access();
        }
    }

    /// Places `device`'s screen with its top-left at (x, y) in the
    /// arrangement, or takes it out (None).
    pub fn place_screen(&self, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        {
            let mut cfg = self.config.locked();
            if cfg.relation(device) != Some(crate::config::Relation::Device) {
                bail!("only this account's own devices can share a keyboard and mouse");
            }
            let screens = &mut cfg.keyboard_mouse.screens;
            match (at, screens.iter_mut().find(|s| s.device == device)) {
                (Some((x, y)), Some(s)) => {
                    s.x = x;
                    s.y = y;
                }
                (Some((x, y)), None) => screens.push(Screen {
                    device: device.to_string(),
                    x,
                    y,
                    width: DEFAULT_SIZE.0,
                    height: DEFAULT_SIZE.1,
                }),
                (None, _) => screens.retain(|s| s.device != device),
            }
        }
        self.save_config()?;
        if at.is_none() {
            self.kvm.links.locked().remove(device);
            self.kvm.status.locked().links.remove(device);
        }
        self.notify();
        Ok(())
    }

    pub fn set_keyboard_mouse_options(
        &self,
        allow_control: bool,
        natural_scrolling: bool,
    ) -> Result<()> {
        {
            let mut cfg = self.config.locked();
            cfg.keyboard_mouse.allow_control = allow_control;
            cfg.keyboard_mouse.natural_scrolling = natural_scrolling;
        }
        self.save_config()?;
        self.notify();
        Ok(())
    }

    fn set_link_status(&self, device: &str, s: LinkStatus) {
        let changed = self
            .kvm
            .status
            .locked()
            .links
            .insert(device.to_string(), s.clone())
            != Some(s);
        if changed {
            self.notify();
        }
    }

    /// Remembers an arranged device's screen size (it said so).
    fn learn_size(&self, device: &str, (width, height): (i32, i32)) {
        let changed = {
            let mut cfg = self.config.locked();
            match cfg
                .keyboard_mouse
                .screens
                .iter_mut()
                .find(|s| s.device == device)
            {
                Some(s) if (s.width, s.height) != (width, height) => {
                    s.width = width;
                    s.height = height;
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.save_config();
            self.notify();
        }
    }

    /// Keeps a link open to each arranged device while it's reachable
    /// directly.
    async fn keep_links(self: Arc<Self>) {
        loop {
            let devices: Vec<String> = self
                .config
                .locked()
                .keyboard_mouse
                .screens
                .iter()
                .map(|s| s.device.clone())
                .collect();
            for device in devices {
                let live = self
                    .kvm
                    .links
                    .locked()
                    .get(&device)
                    .is_some_and(|l| !l.tx.is_closed() && l.probe.kind() != Kind::Relay);
                if !live {
                    self.kvm.links.locked().remove(&device);
                    let node = self.clone();
                    tokio::spawn(async move { node.open_link(device).await });
                }
            }
            tokio::time::sleep(RELINK).await;
        }
    }

    async fn open_link(self: Arc<Self>, device: String) {
        let stream = match self.open_service(&device, SERVICE, Flow::Both).await {
            Ok(s) => s,
            Err(e) => {
                log::debug!("keyboard and mouse link to {device}: {e:#}");
                self.set_link_status(&device, LinkStatus::Offline);
                return;
            }
        };
        let probe = stream.probe();
        if probe.kind() == Kind::Relay {
            self.set_link_status(&device, LinkStatus::RelayOnly);
            return;
        }
        let (mut rd, mut wr) = tokio::io::split(stream);
        match read_frame::<_, ToSource>(&mut rd).await {
            Ok(ToSource::Ready { width, height }) => self.learn_size(&device, (width, height)),
            Ok(ToSource::Refused(why)) => {
                self.set_link_status(&device, LinkStatus::Refused { why });
                return;
            }
            Ok(other) => {
                log::debug!("keyboard and mouse: unexpected {other:?}");
                return;
            }
            Err(_) => {
                self.set_link_status(&device, LinkStatus::Offline);
                return;
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<ToTarget>();
        self.kvm.links.locked().insert(
            device.clone(),
            Link {
                tx,
                probe: probe.clone(),
            },
        );
        self.set_link_status(
            &device,
            LinkStatus::Connected {
                path: probe.kind().to_string(),
            },
        );
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if write_frame(&mut wr, &m).await.is_err() {
                    break;
                }
            }
        });
        while let Ok(m) = read_frame::<_, ToSource>(&mut rd).await {
            if let Some(tx) = self.kvm.events.locked().as_ref() {
                let _ = tx.send((device.clone(), m));
            }
        }
        writer.abort();
        self.kvm.links.locked().remove(&device);
        self.set_link_status(&device, LinkStatus::Offline);
    }

    fn send_to(&self, device: &str, m: ToTarget) -> bool {
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| l.tx.send(m).is_ok())
    }

    /// Whether `device` can take input now: linked, and not by the relay.
    fn reachable(&self, device: &str) -> bool {
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| !l.tx.is_closed() && l.probe.kind() != Kind::Relay)
    }

    /// The arrangement: this computer's screen (key [`ME`]) at 0, 0, and
    /// the arranged devices.
    fn arrangement(&self, me: (i32, i32)) -> Vec<(String, Rect)> {
        let mut all = vec![(
            ME.to_string(),
            Rect {
                x: 0,
                y: 0,
                width: me.0,
                height: me.1,
            },
        )];
        all.extend(
            self.config
                .locked()
                .keyboard_mouse
                .screens
                .iter()
                .map(|s| (s.device.clone(), s.rect())),
        );
        all
    }

    /// The sharing side: watches the pointer, moves input to the screen
    /// beyond the edge it reaches, and follows it from device to device.
    fn watch(self: Arc<Self>, events: std_mpsc::Receiver<(String, ToSource)>) {
        let Ok(desktop) = self.kvm.desktop() else {
            return;
        };
        // Where the capture sends input: the device it's on now.
        let target: Arc<Mutex<String>> = Arc::default();
        let mut now = Where::Here;
        let mut warned = false;
        loop {
            // Messages from the device input is on.
            while let Ok((device, m)) = events.try_recv() {
                let ToSource::AtEdge {
                    edge,
                    x,
                    y,
                    clipboard,
                } = m
                else {
                    continue;
                };
                if !matches!(&now, Where::Away { device: d, .. } if *d == device) {
                    continue;
                }
                let Ok(b) = desktop.bounds() else { continue };
                let all = self.arrangement((b.width, b.height));
                let Some(from) = all.iter().find(|(k, _)| *k == device).map(|e| e.1) else {
                    continue;
                };
                let beyond: Vec<(String, Rect)> = all
                    .into_iter()
                    .filter(|(k, _)| *k == ME || (*k != device && self.reachable(k)))
                    .collect();
                let Some((next, (ex, ey))) = crossing(&from, edge, (x, y), &beyond) else {
                    continue; // nothing beyond that point: input stays
                };
                self.send_to(&device, ToTarget::Leave);
                if let Some(text) = &clipboard {
                    remotesync_input::set_clipboard_text(text);
                }
                if next == ME {
                    now = Where::Here; // drops the capture: input is back
                    let _ = desktop.warp(b.x + ex, b.y + ey);
                    self.set_controlling(None);
                } else {
                    *target.locked() = next.clone();
                    let clipboard = clipboard.or_else(clipboard_to_send);
                    self.send_to(
                        &next,
                        ToTarget::Enter {
                            x: ex,
                            y: ey,
                            clipboard,
                        },
                    );
                    if let Where::Away { device, .. } = &mut now {
                        *device = next.clone();
                    }
                    self.set_controlling(Some(next));
                }
            }
            match &now {
                Where::Away { device, .. } => {
                    // The device went away: input comes back here.
                    if !self.kvm.links.locked().contains_key(device) {
                        now = Where::Here;
                        if let Ok(b) = desktop.bounds() {
                            let _ = desktop.warp(b.x + b.width / 2, b.y + b.height / 2);
                        }
                        self.set_controlling(None);
                    }
                }
                Where::Here => {
                    if let Some(w) = self.try_leave(&desktop, &target, &mut warned) {
                        now = w;
                    }
                }
            }
            std::thread::sleep(POLL);
        }
    }

    /// At an edge with a reachable screen beyond it: hands input over.
    fn try_leave(
        self: &Arc<Self>,
        desktop: &Arc<dyn Desktop>,
        target: &Arc<Mutex<String>>,
        warned: &mut bool,
    ) -> Option<Where> {
        let natural = {
            let cfg = self.config.locked();
            if cfg.keyboard_mouse.screens.is_empty() {
                return None;
            }
            cfg.keyboard_mouse.natural_scrolling
        };
        let b: Bounds = desktop.bounds().ok()?;
        let (px, py) = desktop.pointer().ok()?;
        let local = (px - b.x, py - b.y);
        let all = self.arrangement((b.width, b.height));
        let me = all.first()?.1;
        let others: Vec<(String, Rect)> = all
            .into_iter()
            .skip(1)
            .filter(|(k, _)| self.reachable(k))
            .collect();
        let (device, (ex, ey)) = EDGES
            .iter()
            .filter(|e| e.holds((b.width, b.height), local))
            .find_map(|&e| crossing(&me, e, local, &others))?;
        *target.locked() = device.clone();
        let capture = {
            let node = self.clone();
            let target = target.clone();
            desktop.capture(Box::new(move |e| {
                let e = match e {
                    Event::Wheel { dx, dy } if natural => Event::Wheel { dx: -dx, dy: -dy },
                    e => e,
                };
                let device = target.locked().clone();
                node.send_to(&device, ToTarget::Input(e));
            }))
        };
        let capture = match capture {
            Ok(c) => c,
            Err(e) => {
                if !*warned {
                    log::warn!("keyboard and mouse: {e:#}");
                    *warned = true;
                }
                return None;
            }
        };
        *warned = false;
        let entered = self.send_to(
            &device,
            ToTarget::Enter {
                x: ex,
                y: ey,
                clipboard: clipboard_to_send(),
            },
        );
        if !entered {
            return None; // dropping the capture gives input back
        }
        self.set_controlling(Some(device.clone()));
        Some(Where::Away {
            device,
            _capture: capture,
        })
    }

    fn set_controlling(&self, device: Option<String>) {
        self.kvm.status.locked().controlling = device;
        self.notify();
    }

    fn set_controlled_by(&self, device: Option<String>) {
        self.kvm.status.locked().controlled_by = device;
        self.notify();
    }

    /// The receiving side of one sharing device's link.
    async fn receive_input(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let (mut rd, mut wr) = tokio::io::split(conn.stream);
        let allowed = self.config.locked().keyboard_mouse.allow_control;
        let desktop = self.kvm.desktop();
        let refusal = match (&desktop, allowed) {
            (Err(e), _) => Some(e.clone()),
            (Ok(_), false) => Some("sharing a keyboard and mouse isn't turned on there".into()),
            (Ok(d), true) if !d.access().inject => {
                Some("RemoteSync isn't allowed to control that computer (Accessibility)".into())
            }
            _ => None,
        };
        if let Some(why) = refusal {
            write_frame(&mut wr, &ToSource::Refused(why)).await?;
            return Ok(());
        }
        let Ok(desktop) = desktop else {
            return Ok(());
        };
        let b = desktop.bounds()?;
        write_frame(
            &mut wr,
            &ToSource::Ready {
                width: b.width,
                height: b.height,
            },
        )
        .await?;

        // While input is here: the clipboard text it brought (to tell
        // whether it changed here), and the edge already reported (once
        // per push).
        let mut here: Option<Option<String>> = None;
        let mut reported: Option<Edge> = None;
        // The stream ends when the sharer goes away.
        while let Ok(m) = read_frame::<_, ToTarget>(&mut rd).await {
            match m {
                ToTarget::Enter { x, y, clipboard } => {
                    if let Some(text) = &clipboard {
                        remotesync_input::set_clipboard_text(text);
                    }
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(b) = d.bounds() {
                            let (x, y) = b.clamp(b.x + x, b.y + y);
                            let _ = d.warp(x, y);
                        }
                    })
                    .await;
                    here = Some(clipboard);
                    reported = None;
                    self.set_controlled_by(Some(device.clone()));
                }
                ToTarget::Input(e) => {
                    if here.is_none() {
                        continue;
                    }
                    let d = desktop.clone();
                    let (pos, bounds) =
                        tokio::task::spawn_blocking(move || (d.inject(&e), d.bounds())).await?;
                    let (Event::Motion { dx, dy }, Ok(pos), Ok(b)) = (e, pos, bounds) else {
                        continue;
                    };
                    let local = (pos.0 - b.x, pos.1 - b.y);
                    let size = (b.width, b.height);
                    let pushing = EDGES
                        .iter()
                        .copied()
                        .find(|e| e.holds(size, local) && e.outward(dx, dy));
                    match pushing {
                        Some(edge) if reported != Some(edge) => {
                            reported = Some(edge);
                            let brought = here.clone().flatten();
                            let clipboard =
                                clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                            write_frame(
                                &mut wr,
                                &ToSource::AtEdge {
                                    edge,
                                    x: local.0,
                                    y: local.1,
                                    clipboard,
                                },
                            )
                            .await?;
                        }
                        Some(_) => {}
                        None => {
                            if reported.is_some_and(|e| !e.holds(size, local)) {
                                reported = None;
                            }
                        }
                    }
                }
                ToTarget::Leave => {
                    here = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                }
            }
        }
        // Gone: let go of anything held.
        let d = desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        if self.kvm.status.locked().controlled_by.as_deref() == Some(device.as_str()) {
            self.set_controlled_by(None);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn edges() {
        let size = (1920, 1080);
        assert!(Edge::Right.holds(size, (1919, 500)));
        assert!(!Edge::Right.holds(size, (1918, 500)));
        assert!(Edge::Top.holds(size, (10, 0)));
        assert!(Edge::Left.outward(-3, 0));
        assert!(!Edge::Left.outward(3, 0));
    }

    #[test]
    fn crosses_where_screens_touch() {
        let me = r(0, 0, 1920, 1080);
        // A smaller screen to the right, its top 300 down.
        let screens = [("mac", r(1920, 300, 1440, 900))];
        // Leaving at y 500: enters 200 down its left edge.
        assert_eq!(
            crossing(&me, Edge::Right, (1919, 500), &screens),
            Some(("mac", (1, 200)))
        );
        // Above its top: nothing beyond there.
        assert_eq!(crossing(&me, Edge::Right, (1919, 100), &screens), None);
        // Nothing to the left.
        assert_eq!(crossing(&me, Edge::Left, (0, 500), &screens), None);
        // And back from it, at its left edge 650 down: 950 down here.
        let back = [("", me)];
        assert_eq!(
            crossing(&r(1920, 300, 1440, 900), Edge::Left, (0, 650), &back),
            Some(("", (1918, 950)))
        );
    }

    #[test]
    fn crosses_above_and_below_and_on_to_a_third() {
        let me = r(0, 0, 1920, 1080);
        let laptop = r(400, -800, 1280, 800);
        let screens = [("laptop", laptop), ("tablet", r(1680, -800, 1000, 700))];
        assert_eq!(
            crossing(&me, Edge::Top, (500, 0), &screens),
            Some(("laptop", (100, 798)))
        );
        // From the laptop's right edge on to the tablet beside it.
        assert_eq!(
            crossing(&laptop, Edge::Right, (1279, 100), &screens),
            Some(("tablet", (1, 100)))
        );
        // Below the laptop is this screen again.
        assert_eq!(
            crossing(&laptop, Edge::Bottom, (50, 799), &[("", me)]),
            Some(("", (450, 1)))
        );
    }

    #[test]
    fn settings_default_off() {
        let km: KeyboardMouse = toml::from_str("").unwrap_or_default();
        assert!(!km.allow_control);
        assert!(km.screens.is_empty());
    }
}
