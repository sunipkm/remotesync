//! The runtime state, on the node.

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use remotesync_input::Desktop;
use tokio::sync::mpsc;

use crate::transport::PathProbe;

use super::*;

/// A link to an arranged device (the sharing side).
pub(super) struct Link {
    pub(super) tx: mpsc::UnboundedSender<ToTarget>,
    pub(super) probe: PathProbe,
    /// Which link this is (a newer one may replace it).
    pub(super) id: u64,
}

/// Runtime state, on the node.
#[derive(Default)]
pub struct State {
    pub(super) desktop: OnceLock<std::result::Result<Arc<dyn Desktop>, String>>,
    pub(super) links: Mutex<HashMap<String, Link>>,
    /// Devices a link is being made to (one attempt at a time each: a
    /// slow one finishing after a newer one must not undo it).
    pub(super) linking: Mutex<std::collections::HashSet<String>>,
    pub(super) status: Mutex<Status>,
    /// The last failure logged for each arranged device (each is logged
    /// once, not every few seconds).
    pub(super) failures: Mutex<HashMap<String, String>>,
    /// Messages from arranged devices for the watcher: (device, message).
    pub(super) events: Mutex<Option<std_mpsc::Sender<(String, ToSource)>>>,
    pub(super) started: std::sync::atomic::AtomicBool,
    /// When each arranged device was last heard from (the sharing side).
    pub(super) heard: Mutex<HashMap<String, Instant>>,
    /// When input was handed to a device, until it answers.
    pub(super) entered: Mutex<HashMap<String, Instant>>,
    /// Devices that answered input arriving at once (see [`ENTER_ACK`]).
    pub(super) quick: Mutex<std::collections::HashSet<String>>,
    /// Devices left alone until then (see [`COOL_DOWN`]).
    pub(super) cool: Mutex<HashMap<String, Instant>>,
    /// Each device's displays as it last said (said once per link, so a
    /// device added to a desk while linked takes them from here).
    pub(super) said: Mutex<HashMap<String, Vec<Rect>>>,
    /// When a TCP link last tried UDP (see [`UPGRADE_EVERY`]), and the
    /// tries under way (a link's own task holds `linking` while it's up).
    pub(super) upgrade_tried: Mutex<HashMap<String, Instant>>,
    pub(super) upgrading: Mutex<std::collections::HashSet<String>>,
    /// Screens on while the desk is in use (see `kvm/awake.rs`).
    pub(super) awake: awake::State,
    pub(super) next_link: std::sync::atomic::AtomicU64,
    /// The escape keys were pressed while this computer's input was
    /// elsewhere (see [`ESCAPE`]): it comes back.
    pub(super) escape: std::sync::atomic::AtomicBool,
    /// The arrangement changed here: send it to the other devices.
    pub(super) layout_changed: tokio::sync::Notify,
    /// The desk in use (its ID), if any.
    pub(super) active: Mutex<Option<String>>,
    /// Keys pressed while this computer's input is elsewhere (logged when
    /// it comes back: with the other side's count, it shows where typing
    /// went).
    pub(super) keys_sent: std::sync::atomic::AtomicU32,
    /// Set when RemoteSync quits: input goes back where it belongs first.
    pub(super) quit: tokio::sync::watch::Sender<bool>,
    /// Receiving links still open, and whether the watcher has given this
    /// computer's input back (for [`Node::stop_keyboard_mouse`] to wait on).
    pub(super) receiving: std::sync::atomic::AtomicUsize,
    pub(super) released: std::sync::atomic::AtomicBool,
}

impl State {
    /// Whether the desktop opened here still works: not opened (yet), or
    /// opened and its session still there.
    pub(super) fn desktop_working(&self) -> bool {
        match self.desktop.get() {
            None => true,
            Some(Ok(d)) => d.alive(),
            Some(Err(_)) => false,
        }
    }

    pub(super) fn desktop(&self) -> std::result::Result<Arc<dyn Desktop>, String> {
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
