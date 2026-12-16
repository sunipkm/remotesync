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
//! The computer last touched is in charge. One whose keyboard and mouse are
//! elsewhere doesn't share its own: its edges lead nowhere. And touching
//! its own mouse while another's input is on it takes it back
//! ([`ToSource::TakenBack`]): the other lets go, and this computer is in
//! charge again.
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

mod awake;
mod layout;

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use remotesync_input::{Bounds, Desktop, Event, Exit, Side};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::Locked;
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use crate::transport::{Kind, PathProbe, Reach};

pub const SERVICE: &str = "remotesync.input/1";
/// How often the sharing side looks at the pointer.
const POLL: Duration = Duration::from_millis(8);
/// How often links to the arranged devices are (re)made.
const RELINK: Duration = Duration::from_secs(5);
/// A link that fell back to TCP tries UDP again this often (while no
/// input crosses it): UDP fails now and then, and comes back.
const UPGRADE_EVERY: Duration = Duration::from_secs(60);
/// Clipboard text larger than this doesn't follow the pointer.
const CLIPBOARD_MAX: usize = 1 << 20;
/// Frames larger than this are refused.
const FRAME_MAX: usize = 2 << 20;
/// Screens this close count as touching (layout units).
const TOUCH: i32 = 2;
/// How often the receiving side looks for its own mouse being used.
const TOUCH_CHECK: Duration = Duration::from_millis(25);
/// How long after injecting the pointer has to stay put to tell a touch
/// here from input still arriving (macOS posts asynchronously).
const SETTLE: Duration = Duration::from_millis(60);
/// Moved this far from where input left it: touched here (pixels).
const TOUCH_MOVE: i32 = 3;
/// How far inside the edge the pointer comes back when input is taken
/// back over there.
const HOME_INSET: i32 = 48;
/// After input crosses an edge, the pointer has to get this far from every
/// edge it could leave by before it can leave again (pixels).
const REARM: i32 = 10;
/// How often the places the pointer can leave are worked out again.
const EXITS_EVERY: Duration = Duration::from_millis(500);
/// How often a receiver with input on it says it's still there.
const ALIVE_EVERY: Duration = Duration::from_secs(1);
/// A sharer that hears nothing for this long from the device its input
/// is on takes it back.
const SILENT_FOR: Duration = Duration::from_secs(3);
/// A receiver that answers input arriving at once (newer ones: an `Alive`
/// right away) must answer within this; else input comes straight back.
const ENTER_ACK: Duration = Duration::from_millis(250);
/// After input came back from a device that didn't answer, its edges are
/// left alone this long (not swallowing the pointer again and again).
const COOL_DOWN: Duration = Duration::from_secs(5);
/// Ctrl, Shift, Alt and Super (Windows, Command) held together, either
/// side's: input comes back to this computer from wherever it is, whatever
/// the other side does (a locked screen there, a device that stopped
/// answering but stays connected).
const ESCAPE: u8 = 0b1111;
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
    /// Whether (x, y) is on this edge of the display `r`.
    fn holds(self, r: &Rect, (x, y): (i32, i32)) -> bool {
        match self {
            Edge::Left => x <= r.x,
            Edge::Right => x >= r.x + r.width - 1,
            Edge::Top => y <= r.y,
            Edge::Bottom => y >= r.y + r.height - 1,
        }
    }

    /// One step out through this edge from (x, y).
    fn beyond(self, (x, y): (i32, i32)) -> (i32, i32) {
        match self {
            Edge::Left => (x - 1, y),
            Edge::Right => (x + 1, y),
            Edge::Top => (x, y - 1),
            Edge::Bottom => (x, y + 1),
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

/// A display (monitor): its top-left corner and size, in pointer units.
/// Relative to its computer's desktop box (the box around its displays) in
/// [`Screen::displays`], or placed in the arrangement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn contains(&self, (x, y): (i32, i32)) -> bool {
        self.contains_x(x) && self.contains_y(y)
    }
    fn at(&self, (dx, dy): (i32, i32)) -> Rect {
        Rect {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }
    fn contains_y(&self, y: i32) -> bool {
        (self.y..self.y + self.height).contains(&y)
    }
    fn contains_x(&self, x: i32) -> bool {
        (self.x..self.x + self.width).contains(&x)
    }
}

/// Where the pointer goes when it leaves the display `from` through `edge`
/// at `at` (all in the arrangement's coordinates): the display beyond (its
/// key in `displays`) and the point it enters at, just inside that
/// display's facing edge. None if no display touches that edge there.
fn crossing<K: Clone>(
    from: &Rect,
    edge: Edge,
    (gx, gy): (i32, i32),
    displays: &[(K, Rect)],
) -> Option<(K, (i32, i32))> {
    displays.iter().find_map(|(k, r)| {
        let entry = match edge {
            Edge::Right if (r.x - (from.x + from.width)).abs() <= TOUCH && r.contains_y(gy) => {
                (r.x + 1, gy)
            }
            Edge::Left if (r.x + r.width - from.x).abs() <= TOUCH && r.contains_y(gy) => {
                (r.x + r.width - 2, gy)
            }
            Edge::Bottom if (r.y - (from.y + from.height)).abs() <= TOUCH && r.contains_x(gx) => {
                (gx, r.y + 1)
            }
            Edge::Top if (r.y + r.height - from.y).abs() <= TOUCH && r.contains_x(gx) => {
                (gx, r.y + r.height - 2)
            }
            _ => return None,
        };
        Some((k.clone(), entry))
    })
}

/// A computer's displays relative to the box around them, and that box.
/// Where the pointer can leave this computer: each stretch of one of
/// `mine`'s edges that one of `others` touches (arrangement coordinates,
/// this computer's desktop box at 0, 0), in desktop coordinates (`b`: the
/// desktop box).
fn exits(b: Bounds, mine: &[Rect], others: &[Rect]) -> Vec<Exit> {
    let mut out = Vec::new();
    for r in mine {
        let display = Bounds {
            x: b.x + r.x,
            y: b.y + r.y,
            width: r.width,
            height: r.height,
        };
        for d in others {
            // Overlap along an edge: (side, first, last), arrangement
            // coordinates.
            let vertical = (r.y.max(d.y), (r.y + r.height).min(d.y + d.height) - 1);
            let horizontal = (r.x.max(d.x), (r.x + r.width).min(d.x + d.width) - 1);
            let sides = [
                (
                    (d.x - (r.x + r.width)).abs() <= TOUCH,
                    Side::Right,
                    vertical,
                    b.y,
                ),
                (
                    (d.x + d.width - r.x).abs() <= TOUCH,
                    Side::Left,
                    vertical,
                    b.y,
                ),
                (
                    (d.y - (r.y + r.height)).abs() <= TOUCH,
                    Side::Bottom,
                    horizontal,
                    b.x,
                ),
                (
                    (d.y + d.height - r.y).abs() <= TOUCH,
                    Side::Top,
                    horizontal,
                    b.x,
                ),
            ];
            for (touching, side, (from, to), offset) in sides {
                if touching && from <= to {
                    let e = Exit {
                        display,
                        side,
                        from: from + offset,
                        to: to + offset,
                    };
                    if !out.contains(&e) {
                        out.push(e);
                    }
                }
            }
        }
    }
    out
}

/// The box around `displays` (relative to their computer's desktop box).
fn bounding(displays: &[Rect]) -> Option<Rect> {
    let x0 = displays.iter().map(|d| d.x).min()?;
    let y0 = displays.iter().map(|d| d.y).min()?;
    let x1 = displays.iter().map(|d| d.x + d.width).max()?;
    let y1 = displays.iter().map(|d| d.y + d.height).max()?;
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// A computer at `at` whose displays change from `old` to `new` (its real
/// monitors replacing a guess, say): how far to move it so that a right or
/// bottom edge that touched one of `others` still does. (A left or top
/// edge stays where it is anyway.)
fn keep_touching(at: (i32, i32), old: &[Rect], new: &[Rect], others: &[Rect]) -> (i32, i32) {
    let (Some(o), Some(n)) = (bounding(old), bounding(new)) else {
        return (0, 0);
    };
    let o = o.at(at);
    let n = n.at(at);
    let right = others.iter().any(|r| {
        (r.x - (o.x + o.width)).abs() <= TOUCH && r.y < o.y + o.height && o.y < r.y + r.height
    });
    let bottom = others.iter().any(|r| {
        (r.y - (o.y + o.height)).abs() <= TOUCH && r.x < o.x + o.width && o.x < r.x + r.width
    });
    (
        if right {
            (o.x + o.width) - (n.x + n.width)
        } else {
            0
        },
        if bottom {
            (o.y + o.height) - (n.y + n.height)
        } else {
            0
        },
    )
}

/// Whether the pointer is within [`REARM`] of an edge of a display with
/// none of this computer's beyond (where it could leave). Unknown
/// (Wayland, away from the barriers): no.
fn near_outer_edge(desktop: &dyn Desktop) -> bool {
    let (Some((b, mine)), Ok((px, py))) = (local_displays(desktop), desktop.pointer()) else {
        return false;
    };
    let (x, y) = (px - b.x, py - b.y);
    let Some(on) = mine.iter().find(|d| d.contains((x, y))) else {
        return false;
    };
    EDGES.iter().any(|&e| {
        // How far from that edge, and the point on it.
        let (gap, at) = match e {
            Edge::Left => (x - on.x, (on.x, y)),
            Edge::Right => (on.x + on.width - 1 - x, (on.x + on.width - 1, y)),
            Edge::Top => (y - on.y, (x, on.y)),
            Edge::Bottom => (on.y + on.height - 1 - y, (x, on.y + on.height - 1)),
        };
        gap <= REARM && !mine.iter().any(|d| d.contains(e.beyond(at)))
    })
}

fn local_displays(desktop: &dyn Desktop) -> Option<(Bounds, Vec<Rect>)> {
    let displays = desktop.displays().ok()?;
    let b = remotesync_input::around(&displays)?;
    let local = displays
        .iter()
        .map(|d| Rect {
            x: d.x - b.x,
            y: d.y - b.y,
            width: d.width,
            height: d.height,
        })
        .collect();
    Some((b, local))
}

fn default_displays() -> Vec<Rect> {
    vec![Rect {
        x: 0,
        y: 0,
        width: DEFAULT_SIZE.0,
        height: DEFAULT_SIZE.1,
    }]
}

/// The settings, in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyboardMouse {
    /// Arrangements ("desks"): the account's other devices around this
    /// computer's screens (its desktop box at 0, 0), one per place it's
    /// used. The one whose devices are reachable directly is in use (see
    /// [`layout`]).
    #[serde(default)]
    pub desks: Vec<Desk>,
    /// Before desks, the one arrangement: moved into a desk when read.
    #[serde(default, skip_serializing)]
    pub screens: Vec<Screen>,
    /// Let the account's other devices use this computer with their
    /// keyboard and mouse.
    #[serde(default)]
    pub allow_control: bool,
    /// Scroll other devices in the "natural" direction (content follows
    /// the fingers), whatever this computer does for itself.
    #[serde(default, alias = "natural_scrolling")]
    pub natural_scrolling_mouse: bool,
    /// The same for a trackpad's scrolling.
    #[serde(default)]
    pub natural_scrolling_trackpad: bool,
    /// Don't keep this screen on while another device at the desk is used
    /// (see `kvm/awake.rs`; on unless this is set).
    #[serde(default)]
    pub let_screens_sleep: bool,
    /// Before desks: the one arrangement's version (moved into its desk).
    #[serde(default, skip_serializing)]
    pub layout_version: u64,
    #[serde(default, skip_serializing)]
    pub layout_by: String,
}

/// One arrangement: the devices used together in one place, around this
/// computer. Shared with them (see [`layout`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Desk {
    pub id: String,
    /// When it was last changed (Unix milliseconds; 0: never) and on which
    /// device: the latest change wins.
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub by: String,
    /// Devices taken out of it, so the change still reaches them.
    #[serde(default)]
    pub left: Vec<String>,
    /// When it was last the one in use here (Unix milliseconds; here only).
    #[serde(default)]
    pub used: u64,
    #[serde(default)]
    pub screens: Vec<Screen>,
}

