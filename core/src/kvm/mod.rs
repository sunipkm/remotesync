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

mod model;
pub use model::*;

#[cfg(feature = "desktop")]
mod awake;
#[cfg(feature = "desktop")]
mod control;
#[cfg(feature = "desktop")]
mod geometry;
#[cfg(feature = "desktop")]
mod layout;
#[cfg(feature = "desktop")]
mod links;
#[cfg(not(feature = "desktop"))]
mod off;
#[cfg(feature = "desktop")]
mod receive;
#[cfg(feature = "desktop")]
mod share;
#[cfg(feature = "desktop")]
mod state;
#[cfg(feature = "desktop")]
mod wire;

#[cfg(feature = "desktop")]
pub use state::State;
#[cfg(feature = "desktop")]
use std::time::Duration;
#[cfg(feature = "desktop")]
use {geometry::*, share::*, state::*, wire::*};

pub const SERVICE: &str = "remotesync.input/1";

#[cfg(feature = "desktop")]
/// A link that fell back to TCP tries UDP again this often (while no
/// input crosses it): UDP fails now and then, and comes back.
const UPGRADE_EVERY: Duration = Duration::from_secs(60);

#[cfg(feature = "desktop")]
/// How often a receiver with input on it says it's still there.
const ALIVE_EVERY: Duration = Duration::from_secs(1);

#[cfg(feature = "desktop")]
/// A receiver that answers input arriving at once (newer ones: an `Alive`
/// right away) must answer within this; else input comes straight back.
const ENTER_ACK: Duration = Duration::from_millis(250);

#[cfg(feature = "desktop")]
/// After input came back from a device that didn't answer, its edges are
/// left alone this long (not swallowing the pointer again and again).
const COOL_DOWN: Duration = Duration::from_secs(5);

#[cfg(feature = "desktop")]
/// Ctrl, Shift, Alt and Super (Windows, Command) held together, either
/// side's: input comes back to this computer from wherever it is, whatever
/// the other side does (a locked screen there, a device that stopped
/// answering but stays connected).
const ESCAPE: u8 = 0b1111;
