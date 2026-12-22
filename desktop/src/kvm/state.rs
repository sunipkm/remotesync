//! The runtime state, on the node.

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use remotesync_input::Desktop;
use tokio::sync::mpsc;

use remotesync_core::transport::PathWatch;

use super::*;

/// A link to an arranged device (the sharing side).
pub(crate) struct Link {
    pub(crate) tx: mpsc::UnboundedSender<ToTarget>,
    pub(crate) probe: PathWatch,
    /// Which link this is (a newer one may replace it).
    pub(crate) id: u64,
}

/// Runtime state, on the node.
#[derive(Default)]
pub struct State {
    pub(crate) desktop: OnceLock<std::result::Result<Arc<dyn Desktop>, String>>,
    /// This computer's displays as arranged, and when they were measured.
    pub(crate) screens: Mutex<Option<(Instant, Arc<Screens>)>>,
    pub(crate) links: Mutex<HashMap<String, Link>>,
    /// Devices a link is being made to (one attempt at a time each: a
    /// slow one finishing after a newer one must not undo it).
    pub(crate) linking: Mutex<std::collections::HashSet<String>>,
    pub(crate) status: Mutex<Status>,
    /// The last failure logged for each arranged device (each is logged
    /// once, not every few seconds).
    pub(crate) failures: Mutex<HashMap<String, String>>,
    /// Messages from arranged devices for the watcher: (device, message).
    pub(crate) events: Mutex<Option<std_mpsc::Sender<(String, ToSource)>>>,
    pub(crate) started: std::sync::atomic::AtomicBool,
    /// When each arranged device was last heard from (the sharing side).
    pub(crate) heard: Mutex<HashMap<String, Instant>>,
    /// When input was handed to a device, until it answers.
    pub(crate) entered: Mutex<HashMap<String, Instant>>,
    /// Devices that answered input arriving at once (see [`ENTER_ACK`]).
    pub(crate) quick: Mutex<std::collections::HashSet<String>>,
    /// Devices left alone until then (see [`COOL_DOWN`]).
    pub(crate) cool: Mutex<HashMap<String, Instant>>,
    /// Each device's displays as it last said (said once per link, so a
    /// device added to a desk while linked takes them from here).
    pub(crate) said: Mutex<HashMap<String, Vec<Rect>>>,
    /// When a TCP link last tried UDP (see [`UPGRADE_EVERY`]), and the
    /// tries under way (a link's own task holds `linking` while it's up).
    pub(crate) upgrade_tried: Mutex<HashMap<String, Instant>>,
    pub(crate) upgrading: Mutex<std::collections::HashSet<String>>,
    /// Screens on while the desk is in use (see `kvm/awake.rs`).
    pub(crate) awake: awake::State,
    pub(crate) next_link: std::sync::atomic::AtomicU64,
    /// The escape keys were pressed while this computer's input was
    /// elsewhere (see [`ESCAPE`]): it comes back.
    pub(crate) escape: std::sync::atomic::AtomicBool,
    /// The arrangement changed here: send it to the other devices.
    pub(crate) layout_changed: tokio::sync::Notify,
    /// The desk in use (its ID), if any.
    pub(crate) active: Mutex<Option<String>>,
    /// Since when this computer, disconnected from all desks, is on
    /// another network (see `network.rs`).
    pub(crate) elsewhere_since: Mutex<Option<Instant>>,
    /// Keys pressed while this computer's input is elsewhere (logged when
    /// it comes back: with the other side's count, it shows where typing
    /// went).
    pub(crate) keys_sent: std::sync::atomic::AtomicU32,
    /// Set when RemoteSync quits: input goes back where it belongs first.
    pub(crate) quit: tokio::sync::watch::Sender<bool>,
    /// Receiving links still open, and whether the watcher has given this
    /// computer's input back (for [`Kvm::stop_keyboard_mouse`] to wait on).
    pub(crate) receiving: std::sync::atomic::AtomicUsize,
    pub(crate) released: std::sync::atomic::AtomicBool,
}

impl State {
    /// Whether the desktop opened here still works: not opened (yet), or
    /// opened and its session still there.
    pub(crate) fn desktop_working(&self) -> bool {
        match self.desktop.get() {
            None => true,
            Some(Ok(d)) => d.alive(),
            Some(Err(_)) => false,
        }
    }

    pub(crate) fn desktop(&self) -> std::result::Result<Arc<dyn Desktop>, String> {
        self.desktop
            .get_or_init(|| {
                // A service's node (Windows, session 0): the console's
                // desktop, through the console agent; at the Linux login
                // screen, through its helper.
                if let Some(agent) = crate::console::agent_desktop() {
                    log::info!("keyboard and mouse: through a privileged helper");
                    return Ok(Arc::new(agent) as Arc<dyn Desktop>);
                }
                remotesync_input::open()
                    .map(Arc::from)
                    .map_err(|e| format!("{e:#}"))
            })
            .clone()
    }
}