/// An arranged device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    /// The device's ID.
    pub device: String,
    /// Where its desktop box's top-left corner is in the arrangement.
    pub x: i32,
    pub y: i32,
    /// Its displays, relative to its desktop box, as it last said (one
    /// [`DEFAULT_SIZE`] display until then).
    #[serde(default = "default_displays")]
    pub displays: Vec<Rect>,
}

/// From the sharing side to the receiving one.
#[derive(Debug, Serialize, Deserialize)]
enum ToTarget {
    /// Input is now on the receiver, entering at (x, y) from its desktop
    /// box's top-left. The sharer's clipboard text comes along.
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
    /// Ready, with the receiver's displays (relative to its desktop box).
    Ready {
        displays: Vec<Rect>,
    },
    Refused(String),
    /// The pointer is pushing out through `edge` of a display with nothing
    /// of the receiver's beyond, at (x, y) from its desktop box's top-left;
    /// the receiver's clipboard text, if it changed since input came. Input
    /// stays until a [`ToTarget::Leave`].
    AtEdge {
        edge: Edge,
        x: i32,
        y: i32,
        clipboard: Option<String>,
    },
    /// The receiver's own mouse was used: it let go of everything, and
    /// input belongs there now. Its clipboard text, if it changed since
    /// input came.
    TakenBack {
        clipboard: Option<String>,
    },
    /// Still here, with input on it: sent every [`ALIVE_EVERY`] while
    /// it is. A sharer that stops hearing from it takes its keyboard and
    /// mouse back (it quit, slept or lost the network).
    Alive,
}

/// A link to an arranged device (the sharing side).
struct Link {
    tx: mpsc::UnboundedSender<ToTarget>,
    probe: PathProbe,
    /// Which link this is (a newer one may replace it).
    id: u64,
}

