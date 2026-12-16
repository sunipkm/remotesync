//! Builds without the desktop (terminal-only): no keyboard and mouse to
//! share, and none taken in. The node's calls stay, doing nothing; a
//! device asking for the input service here is told there's none.

use std::sync::Arc;

use anyhow::{Result, bail};

use super::{Screen, Status};
use crate::node::Node;

const UNAVAILABLE: &str = "Keyboard and mouse sharing isn't in this build";

impl Node {
    pub(crate) fn desktop_working(&self) -> bool {
        true
    }

    pub fn start_keyboard_mouse(self: &Arc<Self>) {}

    pub fn stop_keyboard_mouse(&self) {}

    pub(crate) fn pause_keyboard_mouse(&self, _paused: bool) {}

    pub fn keyboard_mouse_status(&self) -> Status {
        Status {
            unavailable: Some(UNAVAILABLE.into()),
            ..Default::default()
        }
    }

    pub fn request_keyboard_mouse_access(&self) {}

    pub fn arranged_screens(&self) -> Vec<Screen> {
        Vec::new()
    }

    pub fn place_screen(&self, _device: &str, _at: Option<(i32, i32)>) -> Result<()> {
        bail!(UNAVAILABLE)
    }

    pub fn set_keep_screens_on(&self, _on: bool) -> Result<()> {
        bail!(UNAVAILABLE)
    }

    pub fn set_keyboard_mouse_options(
        &self,
        _allow_control: bool,
        _natural_mouse: bool,
        _natural_trackpad: bool,
    ) -> Result<()> {
        bail!(UNAVAILABLE)
    }
}
