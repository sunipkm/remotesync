//! `remotesync login` and `remotesync account …`.

use crate::Locked;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use remotesync_coord::ids;
use remotesync_coord::proto::{DeviceInfo, DeviceStatus, Role};

use crate::account::Status;
use crate::cli::{AccountCmd, KeyCmd};
use crate::identity;
use crate::node::Node;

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
                println!(
                    "Open this link in a browser, on this or any other device, to sign in:\n\n  {url}\n"
                );
                println!("Waiting…");
                shown = true;
            }
            Status::Online => {
                println!("Signed in as @{}.", login.unwrap_or_default());
                if pending {
                    println!(
                        "This device ({} , {}) needs approval. On one of your devices run\n  \
                         remotesync account approve \"{}\"\nor use Settings → Account, and \
                         confirm the same code on both. Keep this device running (e.g. \
                         `remotesync daemon`) meanwhile.",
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
        Status::Connecting => bail!("Couldn't reach the account server"),
        Status::Offline(e) => bail!("Couldn't reach the account server: {e}"),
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
        _ => bail!("{query:?} matches several devices; use its ID"),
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
        Some(a) if a.admin => println!("Signed in as @{} (admin) on {server}", a.login),
        Some(a) => println!("Signed in as @{} on {server}", a.login),
        None => println!("Server: {server} ({:?})", st.status),
    }
    if let Some(org) = st.info.as_ref().and_then(|i| i.github_org.clone()) {
        println!("Limited to members of {org}");
    }
    if !st.admins.is_empty() {
        let names: Vec<String> = st.admins.iter().map(|a| format!("@{}", a.login)).collect();
        println!("Server admins: {}", names.join(", "));
    }
    let my_key = st.me.as_ref().map(|m| m.key.clone()).unwrap_or_default();
    if let Some(me) = st.me.as_ref().filter(|m| m.role != Role::Both) {
        println!("This device's role: {} only", me.role.as_str());
    }
    println!("\nDevices:");
    for d in &st.devices {
        let id = ids::device_id(d).unwrap_or_default();
        let trust = match (d.key == my_key, d.role) {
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
        println!(
            "  {:<24} {}  {:<10} {:<12} {}",
            d.name,
            identity::short_id(&id),
            seen,
            d.platform,
            trust
        );
    }
    if !st.contacts.accepted.is_empty() {
        println!("\nCollaborators:");
        for c in &st.contacts.accepted {
            let online = c.devices.iter().filter(|d| d.online).count();
            println!(
                "  @{:<24} {} device(s), {online} online{}",
                c.account.login,
                c.devices.len(),
                if c.account.admin { "  admin" } else { "" }
            );
        }
    }
    for a in &st.contacts.invites_in {
        println!(
            "\n@{} wants to collaborate: remotesync account answer {} [--decline]",
            a.login, a.login
        );
    }
    for a in &st.contacts.invites_out {
        println!("Request to @{} not answered yet", a.login);
    }
    if !st.contacts.blocked.is_empty() {
        let names: Vec<String> = st
            .contacts
            .blocked
            .iter()
            .map(|a| format!("@{}", a.login))
            .collect();
        println!("Blocked: {}", names.join(", "));
    }
    if !st.keys.is_empty() {
        println!("\nEnrollment keys:");
        for k in &st.keys {
            let expiry = if k.expires_ms == 0 {
                "never expires".to_string()
            } else {
                let left = (k.expires_ms - chrono::Utc::now().timestamp_millis()) / 3_600_000;
                format!("expires in {left} h")
            };
            println!(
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
        AccountCmd::Remove { device } => {
            let d = find_device(node, &device)?;
            node.remove_account_device(&d.key)?;
            println!("Removed {} from your account.", d.name);
        }
        AccountCmd::Rename { device, name } => {
            let d = find_device(node, &device)?;
            node.rename_account_device(&d.key, &name)?;
            println!("Renamed {} to {name}.", d.name);
        }
        AccountCmd::Add { login } => {
            node.invite_contact(&login)?;
            println!(
                "Asked @{} to collaborate; they'll see it next time they're online.",
                login.trim_start_matches('@')
            );
        }
        AccountCmd::Answer { login, decline } => {
            node.answer_invite(contact_account(node, &login)?, !decline)?;
            println!("{}", if decline { "Declined." } else { "Accepted." });
        }
        AccountCmd::Block { login } => {
            node.block_account(contact_account(node, &login)?)?;
            println!("Blocked @{}.", login.trim_start_matches('@'));
        }
        AccountCmd::Unblock { login } => {
            node.unblock_account(contact_account(node, &login)?)?;
            println!("Unblocked @{}.", login.trim_start_matches('@'));
        }
        AccountCmd::Drop { login } => {
            node.remove_contact_account(contact_account(node, &login)?)?;
            println!(
                "No longer collaborating with @{}.",
                login.trim_start_matches('@')
            );
        }
        AccountCmd::Key { cmd } => match cmd {
            KeyCmd::Create { name, hours, role } => {
                node.create_enroll_key(&name, hours, role)?;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let new = loop {
                    if let Some(k) = node.account.locked().new_key.take() {
                        break k;
                    }
                    if tokio::time::Instant::now() > deadline {
                        bail!("the server didn't answer");
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                };
                let server = node.account.locked().server.clone().unwrap_or_default();
                let expiry = match hours {
                    0 => "never expires".to_string(),
                    h => format!("expires in {h} h"),
                };
                println!(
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
                println!("Revoked {fingerprint}.");
            }
        },
    }
    // Let requests reach the server before the process exits.
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}

/// `remotesync probe`: connects through the account only and reports the
/// path and throughput, for comparing networks (see docs/NAT-TESTING.md).
pub(crate) async fn probe(node: &Arc<Node>, query: &str, mb: u64) -> Result<()> {
    use crate::protocol::{Msg, Request, read_msg, write_msg};
    use tokio::io::AsyncWriteExt;

    require_online(node)?;
    let d = find_device(node, query)?;
    if !d.online {
        bail!("{} is offline", d.name);
    }
    let relay_only = std::env::var_os("REMOTESYNC_RELAY_ONLY").is_some();
    println!(
        "Probing {} ({}) through the account{}",
        d.name,
        d.platform,
        if relay_only { ", relay only" } else { "" }
    );
    let t0 = std::time::Instant::now();
    let mut s = node.connect_remote(&d.key).await?;
    let probe = s.probe();
    println!(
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
            if kind == "direct" && first_direct.is_none() {
                first_direct = Some(t0.elapsed().as_secs_f64());
            }
            let e = per_path.entry(kind.clone()).or_default();
            e.0 += tick_bytes;
            e.1 += dt;
            println!(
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
    println!(
        "\n{} MB in {secs:.1} s: {:.1} Mbit/s average",
        mb,
        total as f64 * 8.0 / secs / 1e6
    );
    match first_direct {
        Some(t) => println!("direct path from {t:.1} s after starting to connect"),
        None => println!("no direct path formed"),
    }
    for (path, (bytes, t)) in per_path {
        println!(
            "  {path}: {:.1} Mbit/s over {t:.1} s",
            bytes as f64 * 8.0 / t / 1e6
        );
    }
    Ok(())
}
