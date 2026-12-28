//! Keyboard and mouse sharing's settings, and what the UI shows: in every
//! build, the headless one too.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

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

pub const EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

impl Edge {
    /// Whether (x, y) is on this edge of the display `r`.
    pub fn holds(self, r: &Rect, (x, y): (i32, i32)) -> bool {
        match self {
            Edge::Left => x <= r.x,
            Edge::Right => x >= r.x + r.width - 1,
            Edge::Top => y <= r.y,
            Edge::Bottom => y >= r.y + r.height - 1,
        }
    }

    /// One step out through this edge from (x, y).
    pub fn beyond(self, (x, y): (i32, i32)) -> (i32, i32) {
        match self {
            Edge::Left => (x - 1, y),
            Edge::Right => (x + 1, y),
            Edge::Top => (x, y - 1),
            Edge::Bottom => (x, y + 1),
        }
    }

    /// Whether moving by (dx, dy) pushes out through this edge.
    pub fn outward(self, dx: i32, dy: i32) -> bool {
        match self {
            Edge::Left => dx < 0,
            Edge::Right => dx > 0,
            Edge::Top => dy < 0,
            Edge::Bottom => dy > 0,
        }
    }
}

impl Rect {
    pub fn contains(&self, (x, y): (i32, i32)) -> bool {
        self.contains_x(x) && self.contains_y(y)
    }
    pub fn at(&self, (dx, dy): (i32, i32)) -> Rect {
        Rect {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }
    pub fn contains_y(&self, y: i32) -> bool {
        (self.y..self.y + self.height).contains(&y)
    }
    pub fn contains_x(&self, x: i32) -> bool {
        (self.x..self.x + self.width).contains(&x)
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

pub fn default_displays() -> Vec<Rect> {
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
    /// Disconnected from all desks here: until a device that isn't one of
    /// these connects, or a desk is chosen (see [`layout`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disconnected: Option<Disconnected>,
    /// Before desks: the one arrangement's version (moved into its desk).
    #[serde(default, skip_serializing)]
    pub layout_version: u64,
    #[serde(default, skip_serializing)]
    pub layout_by: String,
}

/// What this computer disconnected from: the devices that don't bring a
/// desk back by being reachable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disconnected {
    /// When (Unix milliseconds): a desk chosen later, on any of its
    /// devices, is used again.
    pub at: u64,
    /// The devices of the desk that was in use, and those reachable then.
    pub devices: Vec<String>,
    /// The network this computer was on (see `kvm/network.rs`): moved to
    /// another, it's no longer disconnected. None until it's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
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
    /// Its name; empty for a desk that was never named. Named desks are
    /// profiles: several may hold the same devices.
    #[serde(default)]
    pub name: String,
    /// When it was last chosen as the one to use (Unix milliseconds; 0:
    /// never), on any of its devices: the latest choice wins wherever its
    /// devices are reachable.
    #[serde(default)]
    pub chosen: u64,
    /// Deleted here: kept only so the deletion reaches the devices taken
    /// out of it (here only; the deletion travels as those devices).
    #[serde(default)]
    pub deleted: bool,
}

impl Desk {
    /// A desk to list and edit: not deleted, and with devices or a name (a
    /// named desk may be empty: a new one, before its devices are placed).
    pub fn is_listed(&self) -> bool {
        !self.deleted && (!self.screens.is_empty() || !self.name.is_empty())
    }
}

/// A desk, as the UI lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeskInfo {
    pub id: String,
    pub name: String,
    /// Its devices besides this computer.
    pub devices: Vec<String>,
    /// The desk in use.
    pub active: bool,
    /// It has devices, all reachable directly now, and no `session`: the
    /// desk can be chosen for use.
    pub available: bool,
    /// Its device that this computer has a remote desktop session with: the
    /// desk cannot be used until the session ends.
    pub session: Option<String>,
    /// Its arrangement (this computer's desktop box at 0, 0).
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

#[cfg(test)]
mod tests {
    use super::*;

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
