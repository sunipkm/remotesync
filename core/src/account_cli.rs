//! `remotesync login` and `remotesync account …`.

use crate::Locked;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::ids;
use remotesync_coord::proto::{DeviceInfo, DeviceStatus, Role};

use crate::account::Status;
use crate::cli::{AccountCmd, KeyCmd, OrgCmd};
use crate::identity;
use crate::node::Node;
use crate::term::outln;

/// Waits for the sign-in to finish, printing the link to open if the
/// server asks for a browser sign-in.
pub(crate) async fn wait_signed_in(node: &Arc<Node>) -> Result<()> {
    let mut shown = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        let (status, login, pending) = {
            let st = node.account.locked();
            (
                st.status.clone(),
                st.account.as_ref().map(|a| a.login.clone()),
                st.me
                    .as_ref()
                    .is_some_and(|m| m.status == DeviceStatus::Pending),
            )
        };
        match status {
            Status::SignIn(url) if !shown => {
                match node.account.locked().code.clone() {
                    Some(code) => outln!(
                        "One-time code: {code}\n\nOpen {url} on this or any other device, \
                         and enter the code.\n"
                    ),
                    None => outln!(
                        "To sign in, open this link in a browser on this or any other \
                         device:\n\n  {url}\n"
                    ),
                }
                outln!("Waiting…");
                shown = true;
            }
            Status::Online => {
                outln!("Signed in as @{}.", login.unwrap_or_default());
                if pending {
                    outln!(
                        "This device ({}, {}) is waiting for approval. On one of your devices, \
                         approve it under Devices, or run\n  remotesync account approve \"{}\"",
                        node.name(),
                        identity::short_id(node.id()),
                        node.name()
                    );
                }
                return Ok(());
            }
            Status::Denied(reason) => bail!("{reason}"),
            _ => {}
        }
        if tokio::time::Instant::now() > deadline {
            bail!("sign-in timed out");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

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

fn ago(ms: i64) -> String {
    if ms == 0 {
        return "never".into();
    }
    let s = (chrono::Utc::now().timestamp_millis() - ms).max(0) / 1000;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

fn print_status(node: &Node) {
    let st = node.account.locked();
    let server = st.server.clone().unwrap_or_default();
    match &st.account {
        Some(a) if a.owner => outln!("Signed in as @{} (Owner) on {server}", a.login),
        Some(a) => outln!("Signed in as @{} on {server}", a.login),
        None => outln!("Server: {server} ({:?})", st.status),
    }
    if let Some(org) = st.info.as_ref().and_then(|i| i.github_org.clone()) {
        outln!("Limited to members of {org}");
    }
    if !st.owners.is_empty() {
        let names: Vec<String> = st.owners.iter().map(|a| format!("@{}", a.login)).collect();
        outln!("Server Owners: {}", names.join(", "));
    }
    let my_key = st.me.as_ref().map(|m| m.key.clone()).unwrap_or_default();
    if let Some(me) = st.me.as_ref().filter(|m| m.role != Role::Both) {
        outln!("This device's role: {} only", me.role.as_str());
    }
    let manages = |d: &DeviceInfo| {
        d.caps
            .as_ref()
            .and_then(|c| c.peek())
            .is_some_and(|b| b.caps.manage)
    };
    let name_of = |key: &str| {
        st.devices
            .iter()
            .find(|d| d.key == key)
            .map_or_else(|| "a removed device".to_string(), |d| d.name.clone())
    };
    outln!("\nDevices:");
    for d in &st.devices {
        let id = ids::device_id(d).unwrap_or_default();
        let trust = match (d.key == my_key, d.role) {
            _ if d.status == DeviceStatus::Pending => "waiting for approval",
            (true, _) => "this device",
            (false, Role::Sender) => "sends only",
            (false, Role::Receiver) => "receives only",
            (false, Role::Both) => "",
        };
        let seen = if d.online {
            "online".to_string()
        } else {
            format!("seen {}", ago(d.last_seen_ms))
        };
        let fleet = match &d.manager {
            _ if manages(d) => "  manager".to_string(),
            Some(m) => format!("  fleet of {}", name_of(m)),
            None => String::new(),
        };
        outln!(
            "  {:<24} {}  {:<10} {:<12} {}{fleet}",
            d.name,
            identity::short_id(&id),
            seen,
            d.platform,
            trust
        );
    }
    if !st.contacts.accepted.is_empty() {
        outln!("\nCollaborators:");
        for c in &st.contacts.accepted {
            let online = c.devices.iter().filter(|d| d.online).count();
            outln!(
                "  @{:<24} {} device(s), {online} online{}",
                c.account.login,
                c.devices.len(),
                if c.account.owner || c.admin {
                    "  admin"
                } else {
                    ""
                }
            );
        }
    }
    for a in &st.contacts.invites_in {
        outln!(
            "\n@{} asks to collaborate: remotesync account answer {} [--decline]",
            a.login,
            a.login
        );
    }
    for a in &st.contacts.invites_out {
        outln!("Request to @{} not answered yet", a.login);
    }
    if !st.contacts.blocked.is_empty() {
        let names: Vec<String> = st
            .contacts
            .blocked
            .iter()
            .map(|a| format!("@{}", a.login))
            .collect();
        outln!("Blocked: {}", names.join(", "));
    }
    if !st.keys.is_empty() {
        outln!("\nEnrollment keys:");
        for k in &st.keys {
            let expiry = if k.expires_ms == 0 {
                "never expires".to_string()
            } else {
                let left = (k.expires_ms - chrono::Utc::now().timestamp_millis()) / 3_600_000;
                format!("expires in {left} h")
            };
            outln!(
                "  {}  {:<24} {:<8} {expiry}",
                remotesync_coord::keys::fingerprint(&k.id),
                k.label,
                k.role.as_str()
            );
        }
    }
}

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
        AccountCmd::Caps { device, json } => {
            let d = find_device(node, &device)?;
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
        }
        AccountCmd::Key { cmd } => match cmd {
            KeyCmd::Create { name, hours, role } => {
                // Never a key without capabilities: its role's; on a
                // manager, for its fleet, giving the manager all of them.
                let caps = match as_manager(node) {
                    Some((_, my_id)) => fleet_key_caps(role, &my_id),
                    None => remotesync_coord::caps::Caps::preset(role),
                };
                node.account.locked().server_error = None;
                node.create_enroll_key(&name, hours, role, Some(caps))?;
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
            }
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

/// `remotesync probe`: connects through the account only and reports the
/// path and throughput, for comparing networks (see docs/NAT-TESTING.md).
/// The organization the user named (by login, without regard to case).
fn find_org(node: &Node, login: &str) -> Result<remotesync_coord::proto::Org> {
    let st = node.account.locked();
    if st.orgs.is_empty() {
        bail!(
            "this account belongs to no organization on the server, or the server requires an update"
        );
    }
    st.orgs
        .iter()
        .find(|o| o.login.eq_ignore_ascii_case(login.trim_start_matches('@')))
        .cloned()
        .ok_or_else(|| {
            let names: Vec<&str> = st.orgs.iter().map(|o| o.login.as_str()).collect();
            anyhow!("not one of your organizations: {}", names.join(", "))
        })
}

/// The directory's readers, as `org` prints and takes them.
fn readers(admins: bool) -> &'static str {
    if admins { "admins" } else { "members" }
}

/// `remotesync account org …`.
async fn org(node: &Arc<Node>, cmd: OrgCmd) -> Result<()> {
    match cmd {
        OrgCmd::List => {
            let orgs = node.account.locked().orgs.clone();
            if orgs.is_empty() {
                outln!("This account belongs to no organization on the server.");
            }
            for o in orgs {
                let role = if o.admin {
                    "admin"
                } else if o.inviter {
                    "inviter"
                } else {
                    "member"
                };
                outln!(
                    "{}  {role}  directory seen by {}  direct messages {}  invitations {}",
                    o.login,
                    readers(o.settings.directory_for_admins),
                    if o.settings.direct_messages {
                        "on"
                    } else {
                        "by invitation"
                    },
                    match (o.invites, o.settings.vetted) {
                        (false, _) => "off",
                        (true, true) => "vetted",
                        (true, false) => "open",
                    }
                );
                if !o.staff.is_empty() {
                    let staff: Vec<String> = o
                        .staff
                        .iter()
                        .map(|m| {
                            format!(
                                "@{} ({})",
                                m.account.login,
                                if m.admin { "admin" } else { "inviter" }
                            )
                        })
                        .collect();
                    outln!("    {}", staff.join(", "));
                }
            }
        }
        OrgCmd::Members { org, query } => {
            let o = find_org(node, &org)?;
            let query = query.unwrap_or_default();
            let mut page = 0;
            let mut count = 0usize;
            loop {
                let p = node.directory(o.id, &query, page).await?;
                for m in &p.members {
                    let mut tags = Vec::new();
                    if m.admin {
                        tags.push("admin");
                    }
                    if m.inviter {
                        tags.push("inviter");
                    }
                    let name = m.account.name.as_deref().unwrap_or("");
                    let tags = if tags.is_empty() {
                        String::new()
                    } else {
                        format!("  ({})", tags.join(", "))
                    };
                    outln!("@{}  {name}{tags}", m.account.login);
                }
                count += p.members.len();
                if !p.more {
                    break;
                }
                page += 1;
            }
            if count == 0 {
                outln!("No member found.");
            }
        }
        OrgCmd::Converse { org, login } => {
            let o = find_org(node, &org)?;
            let m = find_member(node, &o, &login).await?;
            node.converse(m.account.id, o.id).await?;
            outln!(
                "You and @{} may now message each other: remotesync msg {} <text>",
                m.account.login,
                m.account.login
            );
        }
        OrgCmd::Invite { org, invitee } => {
            let o = find_org(node, &org)?;
            if node.invite_member(o.id, &invitee).await? {
                outln!(
                    "Requested an invitation of {invitee} to {}. An Admin or Inviter must approve it first.",
                    o.login
                );
            } else {
                outln!("GitHub sent {invitee} an invitation to {}.", o.login);
            }
        }
        OrgCmd::Requests => {
            let (to_decide, mine, orgs) = {
                let st = node.account.locked();
                (
                    st.to_decide.clone(),
                    st.my_requests.clone(),
                    st.orgs.clone(),
                )
            };
            let org_login = |id: u64| {
                orgs.iter()
                    .find(|o| o.id == id)
                    .map_or_else(|| "?".to_string(), |o| o.login.clone())
            };
            if to_decide.is_empty() && mine.is_empty() {
                outln!("No invitation requests.");
            }
            if !to_decide.is_empty() {
                outln!("To decide (remotesync account org approve|decline <number>):");
            }
            for r in &to_decide {
                outln!(
                    "  {}  @{} asks to invite {} to {}",
                    r.id,
                    r.from.login,
                    r.invitee,
                    org_login(r.org)
                );
            }
            if !mine.is_empty() {
                outln!("Yours:");
            }
            for r in &mine {
                use remotesync_coord::proto::RequestState as S;
                let state = match &r.state {
                    S::Pending => "waiting for approval".to_string(),
                    S::Sent { by } => format!("approved by @{}, sent", by.login),
                    S::Declined { by } => format!("declined by @{}", by.login),
                    S::Failed { by, why } => format!("approved by @{}, but {why}", by.login),
                    S::Expired => "expired".to_string(),
                };
                outln!("  {} to {}: {state}", r.invitee, org_login(r.org));
            }
        }
        OrgCmd::Approve { request } => {
            node.decide(request, true).await?;
            outln!("Approved: GitHub sent the invitation.");
        }
        OrgCmd::Decline { request } => {
            node.decide(request, false).await?;
            outln!("Declined.");
        }
        OrgCmd::Role { org, login, role } => {
            use remotesync_coord::proto::OrgRole;
            let o = find_org(node, &org)?;
            let m = find_member(node, &o, &login).await?;
            let r = match role.as_str() {
                "admin" => Some(OrgRole::Admin),
                "inviter" => Some(OrgRole::Inviter),
                _ => None,
            };
            node.set_role(o.id, m.account.id, r)?;
            outln!("@{}: {role} of {}.", m.account.login, o.login);
        }
        OrgCmd::Set {
            org,
            directory,
            direct,
            invitations,
        } => {
            let o = find_org(node, &org)?;
            let mut settings = o.settings.clone();
            if directory.is_none() && direct.is_none() && invitations.is_none() {
                bail!(
                    "nothing to change: give --directory members|admins, --direct on|invitation or --invitations open|vetted"
                );
            }
            if let Some(d) = &directory {
                settings.directory_for_admins = d == "admins";
            }
            if let Some(d) = &direct {
                settings.direct_messages = d == "on";
            }
            if let Some(i) = &invitations {
                settings.vetted = i == "vetted";
            }
            node.set_org_settings(o.id, settings)?;
            outln!("{}: settings changed.", o.login);
        }
    }
    Ok(())
}

/// A member of `o` by login, from its directory.
async fn find_member(
    node: &Arc<Node>,
    o: &remotesync_coord::proto::Org,
    login: &str,
) -> Result<remotesync_coord::proto::Member> {
    let login = login.trim_start_matches('@');
    let page = node.directory(o.id, login, 0).await?;
    page.members
        .into_iter()
        .find(|m| m.account.login.eq_ignore_ascii_case(login))
        .ok_or_else(|| anyhow!("no member @{login} of {} has signed in", o.login))
}

pub(crate) async fn probe(node: &Arc<Node>, query: &str, mb: u64) -> Result<()> {
    use crate::protocol::{Msg, Request, read_msg, write_msg};
    use tokio::io::AsyncWriteExt;

    require_online(node)?;
    let d = find_device(node, query)?;
    if !d.online {
        bail!("{} is offline", d.name);
    }
    let relay_only = std::env::var_os("REMOTESYNC_RELAY_ONLY").is_some();
    outln!(
        "Probing {} ({}) through the account{}",
        d.name,
        d.platform,
        if relay_only { ", relay only" } else { "" }
    );
    let t0 = std::time::Instant::now();
    // A path of our own first (see `punched.rs`), as connections go;
    // REMOTESYNC_PROBE_IROH=1 measures iroh's.
    let own = if relay_only || std::env::var_os("REMOTESYNC_PROBE_IROH").is_some() {
        None
    } else {
        match node.connect_punched(&d.key).await {
            Ok(s) => Some(s),
            Err(e) => {
                outln!("no direct path: {e:#}");
                None
            }
        }
    };
    let mut s = match own {
        Some(s) => s,
        None => node.connect_remote(&d.key).await?,
    };
    let probe = s.path();
    outln!(
        "connected in {:.2} s over {}",
        t0.elapsed().as_secs_f64(),
        probe.kind()
    );

    let total = mb << 20;
    write_msg(&mut s, &Msg::Request(Request::Probe { bytes: total })).await?;
    let chunk = vec![0x5au8; 256 << 10];
    let start = std::time::Instant::now();
    let (mut sent, mut tick_bytes, mut tick) = (0u64, 0u64, std::time::Instant::now());
    let mut first_direct: Option<f64> = None;
    let mut per_path: std::collections::BTreeMap<String, (u64, f64)> = Default::default();
    while sent < total {
        let n = chunk.len().min((total - sent) as usize);
        s.write_all(&chunk[..n]).await?;
        sent += n as u64;
        tick_bytes += n as u64;
        let dt = tick.elapsed().as_secs_f64();
        if dt >= 1.0 || sent == total {
            let kind = probe.kind().to_string();
            if (kind == "direct" || kind == "punched") && first_direct.is_none() {
                first_direct = Some(t0.elapsed().as_secs_f64());
            }
            let e = per_path.entry(kind.clone()).or_default();
            e.0 += tick_bytes;
            e.1 += dt;
            outln!(
                "  {:>5.1} s  {:>8.1} MB  {:>7.1} Mbit/s  {kind}",
                start.elapsed().as_secs_f64(),
                sent as f64 / 1e6,
                tick_bytes as f64 * 8.0 / dt / 1e6
            );
            tick_bytes = 0;
            tick = std::time::Instant::now();
        }
    }
    match tokio::time::timeout(Duration::from_secs(60), read_msg(&mut s)).await {
        Ok(Ok(Msg::Accepted)) => {}
        Ok(Ok(Msg::Rejected(r))) | Ok(Ok(Msg::Error(r))) => bail!("{} refused: {r}", d.name),
        Ok(Ok(other)) => bail!("unexpected reply {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no answer after sending"),
    }
    let secs = start.elapsed().as_secs_f64();
    s.finish().await;
    outln!(
        "\n{} MB in {secs:.1} s: {:.1} Mbit/s average",
        mb,
        total as f64 * 8.0 / secs / 1e6
    );
    match first_direct {
        Some(t) => outln!("direct path from {t:.1} s after starting to connect"),
        None => outln!("no direct path formed"),
    }
    for (path, (bytes, t)) in per_path {
        outln!(
            "  {path}: {:.1} Mbit/s over {t:.1} s",
            bytes as f64 * 8.0 / t / 1e6
        );
    }
    Ok(())
}

/// `rss auth login`: asks for the server (unless known or given) and how
/// to sign in (unless told), then signs in through `remotesync login`.
pub(crate) fn rss_login(
    server: Option<String>,
    web: bool,
    with_token: bool,
    key: Option<String>,
) -> Result<i32> {
    use std::io::{BufRead, IsTerminal, Read, Write};
    let ask = |q: &str| -> Result<String> {
        eprint!("{q}");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim().to_string())
    };
    let known = crate::config::Config::load(&crate::config::home_dir())
        .ok()
        .and_then(|c| c.account.map(|a| a.server));
    let server = match server.or(known) {
        Some(s) => s,
        None => {
            let s = ask("? Server (e.g. https://sync.example.org): ")?;
            if s.is_empty() {
                bail!("no server given");
            }
            if s.contains("://") {
                s
            } else {
                format!("https://{s}")
            }
        }
    };
    let mut args = vec!["login".to_string(), server.clone()];
    let keys = crate::cli::is_terminal_build();
    if let Some(k) = key {
        args.extend(["--key".into(), k]);
    } else if with_token {
        let mut t = String::new();
        std::io::stdin().read_to_string(&mut t)?;
        args.extend(["--github-token".into(), t.trim().to_string()]);
    } else if web {
        args.push("--code".into());
    } else {
        if !std::io::stdin().is_terminal() {
            bail!("choose how to sign in: --web, --with-token (reading stdin) or --key KEY");
        }
        eprintln!("? Choose how to sign in to {server}:");
        eprintln!("  1. With a web browser: a code to enter on GitHub, on any device");
        eprintln!(
            "  2. Paste a GitHub token (scopes read:user, and read:org if the server requires an organization)"
        );
        if keys {
            eprintln!(
                "  3. An enrollment key from one of your devices (Devices → Add a Managed Device…, or `remotesync account key create`)"
            );
        }
        match ask("  Choose [1]: ")?.as_str() {
            "" | "1" => args.push("--code".into()),
            "2" => {
                let t = rpassword::prompt_password("? Paste your token (hidden): ")?;
                if t.trim().is_empty() {
                    bail!("no token given");
                }
                args.extend(["--github-token".into(), t.trim().to_string()]);
            }
            "3" if keys => {
                let k = ask("? Enrollment key (rsk_…): ")?;
                args.extend(["--key".into(), k]);
            }
            other => bail!("no choice {other:?}"),
        }
    }
    let mut argv = vec!["remotesync".to_string()];
    argv.extend(args);
    crate::cli::run_args(argv);
    Ok(0)
}
