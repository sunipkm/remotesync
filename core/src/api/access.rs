//! Commands on tunnels, SSH and who may use them.

use std::sync::Arc;

use super::{Res, plain};
use crate::node::Node;

/// Writes the ssh entries for the account's devices (`<name>.rs`, through
/// RemoteSync), as `remotesync ssh-config` does: what it did, to show.
pub(super) fn write_ssh_config(node: &Arc<Node>) -> Res<String> {
    let hosts = node.ssh_hosts().map_err(plain)?;
    Ok(match hosts.first() {
        None => "No devices yet".into(),
        Some(first) => format!("Added {}. To connect, run: ssh {first}", hosts.join(", ")),
    })
}

/// Lets the account's other devices tunnel here (ssh, port forwards), or not.
pub(super) fn set_tunnel_allow(node: &Arc<Node>, allow: bool) -> Res<()> {
    let what = if allow { "on" } else { "off" };
    node.tunnel_settings(&[what.to_string()], true)
        .map(|_| ())
        .map_err(plain)
}

/// Sets the listening ports here (or, `listen`, the incoming ones):
/// `none`, `any`, or `22, 5432, 8000-8100` (`udp/53` for UDP).
pub(super) fn set_tunnel_ports(node: &Arc<Node>, listen: bool, ports: String) -> Res<()> {
    node.set_tunnel_ports(listen, &ports).map_err(plain)
}

/// The collaborators let in to `device` (an ID), a user device of the
/// account: this one, or another while it's online.
pub(super) async fn device_guests(
    node: &Arc<Node>,
    device: String,
) -> Res<Vec<crate::guests::Guest>> {
    node.device_guests(&device).await.map_err(plain)
}

/// Lets the collaborator `account_id` in to `device`: over SSH, to `ports`
/// (`5432, 8000-8100, udp/53`), or both. The list after.
pub(super) async fn give_access(
    node: &Arc<Node>,
    device: String,
    account_id: u64,
    ssh: bool,
    ports: String,
) -> Res<Vec<crate::guests::Guest>> {
    node.give_access(&device, account_id, ssh, &ports)
        .await
        .map_err(plain)
}

/// Takes the collaborator's access to `device` away. The list after.
pub(super) async fn remove_access(
    node: &Arc<Node>,
    device: String,
    account_id: u64,
) -> Res<Vec<crate::guests::Guest>> {
    node.remove_access(&device, account_id).await.map_err(plain)
}
