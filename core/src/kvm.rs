//! Keyboard and mouse sharing: one computer's keyboard and mouse used on
//! the account's other devices, placed around its screen. Pushing the
//! pointer past an edge with a device there moves input to that device;
//! pushing it back past that device's facing edge returns it. The
//! clipboard's text follows. Modelled on Deskflow's behaviour (no code or
//! protocol of its own).
//!
//! The account's own devices only, never collaborators', and only over
//! direct paths (LAN, or hole-punched): never through the relay.
//!
//! - The sharing side (this computer's keyboard and mouse): a watcher
//!   thread polls the pointer; at an edge with a neighbour it takes the
//!   keyboard and mouse ([`remotesync_input::Desktop::capture`]) and streams
//!   what they do to the neighbour, until the neighbour says the pointer
//!   left it.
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
/// How often links to neighbours are (re)made.
const RELINK: Duration = Duration::from_secs(5);
/// Clipboard text larger than this doesn't follow the pointer.
const CLIPBOARD_MAX: usize = 1 << 20;
/// Frames larger than this are refused.
const FRAME_MAX: usize = 2 << 20;

/// A side of a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }

    /// Whether (x, y) is on this edge of `b`.
    fn holds(self, b: &Bounds, (x, y): (i32, i32)) -> bool {
        match self {
            Edge::Left => x <= b.x,
            Edge::Right => x >= b.right(),
            Edge::Top => y <= b.y,
            Edge::Bottom => y >= b.bottom(),
        }
    }

    /// How far along this edge (x, y) is, 0 to 1.
    fn along(self, b: &Bounds, (x, y): (i32, i32)) -> f32 {
        let f = match self {
            Edge::Left | Edge::Right => (y - b.y) as f32 / (b.height - 1).max(1) as f32,
            Edge::Top | Edge::Bottom => (x - b.x) as f32 / (b.width - 1).max(1) as f32,
        };
        f.clamp(0.0, 1.0)
    }

    /// The point `along` this edge, `inset` pixels inside it.
    fn point(self, b: &Bounds, along: f32, inset: i32) -> (i32, i32) {
        let on = |start: i32, len: i32| start + (along.clamp(0.0, 1.0) * (len - 1) as f32) as i32;
        match self {
            Edge::Left => (b.x + inset, on(b.y, b.height)),
            Edge::Right => (b.right() - inset, on(b.y, b.height)),
            Edge::Top => (on(b.x, b.width), b.y + inset),
            Edge::Bottom => (on(b.x, b.width), b.bottom() - inset),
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

/// The settings, in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyboardMouse {
    /// The account's other devices around this screen: this computer's
    /// keyboard and mouse move to them over these edges.
    #[serde(default)]
    pub neighbours: Vec<Neighbour>,
    /// Let the account's other devices use this computer with their
    /// keyboard and mouse.
    #[serde(default)]
    pub allow_control: bool,
    /// Scroll other devices in the "natural" direction (content follows
    /// the fingers), whatever this computer does for itself.
    #[serde(default)]
    pub natural_scrolling: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Neighbour {
    /// The device's ID.
    pub device: String,
    /// Which side of this screen it's on.
    pub edge: Edge,
}

/// From the sharing side to the receiving one.
#[derive(Debug, Serialize, Deserialize)]
enum ToTarget {
    /// The pointer crossed into the receiver's screen through its `edge`,
    /// `at` along it (0 to 1). The sharer's clipboard text comes along.
    Enter {
        edge: Edge,
        at: f32,
        clipboard: Option<String>,
    },
    Input(Event),
    /// Input goes back to the sharer (it gave up: release everything).
    Leave,
}

/// From the receiving side to the sharing one.
#[derive(Debug, Serialize, Deserialize)]
enum ToSource {
    Ready,
    Refused(String),
    /// The pointer left through the edge it came in by, `at` along it;
    /// the receiver's clipboard text, if it changed meanwhile.
    Left {
        at: f32,
        clipboard: Option<String>,
    },
}

/// A link to a neighbour (the sharing side).
struct Link {
    tx: mpsc::UnboundedSender<ToTarget>,
    probe: PathProbe,
}

/// What the UI shows for a neighbour.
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
    pub links: HashMap<String, LinkStatus>,
    /// The neighbour this computer's keyboard and mouse are on now.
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
    /// Messages from neighbours for the watcher: (device, message).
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

impl Node {
    /// Starts keyboard and mouse sharing: the receiving service, the links
    /// to neighbours and the pointer watcher. Once per process.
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
        }
        st
    }

    /// Asks the system for the permissions sharing needs (macOS).
    pub fn request_keyboard_mouse_access(&self) {
        if let Ok(d) = self.kvm.desktop() {
            d.request_access();
        }
    }

    /// Puts `device` on `edge` of this screen, or takes it off (None).
    pub fn set_neighbour(&self, device: &str, edge: Option<Edge>) -> Result<()> {
        {
            let mut cfg = self.config.locked();
            if cfg.relation(device) != Some(crate::config::Relation::Device) {
                bail!("only this account's own devices can share a keyboard and mouse");
            }
            let km = &mut cfg.keyboard_mouse;
            km.neighbours.retain(|n| n.device != device);
            if let Some(edge) = edge {
                // One device per edge.
                km.neighbours.retain(|n| n.edge != edge);
                km.neighbours.push(Neighbour {
                    device: device.to_string(),
                    edge,
                });
            }
        }
        self.save_config()?;
        self.kvm.links.locked().retain(|d, _| {
            self.config
                .locked()
                .keyboard_mouse
                .neighbours
                .iter()
                .any(|n| &n.device == d)
        });
        self.kvm.status.locked().links.remove(device);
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

    /// Keeps a link open to each neighbour while it's reachable directly.
    async fn keep_links(self: Arc<Self>) {
        loop {
            let neighbours: Vec<String> = self
                .config
                .locked()
                .keyboard_mouse
                .neighbours
                .iter()
                .map(|n| n.device.clone())
                .collect();
            for device in neighbours {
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
            Ok(ToSource::Ready) => {}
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

    /// The sharing side: watches the pointer, moves input to a neighbour at
    /// its edge, and takes it back when the neighbour says so.
    fn watch(self: Arc<Self>, events: std_mpsc::Receiver<(String, ToSource)>) {
        let Ok(desktop) = self.kvm.desktop() else {
            return;
        };
        // Where input is: here, or on a neighbour (with the capture that
        // keeps it from this desktop).
        struct Away {
            device: String,
            edge: Edge,
            _capture: Box<dyn remotesync_input::Capture>,
        }
        let mut away: Option<Away> = None;
        let mut warned = false;
        loop {
            // Messages from neighbours.
            while let Ok((device, m)) = events.try_recv() {
                if let ToSource::Left { at, clipboard } = m
                    && let Some(a) = away.as_ref().filter(|a| a.device == device)
                {
                    let edge = a.edge;
                    away = None; // drops the capture: input is back
                    if let Some(text) = clipboard {
                        remotesync_input::set_clipboard_text(&text);
                    }
                    if let Ok(b) = desktop.bounds() {
                        let (x, y) = edge.point(&b, at, 2);
                        let _ = desktop.warp(x, y);
                    }
                    self.set_controlling(None);
                }
            }
            match &away {
                Some(a) => {
                    // The neighbour went away: input comes back here.
                    if !self.kvm.links.locked().contains_key(&a.device) {
                        let edge = a.edge;
                        away = None;
                        if let Ok(b) = desktop.bounds() {
                            let (x, y) = edge.point(&b, 0.5, 2);
                            let _ = desktop.warp(x, y);
                        }
                        self.set_controlling(None);
                    }
                }
                None => {
                    if let Some(a) = self.try_leave(&desktop, &mut warned) {
                        away = Some(Away {
                            device: a.0,
                            edge: a.1,
                            _capture: a.2,
                        });
                    }
                }
            }
            std::thread::sleep(POLL);
        }
    }

    /// At an edge with a reachable neighbour: hands input over to it.
    #[allow(clippy::type_complexity)]
    fn try_leave(
        self: &Arc<Self>,
        desktop: &Arc<dyn Desktop>,
        warned: &mut bool,
    ) -> Option<(String, Edge, Box<dyn remotesync_input::Capture>)> {
        let (neighbours, natural) = {
            let cfg = self.config.locked();
            (
                cfg.keyboard_mouse.neighbours.clone(),
                cfg.keyboard_mouse.natural_scrolling,
            )
        };
        if neighbours.is_empty() {
            return None;
        }
        let b = desktop.bounds().ok()?;
        let p = desktop.pointer().ok()?;
        let n = neighbours.iter().find(|n| n.edge.holds(&b, p))?;
        {
            let links = self.kvm.links.locked();
            let link = links.get(&n.device)?;
            if link.probe.kind() == Kind::Relay {
                return None;
            }
        }
        let at = n.edge.along(&b, p);
        let device = n.device.clone();
        let capture = {
            let node = self.clone();
            let device = device.clone();
            desktop.capture(Box::new(move |e| {
                let e = match e {
                    Event::Wheel { dx, dy } if natural => Event::Wheel { dx: -dx, dy: -dy },
                    e => e,
                };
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
                edge: n.edge.opposite(),
                at,
                clipboard: clipboard_to_send(),
            },
        );
        if !entered {
            return None; // dropping the capture gives input back
        }
        self.set_controlling(Some(device.clone()));
        Some((device, n.edge, capture))
    }

    fn set_controlling(&self, device: Option<String>) {
        self.kvm.status.locked().controlling = device;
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
        write_frame(&mut wr, &ToSource::Ready).await?;

        // While input is here: the edge it came in by, and the clipboard
        // text it brought (to tell whether it changed here).
        let mut here: Option<(Edge, Option<String>)> = None;
        // The stream ends when the sharer goes away.
        while let Ok(m) = read_frame::<_, ToTarget>(&mut rd).await {
            match m {
                ToTarget::Enter {
                    edge,
                    at,
                    clipboard,
                } => {
                    if let Some(text) = &clipboard {
                        remotesync_input::set_clipboard_text(text);
                    }
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(b) = d.bounds() {
                            let (x, y) = edge.point(&b, at, 1);
                            let _ = d.warp(x, y);
                        }
                    })
                    .await;
                    here = Some((edge, clipboard));
                    self.kvm.status.locked().controlled_by = Some(device.clone());
                    self.notify();
                }
                ToTarget::Input(e) => {
                    let Some((edge, _)) = &here else {
                        continue;
                    };
                    let edge = *edge;
                    let d = desktop.clone();
                    let (pos, bounds) =
                        tokio::task::spawn_blocking(move || (d.inject(&e), d.bounds())).await?;
                    // Pushing out through the edge it came in by: back.
                    if let (Event::Motion { dx, dy }, Ok(pos), Ok(b)) = (e, pos, bounds)
                        && edge.holds(&b, pos)
                        && edge.outward(dx, dy)
                    {
                        let brought = here.take().and_then(|h| h.1);
                        let now = clipboard_to_send();
                        let clipboard = now.filter(|t| Some(t) != brought.as_ref());
                        let d = desktop.clone();
                        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                        write_frame(
                            &mut wr,
                            &ToSource::Left {
                                at: edge.along(&b, pos),
                                clipboard,
                            },
                        )
                        .await?;
                        self.kvm.status.locked().controlled_by = None;
                        self.notify();
                    }
                }
                ToTarget::Leave => {
                    here = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.kvm.status.locked().controlled_by = None;
                    self.notify();
                }
            }
        }
        // Gone: let go of anything held.
        let d = desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        if self.kvm.status.locked().controlled_by.as_deref() == Some(device.as_str()) {
            self.kvm.status.locked().controlled_by = None;
            self.notify();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: Bounds = Bounds {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn edges() {
        assert!(Edge::Right.holds(&B, (1919, 500)));
        assert!(!Edge::Right.holds(&B, (1918, 500)));
        assert!(Edge::Top.holds(&B, (10, 0)));
        assert_eq!(Edge::Left.opposite(), Edge::Right);
        assert!((Edge::Right.along(&B, (1919, 1079)) - 1.0).abs() < 1e-6);
        assert_eq!(Edge::Left.point(&B, 0.5, 1), (1, 539));
        assert_eq!(Edge::Bottom.point(&B, 0.0, 2), (0, 1077));
        assert!(Edge::Left.outward(-3, 0));
        assert!(!Edge::Left.outward(3, 0));
    }

    #[test]
    fn crossing_keeps_the_position_along_the_edge() {
        // Right edge of a 1920×1080 screen, a quarter down, onto the left
        // edge of a 1280×800 one: a quarter down there too.
        let small = Bounds {
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
        };
        let at = Edge::Right.along(&B, (1919, 270));
        let (x, y) = Edge::Right.opposite().point(&small, at, 1);
        assert_eq!(x, 1);
        assert!((y - 200).abs() <= 1, "{y}");
    }

    #[test]
    fn settings_default_off() {
        let km: KeyboardMouse = toml::from_str("").unwrap_or_default();
        assert!(!km.allow_control);
        assert!(km.neighbours.is_empty());
    }
}
