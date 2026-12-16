//! Keyboard and mouse sharing, as the engine sees it: the settings and
//! what the UI shows ([`model`]), and the calls the app and the API make.
//! The sharing itself is in the desktop crate (`remotesync-desktop`), which
//! the app installs (see [`crate::desktop::install`]); the terminal-only
//! client has none, and its calls say so.

use std::sync::Arc;

use anyhow::{Result, anyhow};

use crate::node::Node;

mod model;
pub use model::*;

/// The service other devices' keyboards and mice come in by.
pub const SERVICE: &str = "remotesync.input/1";

const UNAVAILABLE: &str = "Keyboard and mouse sharing isn't in this build";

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
    fn place_screen(&self, device: &str, at: Option<(i32, i32)>) -> Result<()>;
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
        self.with_sharing(|s| s.place_screen(device, at))
    }

    pub fn set_keep_screens_on(&self, on: bool) -> Result<()> {
        self.with_sharing(|s| s.set_keep_screens_on(on))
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