/// What the UI shows for an arranged device.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum LinkStatus {
    /// Not reachable now.
    Offline,
    /// `path`: where the device is ("local": the only kind used).
    Connected { path: String },
    /// Only reachable through the relay, which this doesn't use.
    RelayOnly,
    /// Reachable, but not on a local network (a VPN's counts): keyboard
    /// and mouse sharing is for devices used together.
    NotLocal,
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
    /// This computer's displays, relative to its desktop box.
    pub displays: Vec<Rect>,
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
    /// Devices a link is being made to (one attempt at a time each: a
    /// slow one finishing after a newer one must not undo it).
    linking: Mutex<std::collections::HashSet<String>>,
    status: Mutex<Status>,
    /// The last failure logged for each arranged device (each is logged
    /// once, not every few seconds).
    failures: Mutex<HashMap<String, String>>,
    /// Messages from arranged devices for the watcher: (device, message).
    events: Mutex<Option<std_mpsc::Sender<(String, ToSource)>>>,
    started: std::sync::atomic::AtomicBool,
    /// When each arranged device was last heard from (the sharing side).
    heard: Mutex<HashMap<String, Instant>>,
    /// When input was handed to a device, until it answers.
    entered: Mutex<HashMap<String, Instant>>,
    /// Devices that answered input arriving at once (see [`ENTER_ACK`]).
    quick: Mutex<std::collections::HashSet<String>>,
    /// Devices left alone until then (see [`COOL_DOWN`]).
    cool: Mutex<HashMap<String, Instant>>,
    /// Each device's displays as it last said (said once per link, so a
    /// device added to a desk while linked takes them from here).
    said: Mutex<HashMap<String, Vec<Rect>>>,
    /// When a TCP link last tried UDP (see [`UPGRADE_EVERY`]), and the
    /// tries under way (a link's own task holds `linking` while it's up).
    upgrade_tried: Mutex<HashMap<String, Instant>>,
    upgrading: Mutex<std::collections::HashSet<String>>,
    /// Screens on while the desk is in use (see `kvm/awake.rs`).
    awake: awake::State,
    next_link: std::sync::atomic::AtomicU64,
    /// The escape keys were pressed while this computer's input was
    /// elsewhere (see [`ESCAPE`]): it comes back.
    escape: std::sync::atomic::AtomicBool,
    /// The arrangement changed here: send it to the other devices.
    layout_changed: tokio::sync::Notify,
    /// The desk in use (its ID), if any.
    active: Mutex<Option<String>>,
    /// Keys pressed while this computer's input is elsewhere (logged when
    /// it comes back: with the other side's count, it shows where typing
    /// went).
    keys_sent: std::sync::atomic::AtomicU32,
    /// Set when RemoteSync quits: input goes back where it belongs first.
    quit: tokio::sync::watch::Sender<bool>,
    /// Receiving links still open, and whether the watcher has given this
    /// computer's input back (for [`Node::stop_keyboard_mouse`] to wait on).
    receiving: std::sync::atomic::AtomicUsize,
    released: std::sync::atomic::AtomicBool,
}

impl State {
    /// Whether the desktop opened here still works: not opened (yet), or
    /// opened and its session still there.
    fn desktop_working(&self) -> bool {
        match self.desktop.get() {
            None => true,
            Some(Ok(d)) => d.alive(),
            Some(Err(_)) => false,
        }
    }

