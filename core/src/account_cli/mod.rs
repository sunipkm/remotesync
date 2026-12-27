//! `remotesync login`, `remotesync logout`, `remotesync probe` and
//! `remotesync account …`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::ids;
use remotesync_coord::proto::{DeviceInfo, DeviceStatus, Role};

use crate::Locked;
use crate::account::Status;
use crate::cli::{AccountCmd, KeyCmd, OrgCmd};
use crate::node::Node;
use crate::term::outln;

mod org;
mod probe;
mod sign_in;
mod status;

use org::org;
pub(crate) use probe::probe;
pub(crate) use sign_in::{login, logout, rss_login};
use status::print_status;

fn require_online(node: &Node) -> Result<()> {
    let st = node.account.locked();
    match &st.status {
        Status::Online => Ok(()),
        Status::SignedOut => bail!("Not signed in (see `remotesync login`)"),
        Status::SignIn(url) => bail!("Sign-in not finished: open {url}"),
        Status::Denied(r) => bail!("{r} Sign in again with `remotesync login`."),
        Status::Connecting => bail!("Could not reach the coordination server"),
        Status::Offline(e) => bail!("Could not reach the coordination server: {e}"),
        Status::Unverified(e) => bail!(
            "The coordination server was rejected: {e}. Sign out and sign in again only if the \
             server's database was replaced."
        ),
    }
}

/// Finds one of the account's devices by name, short ID or key prefix.
fn find_device(node: &Node, query: &str) -> Result<DeviceInfo> {
    let st = node.account.locked();
    let q = query.to_lowercase().replace('-', "");
    let matches: Vec<&DeviceInfo> = st
        .devices
        .iter()
        .filter(|d| {
            d.name.to_lowercase() == query.to_lowercase()
                || d.key.starts_with(&q)
                || ids::device_id(d).is_ok_and(|id| id.starts_with(&q))
        })
        .collect();
    match matches.as_slice() {
        [d] => Ok((*d).clone()),
        [] => bail!("no device of your account matches {query:?}"),
        _ => bail!("{query:?} matches several devices: give the device ID"),
    }
}

/// This device's capabilities, if it is a manager (a managed device with
/// Manage), with its device ID.
fn as_manager(node: &Node) -> Option<(remotesync_coord::caps::Caps, String)> {
    let st = node.account.locked();
    let me = st.me.as_ref().filter(|m| !m.user)?;
    let caps = me.caps.as_ref()?.peek()?.caps;
    caps.manage
        .then(|| Some((caps, ids::device_id(me).ok()?)))?
}

/// What a manager's key gives a device of its fleet: `role`'s
/// capabilities, and everything of them to the manager.
fn fleet_key_caps(role: Role, manager_id: &str) -> remotesync_coord::caps::Caps {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Names, Who};
    Caps {
        accept: Accept::Selection(vec![Entry::new(
            Who::Device(manager_id.to_string()),
            Gets {
                receive: true,
                send: true,
                browse: true,
                stream_in: true,
                services: Names::Any,
                topics: Names::Any,
                commands: Names::Any,
                ..Gets::default()
            },
        )]),
        ..Caps::preset(role)
    }
}

fn contact_account(node: &Node, login: &str) -> Result<u64> {
    let login = login.trim_start_matches('@').to_lowercase();
    let st = node.account.locked();
    st.contacts
        .accepted
        .iter()
        .map(|c| &c.account)
        .chain(st.contacts.invites_in.iter())
        .chain(st.contacts.invites_out.iter())
        .chain(st.contacts.blocked.iter())
        .find(|a| a.login.to_lowercase() == login)
        .map(|a| a.id)
        .ok_or_else(|| anyhow!("no collaborator or request from @{login}"))
}

