//! Commands on the account: signing in, its devices, enrollment keys and
//! collaborators, and its availability.

use std::sync::Arc;

use super::{Res, plain};
use crate::Locked;
use crate::node::Node;

/// Do not disturb for `minutes` with an optional reason, or no longer.
pub(super) fn set_busy(node: &Arc<Node>, minutes: Option<u32>, reason: Option<String>) -> Res<()> {
    node.set_busy(minutes, reason).map_err(plain)
}

pub(super) fn account_set_name(node: &Arc<Node>, name: Option<String>) -> Res<()> {
    node.set_display_name(name).map_err(plain)
}

pub(super) fn set_away_minutes(node: &Arc<Node>, minutes: u32) -> Res<()> {
    node.set_away_minutes(minutes).map_err(plain)
}

pub(super) fn account_sign_in(node: &Arc<Node>, server: String) -> Res<()> {
    node.sign_in(&server).map_err(plain)
}

pub(super) fn account_sign_out(node: &Arc<Node>) -> Res<()> {
    node.sign_out();
    Ok(())
}

/// The pending sign-in link (for the app to open again).
pub(super) fn account_sign_in_url(node: &Arc<Node>) -> Res<String> {
    match &node.account.locked().status {
        crate::account::Status::SignIn(u) => Ok(u.clone()),
        _ => Err("No sign-in in progress".into()),
    }
}

pub(super) fn account_approve(node: &Arc<Node>, key: String) -> Res<()> {
    node.approve_account_device(&key).map_err(plain)
}

pub(super) fn account_remove(node: &Arc<Node>, key: String) -> Res<()> {
    node.remove_account_device(&key).map_err(plain)
}

/// Renames one of the account's devices: this one here, another by asking
/// it (it has to be online).
pub(super) async fn account_rename(node: &Arc<Node>, key: String, name: String) -> Res<()> {
    node.rename_device(&key, &name).await.map_err(plain)
}

pub(super) fn account_invite(node: &Arc<Node>, login: String) -> Res<()> {
    node.invite_contact(&login).map_err(plain)
}

pub(super) fn account_answer(node: &Arc<Node>, account_id: u64, accept: bool) -> Res<()> {
    node.answer_invite(account_id, accept).map_err(plain)
}

pub(super) fn account_uncontact(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.remove_contact_account(account_id).map_err(plain)
}

pub(super) fn account_block(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.block_account(account_id).map_err(plain)
}

pub(super) fn account_unblock(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.unblock_account(account_id).map_err(plain)
}

/// A key for a managed device: never without capabilities.
pub(super) fn account_create_key(
    node: &Arc<Node>,
    name: String,
    hours: u32,
    caps: remotesync_coord::caps::Caps,
) -> Res<()> {
    node.create_enroll_key(&name, hours, caps.role(), Some(caps))
        .map_err(plain)
}

pub(super) fn take_over_device(node: &Arc<Node>, key: String) -> Res<()> {
    node.take_over_device(&key).map_err(plain)
}

pub(super) fn set_device_caps(
    node: &Arc<Node>,
    key: String,
    caps: remotesync_coord::caps::Caps,
) -> Res<()> {
    node.set_device_caps(&key, caps).map_err(plain)
}

pub(super) fn account_revoke_key(node: &Arc<Node>, id: String) -> Res<()> {
    node.revoke_enroll_key(&id).map_err(plain)
}

pub(super) fn account_clear_new_key(node: &Arc<Node>) -> Res<()> {
    node.account.locked().new_key = None;
    // The window shows it until told.
    node.notify();
    Ok(())
}
