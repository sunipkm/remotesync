//! Commands on desks: the screens' arrangement, and keyboard and mouse
//! sharing.

use std::sync::Arc;

use super::{Res, plain};
use crate::node::Node;

/// Places `device`'s screen with its top-left at (x, y) in the keyboard
/// and mouse arrangement (this computer's screen at 0, 0), or takes it out
/// (no position): in the desk `desk`, or (none) the desk in use.
pub(super) fn place_screen(
    node: &Arc<Node>,
    device: String,
    x: Option<i32>,
    y: Option<i32>,
    desk: Option<String>,
) -> Res<()> {
    match desk {
        Some(d) => node.place_screen_in(&d, &device, x.zip(y)),
        None => node.place_screen(&device, x.zip(y)),
    }
    .map_err(plain)
}

/// Saves the desk in use as a new desk named `name`, and uses it: its ID.
pub(super) fn save_desk_as(node: &Arc<Node>, name: String) -> Res<String> {
    node.save_desk_as(&name).map_err(plain)
}

/// Creates an empty desk named `name`, not in use: its ID.
pub(super) fn new_desk(node: &Arc<Node>, name: String) -> Res<String> {
    node.new_desk(&name).map_err(plain)
}

pub(super) fn rename_desk(node: &Arc<Node>, id: String, name: String) -> Res<()> {
    node.rename_desk(&id, &name).map_err(plain)
}

/// Chooses the desk `id`, on all its devices.
pub(super) fn use_desk(node: &Arc<Node>, id: String) -> Res<()> {
    node.use_desk(&id).map_err(plain)
}

/// Disconnects this computer from all desks, until a device of another desk
/// connects or a desk is chosen.
pub(super) fn disconnect_desks(node: &Arc<Node>) -> Res<()> {
    node.disconnect_desks().map_err(plain)
}

/// Deletes the desk `id`, on all its devices.
pub(super) fn delete_desk(node: &Arc<Node>, id: String) -> Res<()> {
    node.delete_desk(&id).map_err(plain)
}

/// Keep this screen on while another device at the desk is used.
pub(super) fn set_keep_screens_on(node: &Arc<Node>, on: bool) -> Res<()> {
    node.set_keep_screens_on(on).map_err(plain)
}

pub(super) fn set_keyboard_mouse(
    node: &Arc<Node>,
    allow_control: bool,
    natural_mouse: bool,
    natural_trackpad: bool,
) -> Res<()> {
    node.set_keyboard_mouse_options(allow_control, natural_mouse, natural_trackpad)
        .map_err(plain)
}

/// Asks the system for the permissions sharing needs (macOS).
pub(super) fn request_input_access(node: &Arc<Node>) -> Res<()> {
    node.request_keyboard_mouse_access();
    node.notify();
    Ok(())
}