    fn desktop(&self) -> std::result::Result<Arc<dyn Desktop>, String> {
        self.desktop
            .get_or_init(|| {
                // A service's node (Windows, session 0): the console's
                // desktop, through the console agent.
                if let Some(agent) = crate::console::agent_desktop() {
                    log::info!("keyboard and mouse: through the console agent");
                    return Ok(Arc::new(agent) as Arc<dyn Desktop>);
                }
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
    crate::console::clipboard_text().filter(|t| !t.is_empty() && t.len() <= CLIPBOARD_MAX)
}

/// Where input is, on the sharing side.
enum Where {
    Here,
    /// On `device`, with the capture that keeps it from this desktop;
    /// `home`: where the pointer comes back if input is taken back over
    /// there (just inside the edge it left by, desktop coordinates).
    Away {
        device: String,
        home: (i32, i32),
        capture: Box<dyn remotesync_input::Capture>,
    },
}

/// Input comes back here, with the pointer at `at` (desktop coordinates).
/// False if it wasn't away.
fn come_back(desktop: &Arc<dyn Desktop>, now: &mut Where, at: (i32, i32)) -> bool {
    let Where::Away { mut capture, .. } = std::mem::replace(now, Where::Here) else {
        return false;
    };
    // Where only the system can put the pointer back (Wayland), as it
    // lets go; elsewhere once the capture is dropped.
    let placed = capture.release_to(at.0, at.1);
    drop(capture);
    if !placed {
        let _ = desktop.warp(at.0, at.1);
    }
    true
}

/// The key for this computer in the arrangement's lookups.
const ME: &str = "";

impl Node {
    /// Whether keyboard and mouse sharing's desktop still works here (see
    /// `desktop.rs`: a daemon restarts for a new session otherwise).
    pub(crate) fn desktop_working(&self) -> bool {
        self.kvm.desktop_working()
    }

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
        // An arrangement from before desks becomes the first desk.
        let migrated = {
            let mut cfg = self.config.locked();
            layout::migrate(&mut cfg.keyboard_mouse, self.id())
        };
        if migrated {
            let _ = self.save_config();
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
        let me = Arc::downgrade(self);
        self.register_service(layout::SERVICE, Flow::Both, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.answer_layout(conn).await
                {
                    log::debug!("arrangement: {e:#}");
                }
            }
        });
        let node = self.clone();
        self.rt.spawn(async move { node.keep_layout().await });
        self.start_desk_awake();
        {
            let mut st = self.kvm.status.locked();
            match self.kvm.desktop() {
                Ok(d) => {
                    let a = d.access();
                    st.can_inject = a.inject;
                    st.can_capture = a.capture;
                    st.displays = local_displays(d.as_ref()).map(|l| l.1).unwrap_or_default();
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

    /// Before quitting: tells every linked device. One whose keyboard and
    /// mouse are on this computer gets them back at once (as if touched),
    /// and if this computer's are on another, that one lets go of
    /// everything held and they come back here. Waits briefly for that to
    /// go out. (A crash or lost network can't say so: the other side
    /// notices the silence instead.)
    pub fn stop_keyboard_mouse(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        if !self.kvm.started.load(SeqCst) {
            return;
        }
        self.kvm.quit.send_replace(true);
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline
            && (self.kvm.receiving.load(SeqCst) > 0 || !self.kvm.released.load(SeqCst))
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Let the last messages leave before the process does.
        std::thread::sleep(Duration::from_millis(100));
    }

    /// Asleep: input goes back where it belongs, links end, and none are
    /// made again until awake (see `sleep.rs`).
    pub(crate) fn pause_keyboard_mouse(&self, paused: bool) {
        self.kvm.quit.send_replace(paused);
        if paused {
            self.kvm.links.locked().clear();
        } else {
            self.kvm
                .released
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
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
            if let Some((_, displays)) = local_displays(d.as_ref()) {
                st.displays = displays;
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

    /// Places `device`'s desktop box with its top-left at (x, y) in the
    /// desk in use, or takes it out (None). With no desk in use: the one it
    /// was last used in, or a new one.
    pub fn place_screen(&self, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        {
            let mut cfg = self.config.locked();
            if cfg.relation(device) != Some(crate::config::Relation::Device) {
                bail!("only this account's own devices can share a keyboard and mouse");
            }
            let active = self.kvm.active.locked().clone();
            let km = &mut cfg.keyboard_mouse;
            // Its displays as known: as it said them on its link, else as
            // another desk has them; the placeholder only if neither.
            let known = self.kvm.said.locked().get(device).cloned().or_else(|| {
                km.desks
                    .iter()
                    .flat_map(|d| d.screens.iter())
                    .find(|s| s.device == device && s.displays != default_displays())
                    .map(|s| s.displays.clone())
            });
            let id = layout::desk_for(km, active.as_deref(), device, at.is_some(), self.id());
            let Some(id) = id else {
                return Ok(()); // taking out what isn't arranged
            };
            let desk = km
                .desks
                .iter_mut()
                .find(|d| d.id == id)
                .ok_or_else(|| anyhow::anyhow!("no such arrangement"))?;
            match (at, desk.screens.iter_mut().find(|s| s.device == device)) {
                (Some((x, y)), Some(s)) => {
                    s.x = x;
                    s.y = y;
                    if s.displays == default_displays()
                        && let Some(k) = known
                    {
                        s.displays = k;
                    }
                }
                (Some((x, y)), None) => {
                    desk.left.retain(|d| d != device);
                    desk.screens.push(Screen {
                        device: device.to_string(),
                        x,
                        y,
                        displays: known.unwrap_or_else(default_displays),
                    });
                }
                (None, _) => {
                    desk.screens.retain(|s| s.device != device);
                    if !desk.left.iter().any(|d| d == device) {
                        desk.left.push(device.to_string());
                    }
                }
            }
            self.layout_edited(desk);
            *self.kvm.active.locked() = Some(id);
        }
        self.save_config()?;
        self.forget_unarranged();
        self.notify();
        Ok(())
    }

    /// Keep this screen on while another device at the desk is used (or
    /// let it sleep on its own timer).
    pub fn set_keep_screens_on(&self, on: bool) -> Result<()> {
        self.config.locked().keyboard_mouse.let_screens_sleep = !on;
        self.save_config()?;
        self.notify();
        Ok(())
    }

    pub fn set_keyboard_mouse_options(
        &self,
        allow_control: bool,
        natural_mouse: bool,
        natural_trackpad: bool,
    ) -> Result<()> {
        // Whether this computer may be controlled is for whoever is at it:
        // not changed with the keyboard and mouse of the device controlling
        // it.
        let controlling = self.kvm.status.locked().controlled_by.clone();
        if let Some(by) = controlling
            && allow_control != self.config.locked().keyboard_mouse.allow_control
        {
            let name = self.device_name(&by).unwrap_or(by);
            bail!(
                "Not while {name} controls this computer: change it with this computer's own keyboard and mouse"
            );
        }
        {
            let mut cfg = self.config.locked();
            cfg.keyboard_mouse.allow_control = allow_control;
            cfg.keyboard_mouse.natural_scrolling_mouse = natural_mouse;
            cfg.keyboard_mouse.natural_scrolling_trackpad = natural_trackpad;
        }
        self.save_config()?;
        self.notify();
        Ok(())
    }

    /// A link attempt failed: shows `status`, and logs `why` the first time.
    fn link_failed(&self, device: &str, status: LinkStatus, why: String) {
        // A link that's up stays shown as up.
        if self.reachable(device) {
            log::debug!("keyboard and mouse link to {device}: another attempt: {why}");
            return;
        }
        if self
            .kvm
            .failures
            .locked()
            .insert(device.to_string(), why.clone())
            != Some(why.clone())
        {
            log::info!("keyboard and mouse link to {device}: {why}");
        }
        self.set_link_status(device, status);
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
            self.choose_desk();
            self.notify();
        }
    }

    /// Remembers an arranged device's displays (it said so).
    fn learn_displays(&self, device: &str, displays: Vec<Rect>) {
        if displays.is_empty() {
            return;
        }
        self.kvm
            .said
            .locked()
            .insert(device.to_string(), displays.clone());
        let mine = self
            .kvm
            .desktop()
            .ok()
            .and_then(|d| local_displays(d.as_ref()))
            .map(|l| l.1)
            .unwrap_or_default();
        let changed = {
            let mut cfg = self.config.locked();
            let mut changed = false;
            for desk in &mut cfg.keyboard_mouse.desks {
                let Some(i) = desk.screens.iter().position(|s| s.device == device) else {
                    continue;
                };
                if desk.screens[i].displays == displays {
                    continue;
                }
                // Everything else in the desk, placed.
                let others: Vec<Rect> = mine
                    .iter()
                    .copied()
                    .chain(
                        desk.screens
                            .iter()
                            .filter(|s| s.device != device)
                            .flat_map(|s| s.displays.iter().map(|d| d.at((s.x, s.y)))),
                    )
                    .collect();
                let s = &mut desk.screens[i];
                let (dx, dy) = keep_touching((s.x, s.y), &s.displays, &displays, &others);
                s.x += dx;
                s.y += dy;
                s.displays = displays.clone();
                changed = true;
                if (dx, dy) != (0, 0) {
                    // Moved to stay flush: the desk's other devices follow.
                    self.layout_edited(desk);
                }
            }
            changed
        };
        if changed {
            let _ = self.save_config();
            self.notify();
        }
    }

    /// Keeps a link open to each device in any desk while it's reachable
    /// directly (which also tells which desk is in use).
    async fn keep_links(self: Arc<Self>) {
        loop {
            // Asleep: no links until awake.
            if *self.kvm.quit.borrow() {
                tokio::time::sleep(RELINK).await;
                continue;
            }
            self.choose_desk();
            let devices = self.desk_members();
            for device in devices {
                let (live, tcp) = self
                    .kvm
                    .links
                    .locked()
                    .get(&device)
                    .map(|l| {
                        (
                            !l.tx.is_closed() && l.probe.reach() == Reach::Local,
                            l.probe.kind() == Kind::Tcp,
                        )
                    })
                    .unwrap_or_default();
                // Up over TCP, with no input crossing it: try UDP again
                // now and then.
                let upgrade = live && tcp && !self.link_in_use(&device) && {
                    let mut tried = self.kvm.upgrade_tried.locked();
                    let due = tried
                        .get(&device)
                        .is_none_or(|t| t.elapsed() >= UPGRADE_EVERY);
                    if due {
                        tried.insert(device.clone(), Instant::now());
                    }
                    due
                };
                if !live && self.kvm.linking.locked().insert(device.clone()) {
                    self.kvm.links.locked().remove(&device);
                    let node = self.clone();
                    tokio::spawn(async move {
                        node.clone().open_link(device.clone(), false).await;
                        node.kvm.linking.locked().remove(&device);
                    });
                } else if upgrade && self.kvm.upgrading.locked().insert(device.clone()) {
                    // On UDP, this becomes the device's link (the old one
                    // ends, freeing `linking`) and runs as long as it's up.
                    let node = self.clone();
                    tokio::spawn(async move {
                        node.clone().open_link(device.clone(), true).await;
                        node.kvm.upgrading.locked().remove(&device);
                    });
                }
            }
            tokio::time::sleep(RELINK).await;
        }
    }

    /// Whether input is crossing the link to `device` now (either way).
    fn link_in_use(&self, device: &str) -> bool {
        let st = self.kvm.status.locked();
        st.controlling.as_deref() == Some(device) || st.controlled_by.as_deref() == Some(device)
    }

    /// Makes a link to `device`. `upgrade`: one is up over TCP; this
    /// replaces it only if it gets UDP.
    async fn open_link(self: Arc<Self>, device: String, upgrade: bool) {
        let stream = match self.open_service(&device, SERVICE, Flow::Both).await {
            Ok(s) if upgrade && (s.kind() == Kind::Tcp || self.link_in_use(&device)) => {
                log::debug!("keyboard and mouse link to {device}: still TCP");
                return;
            }
            Ok(s) => s,
            Err(_) if upgrade => return,
            Err(e) => {
                let status = match e.downcast_ref::<crate::service::Rejected>() {
                    // An older RemoteSync, without keyboard and mouse sharing.
                    Some(r) if r.0.starts_with("no service") => LinkStatus::Refused {
                        why: "Too old: update RemoteSync there".into(),
                    },
                    Some(r) => LinkStatus::Refused { why: r.0.clone() },
                    None => LinkStatus::Offline,
                };
                self.link_failed(&device, status, format!("{e:#}"));
                return;
            }
        };
        let probe = stream.probe();
        match probe.reach() {
            Reach::Local => {}
            Reach::Relay => {
                return self.link_failed(
                    &device,
                    LinkStatus::RelayOnly,
                    "only through the relay".into(),
                );
            }
            Reach::Internet => {
                return self.link_failed(
                    &device,
                    LinkStatus::NotLocal,
                    format!("not on a local network ({})", probe.kind()),
                );
            }
        }
        let (mut rd, mut wr) = tokio::io::split(stream);
        match read_frame::<_, ToSource>(&mut rd).await {
            Ok(ToSource::Ready { displays }) => self.learn_displays(&device, displays),
            Ok(ToSource::Refused(why)) => {
                self.link_failed(
                    &device,
                    LinkStatus::Refused { why: why.clone() },
                    format!("refused: {why}"),
                );
                return;
            }
            Ok(other) => {
                self.link_failed(
                    &device,
                    LinkStatus::Offline,
                    format!("unexpected {other:?}"),
                );
                return;
            }
            // It answered, but not in this version's words.
            Err(e) if e.downcast_ref::<postcard::Error>().is_some() => {
                let why = "Different version: update RemoteSync on both".to_string();
                self.link_failed(&device, LinkStatus::Refused { why }, format!("{e:#}"));
                return;
            }
            Err(e) => {
                self.link_failed(&device, LinkStatus::Offline, format!("{e:#}"));
                return;
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<ToTarget>();
        self.kvm.failures.locked().remove(&device);
        log::info!(
            "keyboard and mouse link to {device}: {} ({})",
            probe.reach(),
            probe.kind()
        );
        let id = self
            .kvm
            .next_link
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A link it replaces (an upgrade) ends as its sender goes.
        self.kvm.links.locked().insert(
            device.clone(),
            Link {
                tx,
                probe: probe.clone(),
                id,
            },
        );
        self.set_link_status(
            &device,
            LinkStatus::Connected {
                path: probe.reach().to_string(),
            },
        );
        let mut writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if write_frame(&mut wr, &m).await.is_err() {
                    break;
                }
            }
        });
        loop {
            // The writer ends when the link is let go here (the device
            // left every desk): this ends too, so a new link can be made;
            // the other side may never close it.
            let m = tokio::select! {
                m = read_frame::<_, ToSource>(&mut rd) => m,
                _ = &mut writer => break,
            };
            let Ok(m) = m else { break };
            self.kvm
                .heard
                .locked()
                .insert(device.clone(), Instant::now());
            // The answer to input handed over: in time, it's a device that
            // answers at once.
            if let Some(t) = self.kvm.entered.locked().remove(&device)
                && t.elapsed() <= ENTER_ACK
            {
                self.kvm.quick.locked().insert(device.clone());
            }
            if let Some(tx) = self.kvm.events.locked().as_ref() {
                let _ = tx.send((device.clone(), m));
            }
        }
        writer.abort();
        // Unless a newer link replaced this one.
        let ours = {
            let mut links = self.kvm.links.locked();
            let ours = links.get(&device).is_some_and(|l| l.id == id);
            if ours {
                links.remove(&device);
            }
            ours
        };
        if ours {
            self.set_link_status(&device, LinkStatus::Offline);
        }
    }

    fn send_to(&self, device: &str, m: ToTarget) -> bool {
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| l.tx.send(m).is_ok())
    }

    /// Whether `device` can take input now: linked, not by the relay, and
    /// not cooling down after it didn't answer.
    fn reachable(&self, device: &str) -> bool {
        if self
            .kvm
            .cool
            .locked()
            .get(device)
            .is_some_and(|until| Instant::now() < *until)
        {
            return false;
        }
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| !l.tx.is_closed() && l.probe.reach() == Reach::Local)
    }

    /// Input was handed to `device`: its answer is awaited.
    fn handed_to(&self, device: &str) {
        let now = Instant::now();
        self.kvm.heard.locked().insert(device.to_string(), now);
        self.kvm.entered.locked().insert(device.to_string(), now);
    }

    /// Every display in the arrangement, placed, with its computer's key:
    /// this computer's ([`ME`], its desktop box at 0, 0) first, `mine`.
    fn arrangement(&self, mine: &[Rect]) -> Vec<(String, Rect)> {
        let mut all: Vec<(String, Rect)> = mine.iter().map(|d| (ME.to_string(), *d)).collect();
        for s in &self.arranged_screens() {
            all.extend(
                s.displays
                    .iter()
                    .map(|d| (s.device.clone(), d.at((s.x, s.y)))),
            );
        }
        all
    }

    /// Where `device`'s desktop box is in the arrangement ([`ME`]: 0, 0).
    fn placement(&self, device: &str) -> Option<(i32, i32)> {
        if device == ME {
            return Some((0, 0));
        }
        self.arranged_screens()
            .iter()
            .find(|s| s.device == device)
            .map(|s| (s.x, s.y))
    }

    /// The sharing side: watches the pointer, moves input to the screen
    /// beyond the edge it reaches, and follows it from device to device.
    fn watch(self: Arc<Self>, events: std_mpsc::Receiver<(String, ToSource)>) {
        let Ok(desktop) = self.kvm.desktop() else {
            self.kvm
                .released
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        // Where the capture sends input: the device it's on now.
        let target: Arc<Mutex<String>> = Arc::default();
        let mut now = Where::Here;
        let mut warned = false;
        let mut last_exits = Instant::now() - EXITS_EVERY;
        let mut armed = true;
        let mut ended_said = false;
        loop {
            // The desktop session ended under this process: a daemon starts
            // again for the next one (an app goes with its session).
            if !ended_said && !desktop.alive() {
                ended_said = true;
                if let Where::Away { device, home, .. } = &now {
                    self.send_to(device, ToTarget::Leave);
                    let home = *home;
                    come_back(&desktop, &mut now, home);
                    self.set_controlling(None);
                }
                crate::desktop::session_ended(&self);
            }
            // Quitting: input comes back here, and stays.
            if *self.kvm.quit.borrow() {
                if let Where::Away { device, home, .. } = &now {
                    self.send_to(device, ToTarget::Leave);
                    let home = *home;
                    come_back(&desktop, &mut now, home);
                    self.set_controlling(None);
                }
                self.kvm
                    .released
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(POLL);
                continue;
            }
            // Messages from the device input is on.
            while let Ok((device, m)) = events.try_recv() {
                if !matches!(&now, Where::Away { device: d, .. } if *d == device) {
                    continue;
                }
                let (edge, x, y, clipboard) = match m {
                    ToSource::AtEdge {
                        edge,
                        x,
                        y,
                        clipboard,
                    } => (edge, x, y, clipboard),
                    // Touched over there: it's in charge now. Input comes
                    // back here, without taking the pointer over.
                    ToSource::TakenBack { clipboard } => {
                        if let Some(text) = &clipboard {
                            crate::console::set_clipboard_text(text);
                        }
                        if let Where::Away { home, .. } = now {
                            come_back(&desktop, &mut now, home);
                        }
                        self.set_controlling(None);
                        continue;
                    }
                    _ => continue,
                };
                let Some((b, mine)) = local_displays(desktop.as_ref()) else {
                    continue;
                };
                let Some(origin) = self.placement(&device) else {
                    continue;
                };
                let at = (origin.0 + x, origin.1 + y);
                let all = self.arrangement(&mine);
                // The display it's pushing out of.
                let Some(from) = all
                    .iter()
                    .find(|(k, r)| *k == device && r.contains(at))
                    .map(|e| e.1)
                else {
                    continue;
                };
                let beyond: Vec<(String, Rect)> = all
                    .into_iter()
                    .filter(|(k, _)| *k == ME || (*k != device && self.reachable(k)))
                    .collect();
                let Some((next, entry)) = crossing(&from, edge, at, &beyond) else {
                    continue; // nothing beyond that point: input stays
                };
                let Some(o) = self.placement(&next) else {
                    continue;
                };
                let (ex, ey) = (entry.0 - o.0, entry.1 - o.1);
                self.send_to(&device, ToTarget::Leave);
                if let Some(text) = &clipboard {
                    crate::console::set_clipboard_text(text);
                }
                log::info!(
                    "keyboard and mouse: {} through its {edge:?} edge at ({x}, {y}) to {}",
                    crate::identity::short_id(&device),
                    if next == ME {
                        "here".to_string()
                    } else {
                        crate::identity::short_id(&next).to_string()
                    }
                );
                if next == ME {
                    come_back(&desktop, &mut now, (b.x + ex, b.y + ey));
                    armed = false;
                    self.set_controlling(None);
                } else {
                    *target.locked() = next.clone();
                    let clipboard = clipboard.or_else(clipboard_to_send);
                    self.handed_to(&next);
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
            // Where the pointer can leave (barriers, where the system wants
            // them).
            if last_exits.elapsed() >= EXITS_EVERY {
                last_exits = Instant::now();
                if let Some((b, mine)) = local_displays(desktop.as_ref()) {
                    let others: Vec<Rect> = self
                        .arrangement(&mine)
                        .into_iter()
                        .filter(|(k, _)| *k != ME)
                        .map(|(_, r)| r)
                        .collect();
                    desktop.set_exits(&exits(b, &mine, &others));
                }
            }
            match &now {
                Where::Away {
                    device,
                    home,
                    capture,
                } => {
                    // The device went away, or the system took input back:
                    // it comes back here.
                    let silent = self
                        .kvm
                        .heard
                        .locked()
                        .get(device)
                        .is_none_or(|t| t.elapsed() > SILENT_FOR);
                    // A device that answers at once didn't: asleep, or gone.
                    let unanswered = self.kvm.quick.locked().contains(device.as_str())
                        && self
                            .kvm
                            .entered
                            .locked()
                            .get(device.as_str())
                            .is_some_and(|t| t.elapsed() > ENTER_ACK);
                    if unanswered {
                        log::info!("keyboard and mouse: {device} didn't answer, input back here");
                    } else if silent {
                        log::info!("keyboard and mouse: {device} went quiet, input back here");
                    }
                    if silent || unanswered {
                        self.kvm.entered.locked().remove(device.as_str());
                        self.kvm
                            .cool
                            .locked()
                            .insert(device.clone(), Instant::now() + COOL_DOWN);
                    }
                    let silent = silent || unanswered;
                    let gone = silent || !self.kvm.links.locked().contains_key(device);
                    let escaped = self
                        .kvm
                        .escape
                        .swap(false, std::sync::atomic::Ordering::Relaxed);
                    if escaped {
                        log::info!(
                            "keyboard and mouse: escape keys, input back here from {device}"
                        );
                        self.kvm
                            .cool
                            .locked()
                            .insert(device.clone(), Instant::now() + COOL_DOWN);
                    }
                    if gone || escaped || capture.ended() {
                        if !gone {
                            self.send_to(device, ToTarget::Leave);
                        }
                        let home = *home;
                        come_back(&desktop, &mut now, home);
                        self.set_controlling(None);
                    }
                }
                // Another computer's keyboard and mouse are on this one:
                // it doesn't share its own until they leave or it's
                // touched (the receiving side tells which).
                Where::Here if self.kvm.status.locked().controlled_by.is_some() => {
                    armed = false;
                }
                // Input that just came or went through an edge left the
                // pointer by it: this computer shares again once its
                // pointer has been clear of every edge (else input would
                // bounce straight back).
                Where::Here if !armed => {
                    self.kvm
                        .escape
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    armed = !near_outer_edge(desktop.as_ref());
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
        if self.arranged_screens().is_empty() {
            return None;
        }
        let (natural_mouse, natural_trackpad) = {
            let cfg = self.config.locked();
            (
                cfg.keyboard_mouse.natural_scrolling_mouse,
                cfg.keyboard_mouse.natural_scrolling_trackpad,
            )
        };
        let (b, mine) = local_displays(desktop.as_ref())?;
        let (px, py) = desktop.pointer().ok()?;
        let local = (px - b.x, py - b.y);
        // The display the pointer is on, and the edges of it the pointer is
        // at with none of this computer's displays beyond.
        let on = *mine.iter().find(|d| d.contains(local))?;
        let all = self.arrangement(&mine);
        let others: Vec<(String, Rect)> = all
            .into_iter()
            .filter(|(k, _)| *k != ME && self.reachable(k))
            .collect();
        let (edge, (device, entry)) = EDGES
            .iter()
            .filter(|e| e.holds(&on, local) && !mine.iter().any(|d| d.contains(e.beyond(local))))
            .find_map(|&e| crossing(&on, e, local, &others).map(|c| (e, c)))?;
        // Just inside the edge it leaves by, on the same display.
        let home = {
            let out = edge.beyond(local);
            let (ix, iy) = (
                local.0 - (out.0 - local.0) * HOME_INSET,
                local.1 - (out.1 - local.1) * HOME_INSET,
            );
            (
                b.x + ix.clamp(on.x, on.x + on.width - 1),
                b.y + iy.clamp(on.y, on.y + on.height - 1),
            )
        };
        let o = self.placement(&device)?;
        let (ex, ey) = (entry.0 - o.0, entry.1 - o.1);
        *target.locked() = device.clone();
        let capture = {
            let node = self.clone();
            let target = target.clone();
            // Modifiers held (bits: left Ctrl, Shift, Alt, Super, then the
            // right ones), for the escape keys.
            let mut mods = 0u8;
            desktop.capture(Box::new(move |e| {
                if let Event::Key { usage, down } = e
                    && (0xE0..=0xE7).contains(&usage)
                {
                    let bit = 1u8 << (usage - 0xE0);
                    if down {
                        mods |= bit;
                    } else {
                        mods &= !bit;
                    }
                    if down && (mods | mods >> 4) & ESCAPE == ESCAPE {
                        node.kvm
                            .escape
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
                let e = match e {
                    Event::Wheel { dx, dy, trackpad }
                        if (trackpad && natural_trackpad) || (!trackpad && natural_mouse) =>
                    {
                        Event::Wheel {
                            dx: -dx,
                            dy: -dy,
                            trackpad,
                        }
                    }
                    e => e,
                };
                if matches!(e, Event::Key { down: true, .. }) {
                    node.kvm
                        .keys_sent
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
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
        self.handed_to(&device);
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
        log::info!(
            "keyboard and mouse: to {} through the {edge:?} edge at {local:?}",
            crate::identity::short_id(&device)
        );
        self.set_controlling(Some(device.clone()));
        Some(Where::Away {
            device,
            home,
            capture,
        })
    }

    fn set_controlling(&self, device: Option<String>) {
        let was = std::mem::replace(&mut self.kvm.status.locked().controlling, device.clone());
        let keys = self
            .kvm
            .keys_sent
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        if let Some(was) = was
            && device.as_deref() != Some(&was)
        {
            log::info!(
                "keyboard and mouse: {keys} keys sent to {}",
                crate::identity::short_id(&was)
            );
        }
        self.notify();
    }

    fn set_controlled_by(&self, device: Option<String>) {
        self.kvm.status.locked().controlled_by = device;
        self.notify();
    }

    /// The receiving side of one sharing device's link.
    async fn receive_input(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let mut stream = conn.stream;
        let allowed = self.config.locked().keyboard_mouse.allow_control;
        let desktop = self.kvm.desktop();
        let refusal = match (&desktop, allowed) {
            (Err(e), _) => Some(e.clone()),
            (Ok(_), false) => Some("Not allowed there".into()),
            (Ok(d), true) if !d.access().inject => Some("Needs permission there".into()),
            _ => None,
        };
        if let Some(why) = refusal {
            write_frame(&mut stream, &ToSource::Refused(why)).await?;
            // Finished, not dropped: a dropped stream is reset, and the
            // refusal would never arrive.
            stream.finish().await;
            return Ok(());
        }
        let (mut rd, mut wr) = tokio::io::split(stream);
        let Ok(desktop) = desktop else {
            return Ok(());
        };
        let displays = local_displays(desktop.as_ref())
            .map(|l| l.1)
            .unwrap_or_default();
        write_frame(&mut wr, &ToSource::Ready { displays }).await?;

        // Frames from the sharer, read on their own (reading isn't safe to
        // interrupt); the stream ends when the sharer goes away.
        let (ftx, mut frames) = mpsc::unbounded_channel::<ToTarget>();
        let reader = tokio::spawn(async move {
            while let Ok(m) = read_frame::<_, ToTarget>(&mut rd).await {
                if ftx.send(m).is_err() {
                    break;
                }
            }
        });
        let mut tick = tokio::time::interval(TOUCH_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // While input is here: the clipboard text it brought (to tell
        // whether it changed here), the edge already reported (once per
        // push), and where input last put the pointer, and when (a move
        // from there is this computer's own mouse).
        let mut here: Option<Option<String>> = None;
        let mut reported: Option<Edge> = None;
        let mut placed: Option<((i32, i32), Instant)> = None;
        // Where the pointer was seen away from `placed`, last check: moving
        // on from there is a hand on the mouse; staying, the system settling.
        let mut drift: Option<(i32, i32)> = None;
        let mut keys_typed: u32 = 0;
        let mut lost_said = false;
        let mut last_alive = Instant::now();
        let mut quit = self.kvm.quit.subscribe();
        self.kvm
            .receiving
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = loop {
            // Locked here (the lock screen ignores input from elsewhere),
            // or the desktop session ended: input goes back to the sharer,
            // and is sent back as it comes, until that's over.
            let blocked = desktop.locked() || !desktop.alive();
            if blocked && let Some(brought) = here.take() {
                reported = None;
                placed = None;
                let d = desktop.clone();
                let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                self.set_controlled_by(None);
                log::info!(
                    "keyboard and mouse: {}, input back to {device}",
                    if desktop.alive() {
                        "the screen locked"
                    } else {
                        "the desktop session ended"
                    }
                );
                let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                if let Err(e) = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await {
                    break Err(e);
                }
            }
            // Quitting, asleep, or control no longer allowed here (it's
            // checked as it runs, not only as a link starts).
            let disallowed = !self.config.locked().keyboard_mouse.allow_control;
            if *quit.borrow_and_update() || disallowed {
                // Input on this computer goes back to its owner.
                if let Some(brought) = here.take() {
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                    log::info!(
                        "keyboard and mouse: {}, input back to {device}",
                        if disallowed {
                            "control turned off here"
                        } else {
                            "stopping"
                        }
                    );
                    let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                    let _ = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await;
                }
                break Ok(());
            }
            let m = tokio::select! {
                _ = quit.changed() => continue,
                m = frames.recv() => match m {
                    Some(m) => m,
                    None => break Ok(()),
                },
                _ = tick.tick() => {
                    if here.is_some() && last_alive.elapsed() >= ALIVE_EVERY {
                        last_alive = Instant::now();
                        if let Err(e) = write_frame(&mut wr, &ToSource::Alive).await {
                            break Err(e);
                        }
                    }
                    let Some((at, when)) = placed else { continue };
                    if here.is_none() || when.elapsed() < SETTLE {
                        continue;
                    }
                    let d = desktop.clone();
                    let Ok(Ok(p)) = tokio::task::spawn_blocking(move || d.pointer()).await else {
                        continue;
                    };
                    if (p.0 - at.0).abs() + (p.1 - at.1).abs() <= TOUCH_MOVE {
                        drift = None;
                        continue;
                    }
                    match drift {
                        // Moved once, then still: the system settling where
                        // it put the pointer (macOS after a warp, Windows'
                        // rounding), not a hand on the mouse. That's where
                        // input is now.
                        Some(q) if (p.0 - q.0).abs() + (p.1 - q.1).abs() <= 1 => {
                            placed = Some((p, Instant::now()));
                            drift = None;
                            continue;
                        }
                        None => {
                            drift = Some(p);
                            continue;
                        }
                        // Still moving: a hand on this computer's mouse.
                        Some(_) => {}
                    }
                    // Touched here: this computer is in charge again.
                    let brought = here.take().flatten();
                    reported = None;
                    placed = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                    log::info!(
                        "keyboard and mouse: taken back from {device} ({keys_typed} keys typed here)"
                    );
                    keys_typed = 0;
                    let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                    if let Err(e) = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await {
                        break Err(e);
                    }
                    continue;
                }
            };
            match m {
                ToTarget::Enter { x, y, clipboard } => {
                    if desktop.locked() || !desktop.alive() {
                        let msg = ToSource::TakenBack { clipboard: None };
                        if let Err(e) = write_frame(&mut wr, &msg).await {
                            break Err(e);
                        }
                        continue;
                    }
                    // At once: the sharer gives input back if this doesn't
                    // come (see ENTER_ACK).
                    if let Err(e) = write_frame(&mut wr, &ToSource::Alive).await {
                        break Err(e);
                    }
                    if let Some(text) = &clipboard {
                        crate::console::set_clipboard_text(text);
                    }
                    let d = desktop.clone();
                    let at = tokio::task::spawn_blocking(move || {
                        // A display gone dark wakes (macOS doesn't for
                        // posted input).
                        crate::console::user_active();
                        if let Ok(displays) = d.displays()
                            && let Some(b) = remotesync_input::around(&displays)
                        {
                            // Onto a display, the nearest to the point.
                            let to = (b.x + x, b.y + y);
                            let near = displays.iter().min_by_key(|d| {
                                let (cx, cy) = d.clamp(to.0, to.1);
                                (cx - to.0).abs() + (cy - to.1).abs()
                            });
                            if let Some(n) = near {
                                let (x, y) = n.clamp(to.0, to.1);
                                let _ = d.warp(x, y);
                            }
                        }
                        d.pointer().ok()
                    })
                    .await
                    .ok()
                    .flatten();
                    here = Some(clipboard);
                    reported = None;
                    lost_said = false;
                    placed = at.map(|p| (p, Instant::now()));
                    drift = None;
                    self.set_controlled_by(Some(device.clone()));
                }
                ToTarget::Input(e) => {
                    if here.is_none() {
                        continue;
                    }
                    if matches!(e, Event::Key { down: true, .. }) {
                        keys_typed += 1;
                    }
                    let d = desktop.clone();
                    let (pos, layout) = match tokio::task::spawn_blocking(move || {
                        (d.inject(&e), local_displays(d.as_ref()))
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => break Err(e.into()),
                    };
                    match (&pos, &mut placed) {
                        (Ok(p), _) => {
                            placed = Some((*p, Instant::now()));
                            drift = None;
                        }
                        (Err(_), Some(pl)) => pl.1 = Instant::now(),
                        (Err(_), None) => {}
                    }
                    let (Event::Motion { dx, dy }, Ok(pos), Some((b, mine))) = (e, pos, layout)
                    else {
                        continue;
                    };
                    let local = (pos.0 - b.x, pos.1 - b.y);
                    let Some(on) = mine.iter().find(|d| d.contains(local)).copied() else {
                        // Its edges can't be found from there: input would
                        // stay. Said once per visit (see input's wayland.rs).
                        if !lost_said {
                            lost_said = true;
                            log::warn!(
                                "keyboard and mouse: the pointer at {local:?} is on none of the displays {mine:?}"
                            );
                        }
                        continue;
                    };
                    // Out through an edge of the display it's on, with none
                    // of this computer's displays beyond.
                    let outer = |e: Edge| !mine.iter().any(|d| d.contains(e.beyond(local)));
                    let pushing = EDGES
                        .iter()
                        .copied()
                        .find(|&e| e.holds(&on, local) && e.outward(dx, dy) && outer(e));
                    match pushing {
                        Some(edge) if reported != Some(edge) => {
                            reported = Some(edge);
                            let brought = here.clone().flatten();
                            let clipboard =
                                clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                            let m = ToSource::AtEdge {
                                edge,
                                x: local.0,
                                y: local.1,
                                clipboard,
                            };
                            if let Err(e) = write_frame(&mut wr, &m).await {
                                break Err(e);
                            }
                        }
                        Some(_) => {}
                        None => {
                            if reported.is_some_and(|e| !e.holds(&on, local)) {
                                reported = None;
                            }
                        }
                    }
                }
                ToTarget::Leave => {
                    log::info!(
                        "keyboard and mouse: {keys_typed} keys typed here from {}",
                        crate::identity::short_id(&device)
                    );
                    keys_typed = 0;
                    here = None;
                    placed = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                }
            }
        };
        reader.abort();
        self.kvm
            .receiving
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        // Gone: let go of anything held.
        let d = desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        if self.kvm.status.locked().controlled_by.as_deref() == Some(device.as_str()) {
            self.set_controlled_by(None);
        }
        result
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
    fn real_monitors_keep_a_screen_flush() {
        let guess = [r(0, 0, 1920, 1080)];
        let real = [r(0, 0, 1800, 1169)];
        let me = [r(0, 0, 3440, 1440)];
        // Left of this computer: its right edge stays on ours.
        assert_eq!(keep_touching((-1920, 200), &guess, &real, &me), (120, 0));
        // Above: its bottom edge stays on our top.
        assert_eq!(keep_touching((500, -1080), &guess, &real, &me), (0, -89));
        // Right of us, or below: its left or top edge is the touching one.
        assert_eq!(keep_touching((3440, 0), &guess, &real, &me), (0, 0));
        assert_eq!(keep_touching((0, 1440), &guess, &real, &me), (0, 0));
    }

    #[test]
    fn exits_where_screens_touch() {
        // Two monitors side by side (the desktop box at -1920, 0), and a
        // device to the right of the second, lower down and shorter.
        let b = Bounds {
            x: -1920,
            y: 0,
            width: 3840,
            height: 1080,
        };
        let mine = [r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)];
        let others = [r(3840, 500, 1280, 800)];
        let e = exits(b, &mine, &others);
        assert_eq!(
            e,
            vec![Exit {
                display: Bounds {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080
                },
                side: Side::Right,
                from: 500,
                to: 1079,
            }]
        );
        // Below the first monitor, overlapping it partly.
        let e = exits(b, &mine, &[r(-300, 1080, 1000, 700)]);
        assert_eq!(e.len(), 1);
        assert_eq!(
            (e[0].side, e[0].from, e[0].to),
            (Side::Bottom, -1920, -1221)
        );
        // Not touching: nothing.
        assert!(exits(b, &mine, &[r(5000, 0, 100, 100)]).is_empty());
    }

    #[test]
    fn edges() {
        let d = r(0, 0, 1920, 1080);
        assert!(Edge::Right.holds(&d, (1919, 500)));
        assert!(!Edge::Right.holds(&d, (1918, 500)));
        assert!(Edge::Top.holds(&d, (10, 0)));
        assert!(Edge::Left.outward(-3, 0));
        assert!(!Edge::Left.outward(3, 0));
        assert_eq!(Edge::Bottom.beyond((5, 1079)), (5, 1080));
    }

    #[test]
    fn crosses_where_displays_touch() {
        let me = r(0, 0, 1920, 1080);
        // A smaller display to the right, its top 300 down.
        let mac = r(1920, 300, 1440, 900);
        let others = [("mac", mac)];
        // Leaving at y 500: enters at the same height, just inside.
        assert_eq!(
            crossing(&me, Edge::Right, (1919, 500), &others),
            Some(("mac", (1921, 500)))
        );
        // Above its top: nothing beyond there.
        assert_eq!(crossing(&me, Edge::Right, (1919, 100), &others), None);
        // Nothing to the left.
        assert_eq!(crossing(&me, Edge::Left, (0, 500), &others), None);
        // And back from it at y 950.
        assert_eq!(
            crossing(&mac, Edge::Left, (1920, 950), &[("", me)]),
            Some(("", (1918, 950)))
        );
    }

    #[test]
    fn crosses_above_and_below_and_on_to_a_third() {
        let me = r(0, 0, 1920, 1080);
        let laptop = r(400, -800, 1280, 800);
        let others = [("laptop", laptop), ("tablet", r(1680, -800, 1000, 700))];
        assert_eq!(
            crossing(&me, Edge::Top, (500, 0), &others),
            Some(("laptop", (500, -2)))
        );
        // From the laptop's right edge on to the tablet beside it.
        assert_eq!(
            crossing(&laptop, Edge::Right, (1679, -700), &others),
            Some(("tablet", (1681, -700)))
        );
        // Below the laptop is this computer again.
        assert_eq!(
            crossing(&laptop, Edge::Bottom, (450, -1), &[("", me)]),
            Some(("", (450, 1)))
        );
    }

    #[test]
    fn crosses_from_each_monitor_of_several() {
        // This computer: a 1920×1080 display and a taller one to its right.
        // The laptop sits in the space below the first, so it's reached
        // from the first's bottom and from the tall one's left edge.
        let wide = r(0, 0, 1920, 1080);
        let tall = r(1920, 0, 1440, 2560);
        let laptop = [("laptop", r(0, 1080, 1920, 1080))];
        assert_eq!(
            crossing(&wide, Edge::Bottom, (500, 1079), &laptop),
            Some(("laptop", (500, 1081)))
        );
        assert_eq!(
            crossing(&tall, Edge::Left, (1920, 2000), &laptop),
            Some(("laptop", (1918, 2000)))
        );
        // Higher up the tall one's left edge is the wide display (this
        // computer's own): no device there.
        assert_eq!(crossing(&tall, Edge::Left, (1920, 500), &laptop), None);
    }

    #[test]
    fn natural_scrolling_setting_carries_over_to_the_mouse() {
        let km: KeyboardMouse = toml::from_str("natural_scrolling = true").unwrap_or_default();
        assert!(km.natural_scrolling_mouse);
        assert!(!km.natural_scrolling_trackpad);
    }

    #[test]
    fn settings_default_off() {
        let km: KeyboardMouse = toml::from_str("").unwrap_or_default();
        assert!(!km.allow_control);
        assert!(km.desks.is_empty());
    }
}
