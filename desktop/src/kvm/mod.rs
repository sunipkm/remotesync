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
mod control;
mod geometry;
mod layout;
mod links;
mod network;
mod receive;
mod screens;
mod share;
mod state;
mod wire;

use std::any::Any;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Result;
pub use remotesync_core::kvm::*;
use remotesync_core::node::Node;

use {geometry::*, screens::*, share::*, state::*, wire::*};

/// One node's keyboard and mouse sharing (see [`Sharing`]).
pub struct Kvm {
    me: Weak<Kvm>,
    pub(crate) node: Arc<Node>,
    pub(crate) kvm: State,
}

impl Kvm {
    pub fn new(node: &Arc<Node>) -> Arc<Kvm> {
        Arc::new_cyclic(|me| Kvm {
            me: me.clone(),
            node: node.clone(),
            kvm: State::default(),
        })
    }

    /// `node`'s, if it has this crate's.
    pub fn of(node: &Node) -> Option<&Kvm> {
        node.sharing()?.as_any().downcast_ref()
    }

    fn arc(&self) -> Option<Arc<Kvm>> {
        self.me.upgrade()
    }
}

impl Sharing for Kvm {
    fn start(&self) {
        if let Some(me) = self.arc() {
            me.start_keyboard_mouse();
        }
    }
    fn stop(&self) {
        self.stop_keyboard_mouse();
    }
    fn pause(&self, paused: bool) {
        self.pause_keyboard_mouse(paused);
    }
    fn working(&self) -> bool {
        self.desktop_working()
    }
    fn status(&self) -> Status {
        self.keyboard_mouse_status()
    }
    fn arranged_screens(&self) -> Vec<Screen> {
        Kvm::arranged_screens(self)
    }
    fn request_access(&self) {
        self.request_keyboard_mouse_access();
    }
    fn place_screen(&self, desk: Option<&str>, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        match desk {
            Some(d) => Kvm::place_screen_in(self, d, device, at),
            None => Kvm::place_screen(self, device, at),
        }
    }
    fn active_desk(&self) -> Option<String> {
        Kvm::active_desk(self)
    }
    fn save_desk_as(&self, name: &str) -> Result<String> {
        Kvm::save_desk_as(self, name)
    }
    fn new_desk(&self, name: &str) -> Result<String> {
        Kvm::new_desk(self, name)
    }
    fn rename_desk(&self, id: &str, name: &str) -> Result<()> {
        Kvm::rename_desk(self, id, name)
    }
    fn use_desk(&self, id: &str) -> Result<()> {
        Kvm::use_desk(self, id)
    }
    fn disconnect_desks(&self) -> Result<()> {
        Kvm::disconnect_desks(self)
    }
    fn remote_desktop_began(&self) {
        self.leave_session_desk();
    }
    fn delete_desk(&self, id: &str) -> Result<()> {
        Kvm::delete_desk(self, id)
    }
    fn set_keep_screens_on(&self, on: bool) -> Result<()> {
        Kvm::set_keep_screens_on(self, on)
    }
    fn set_options(
        &self,
        allow_control: bool,
        natural_mouse: bool,
        natural_trackpad: bool,
    ) -> Result<()> {
        self.set_keyboard_mouse_options(allow_control, natural_mouse, natural_trackpad)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A link that fell back to TCP tries UDP again this often (while no
/// input crosses it): UDP fails now and then, and comes back.
const UPGRADE_EVERY: Duration = Duration::from_secs(60);

/// How often a receiver with input on it says it's still there.
const ALIVE_EVERY: Duration = Duration::from_secs(1);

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