/// `remotesync account …`.
pub(crate) async fn run(node: &Arc<Node>, cmd: Option<AccountCmd>) -> Result<()> {
    require_online(node)?;
    match cmd.unwrap_or(AccountCmd::Status) {
        AccountCmd::Status => print_status(node),
        AccountCmd::Approve { device } => {
            let d = find_device(node, &device)?;
            if d.status != DeviceStatus::Pending {
                bail!("{} is not waiting for approval", d.name);
            }
            node.approve_account_device(&d.key)?;
            outln!("Approved {}. It is now one of your devices.", d.name);
        }
        AccountCmd::Remove { device } => {
            let d = find_device(node, &device)?;
            node.remove_account_device(&d.key)?;
            outln!("Removed {} from your account.", d.name);
        }
        AccountCmd::Rename { device, name } => {
            let d = find_device(node, &device)?;
            node.rename_device(&d.key, &name).await?;
            outln!("Renamed {} to {name}.", d.name);
        }
        AccountCmd::Add { login } => {
            node.invite_contact(&login)?;
            outln!(
                "Asked @{} to collaborate. The request is shown when @{} is next online, or signs in for the first time.",
                login.trim_start_matches('@'),
                login.trim_start_matches('@')
            );
        }
        AccountCmd::Answer { login, decline } => {
            node.answer_invite(contact_account(node, &login)?, !decline)?;
            outln!("{}", if decline { "Declined." } else { "Accepted." });
        }
        AccountCmd::Block { login } => {
            node.block_account(contact_account(node, &login)?)?;
            outln!("Blocked @{}.", login.trim_start_matches('@'));
        }
        AccountCmd::Unblock { login } => {
            node.unblock_account(contact_account(node, &login)?)?;
            outln!("Unblocked @{}.", login.trim_start_matches('@'));
        }
        AccountCmd::Drop { login } => {
            node.remove_contact_account(contact_account(node, &login)?)?;
            outln!(
                "No longer collaborating with @{}.",
                login.trim_start_matches('@')
            );
        }
        AccountCmd::Org { cmd } => org(node, cmd.unwrap_or(OrgCmd::List)).await?,
        AccountCmd::Caps { device, json } => caps(node, &device, json)?,
        AccountCmd::Key { cmd } => match cmd {
            KeyCmd::Create { name, hours, role } => create_key(node, &name, hours, role).await?,
            KeyCmd::List => print_status(node),
            KeyCmd::Revoke { fingerprint } => {
                node.revoke_enroll_key(&remotesync_coord::keys::id_from(&fingerprint))?;
                outln!("Revoked {fingerprint}.");
            }
        },
    }
    // Let requests reach the server before the process exits.
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}

/// `remotesync account caps`: shows `device`'s capabilities, or sets them.
fn caps(node: &Node, device: &str, json: Option<String>) -> Result<()> {
    let d = find_device(node, device)?;
    match json {
        None => {
            let caps = d
                .caps
                .as_ref()
                .and_then(|c| c.peek())
                .map(|b| b.caps)
                .ok_or_else(|| anyhow!("{} has no capabilities (a user device)", d.name))?;
            outln!("{}", serde_json::to_string_pretty(&caps)?);
        }
        Some(json) => {
            let json = if json == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                json
            };
            let caps: remotesync_coord::caps::Caps =
                serde_json::from_str(&json).map_err(|e| anyhow!("capabilities: {e}"))?;
            node.set_device_caps(&d.key, caps)?;
            outln!("Sent {}'s capabilities to the server.", d.name);
        }
    }
    Ok(())
}

/// `remotesync account key create`.
async fn create_key(node: &Arc<Node>, name: &str, hours: u32, role: Role) -> Result<()> {
    // Never a key without capabilities: its role's; on a
    // manager, for its fleet, giving the manager all of them.
    let caps = match as_manager(node) {
        Some((_, my_id)) => fleet_key_caps(role, &my_id),
        None => remotesync_coord::caps::Caps::preset(role),
    };
    node.account.locked().server_error = None;
    node.create_enroll_key(name, hours, role, Some(caps))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let new = loop {
        if let Some(k) = node.account.locked().new_key.take() {
            break k;
        }
        // A refusal (not a user device, a name in use…).
        if let Some(e) = node.account.locked().server_error.take() {
            bail!("{e}");
        }
        if tokio::time::Instant::now() > deadline {
            bail!("the server did not answer");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let server = node.account.locked().server.clone().unwrap_or_default();
    let expiry = match hours {
        0 => "never expires".to_string(),
        h => format!("expires in {h} h"),
    };
    outln!(
        "Enrollment key “{}” ({}, one {} device, {expiry}). Shown only now:\n\n  {}\n\n\
         On the device:\n  remotesync-cli login {server} --key {}",
        new.name,
        remotesync_coord::keys::fingerprint(&new.id),
        role.as_str(),
        new.key,
        new.key
    );
    Ok(())
}
