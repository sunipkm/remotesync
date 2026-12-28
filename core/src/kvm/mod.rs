//! Keyboard and mouse sharing, as the engine sees it: the settings and
//! what the UI shows ([`model`]), and the calls the app and the API make.
//! The sharing itself is in the desktop crate (`remotesync-desktop`), which
//! the app installs (see [`crate::desktop::install`]); the headless
//! client has none, and its calls say so.

use std::sync::Arc;

use anyhow::{Result, anyhow};

use crate::Locked;
use crate::node::Node;

mod model;
pub use model::*;

/// The service other devices' keyboards and mice come in by.
pub const SERVICE: &str = "remotesync.input/1";

const UNAVAILABLE: &str = "Keyboard and mouse sharing is not included in this build";

/// Keyboard and mouse sharing for one node, from the desktop crate.
pub trait Sharing: Send + Sync + 'static {
    /// The receiving service, the links to arranged devices and the
    /// pointer watcher. Once per process.
    fn start(&self);
    /// Gives back any keyboard and mouse held here or elsewhere (quitting).
    fn stop(&self);
    /// Asleep (`paused`) or awake again.
    fn pause(&self, paused: bool);
    /// Whether the desktop it works on still works (see `desktop.rs`).
    fn working(&self) -> bool;
    fn status(&self) -> Status;
    fn arranged_screens(&self) -> Vec<Screen>;
    fn request_access(&self);
    /// Places `device` in `desk` (none: the desk in use, see
    /// [`Node::place_screen`]), or takes it out.
    fn place_screen(&self, desk: Option<&str>, device: &str, at: Option<(i32, i32)>) -> Result<()>;
    /// The desk in use, if any.
    fn active_desk(&self) -> Option<String>;
    /// Saves the desk in use as a new desk named `name`, and uses it; its
    /// ID.
    fn save_desk_as(&self, name: &str) -> Result<String>;
    /// Creates an empty desk named `name`, not in use; its ID.
    fn new_desk(&self, name: &str) -> Result<String>;
    fn rename_desk(&self, id: &str, name: &str) -> Result<()>;
    /// Chooses the desk `id`, on all its devices.
    fn use_desk(&self, id: &str) -> Result<()>;
    /// Disconnects this computer from all desks, until a device of another
    /// desk connects or a desk is chosen.
    fn disconnect_desks(&self) -> Result<()>;
    /// A remote desktop session with a device began (see
    /// [`Node::has_desktop_session`]): the desks with both are not used
    /// until it ends.
    fn remote_desktop_began(&self);
    /// Deletes the desk `id`, on all its devices.
    fn delete_desk(&self, id: &str) -> Result<()>;
    fn set_keep_screens_on(&self, on: bool) -> Result<()>;
    fn set_options(
        &self,
        allow_control: bool,
        natural_mouse: bool,
        natural_trackpad: bool,
    ) -> Result<()>;
    /// For downcasting (tests reach the desktop crate's own type).
    fn as_any(&self) -> &dyn std::any::Any;
}

impl Node {
    /// This node's keyboard and mouse sharing, if this build has it.
    pub fn sharing(&self) -> Option<&Arc<dyn Sharing>> {
        self.sharing.get()
    }

    pub(crate) fn desktop_working(&self) -> bool {
        self.sharing().is_none_or(|s| s.working())
    }

    pub fn start_keyboard_mouse(&self) {
        if let Some(s) = self.sharing() {
            s.start();
        }
    }

    pub fn stop_keyboard_mouse(&self) {
        if let Some(s) = self.sharing() {
            s.stop();
        }
    }

    pub(crate) fn pause_keyboard_mouse(&self, paused: bool) {
        if let Some(s) = self.sharing() {
            s.pause(paused);
        }
    }

    pub fn keyboard_mouse_status(&self) -> Status {
        match self.sharing() {
            Some(s) => s.status(),
            None => Status {
                unavailable: Some(UNAVAILABLE.into()),
                ..Default::default()
            },
        }
    }

    pub fn arranged_screens(&self) -> Vec<Screen> {
        self.sharing()
            .map(|s| s.arranged_screens())
            .unwrap_or_default()
    }

    pub fn request_keyboard_mouse_access(&self) {
        if let Some(s) = self.sharing() {
            s.request_access();
        }
    }

    pub fn place_screen(&self, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        self.with_sharing(|s| s.place_screen(None, device, at))
    }

    /// Places `device` in the desk `desk`, in use or not, or takes it out.
    pub fn place_screen_in(&self, desk: &str, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        self.with_sharing(|s| s.place_screen(Some(desk), device, at))
    }

    pub fn set_keep_screens_on(&self, on: bool) -> Result<()> {
        self.with_sharing(|s| s.set_keep_screens_on(on))
    }

    /// The desks this computer is in (deleted ones left out), by name.
    pub fn desks(&self) -> Vec<DeskInfo> {
        let active = self.sharing().and_then(|s| s.active_desk());
        // Reachable directly: linked, taking input or not (as the desk in
        // use is chosen).
        let links = self.keyboard_mouse_status().links;
        let here = |d: &str| {
            matches!(
                links.get(d),
                Some(LinkStatus::Connected { .. } | LinkStatus::Refused { .. })
            )
        };
        let mut out: Vec<DeskInfo> = self
            .config
            .locked()
            .keyboard_mouse
            .desks
            .iter()
            .filter(|d| d.is_listed())
            .map(|d| {
                let session = d
                    .screens
                    .iter()
                    .find(|s| self.has_desktop_session(&s.device))
                    .map(|s| s.device.clone());
                DeskInfo {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    devices: d.screens.iter().map(|s| s.device.clone()).collect(),
                    active: active.as_deref() == Some(d.id.as_str()),
                    available: session.is_none()
                        && !d.screens.is_empty()
                        && d.screens.iter().all(|s| here(&s.device)),
                    session,
                    screens: d.screens.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.id.cmp(&b.id))
        });
        out
    }

    pub fn save_desk_as(&self, name: &str) -> Result<String> {
        self.with_sharing(|s| s.save_desk_as(name))
    }

    pub fn new_desk(&self, name: &str) -> Result<String> {
        self.with_sharing(|s| s.new_desk(name))
    }

    pub fn rename_desk(&self, id: &str, name: &str) -> Result<()> {
        self.with_sharing(|s| s.rename_desk(id, name))
    }

    pub fn use_desk(&self, id: &str) -> Result<()> {
        self.with_sharing(|s| s.use_desk(id))
    }

    pub fn disconnect_desks(&self) -> Result<()> {
        self.with_sharing(|s| s.disconnect_desks())
    }

    /// Disconnected from all desks, with none in use since.
    pub fn desks_disconnected(&self) -> bool {
        self.sharing().is_some_and(|s| s.active_desk().is_none())
            && self.config.locked().keyboard_mouse.disconnected.is_some()
    }

    pub fn delete_desk(&self, id: &str) -> Result<()> {
        self.with_sharing(|s| s.delete_desk(id))
    }

    pub fn set_keyboard_mouse_options(
        &self,
        allow_control: bool,
        natural_mouse: bool,
        natural_trackpad: bool,
    ) -> Result<()> {
        self.with_sharing(|s| s.set_options(allow_control, natural_mouse, natural_trackpad))
    }

    fn with_sharing<T>(&self, f: impl FnOnce(&Arc<dyn Sharing>) -> Result<T>) -> Result<T> {
        f(self.sharing().ok_or_else(|| anyhow!(UNAVAILABLE))?)
    }
}
