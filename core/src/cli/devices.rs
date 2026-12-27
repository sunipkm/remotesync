//! The commands about this device and the others: `id`, `devices`, `sync` and
//! `speedtest`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use super::one_shot::{paired_id, wait_for};
use crate::Locked;
use crate::identity;
use crate::node::{self, Node, Target};
use crate::term::{errp, outln};

/// `remotesync speedtest`.
pub(super) async fn speedtest(node: &Arc<Node>, device: &str, mb: u64) -> Result<()> {
    let id = paired_id(node, device)?;
    wait_for(node, &id, 1.0).await;
    outln!(
        "Testing {}…",
        node.target_label(&Target::Device(id.clone()))
    );
    let shown = {
        let id = id.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Some(p) = crate::speed::progress(&id) {
                    errp!("\r{:60}\r{}", "", crate::speed::progress_line(&p));
                }
            }
        })
    };
    let t = node.speed_test(&id, mb.max(1) << 20).await;
    shown.abort();
    errp!("\r{:60}\r", "");
    outln!("{}", crate::speed::report(&t?));
    Ok(())
}

/// `remotesync id`.
pub(super) fn id(node: &Node) {
    let cfg = node.config.locked();
    outln!("name:  {}", cfg.name);
    outln!("id:    {} ({})", node.id(), identity::short_id(node.id()));
    outln!("port:  {}", cfg.port);
    outln!("home:  {}", node.home.display());
}

/// `remotesync devices`.
pub(super) async fn devices(node: &Arc<Node>, wait: f32, ssh: bool) {
    // A running session has found the LAN's devices already.
    if !crate::term::remote() {
        tokio::time::sleep(Duration::from_secs_f32(wait)).await;
    }
    let cfg = node.config.locked().clone();
    let me = cfg
        .account
        .as_ref()
        .and_then(|a| a.id)
        .map(|id| id.to_string());
    if cfg.account.is_none() {
        outln!("Not signed in (see `remotesync login`).");
    }
    if waiting(node) {
        return;
    }
    let mut hidden = 0;
    for person in &cfg.people {
        let own = me.as_deref() == Some(person.id.as_str());
        if own {
            outln!("Your devices:");
            if person.devices.is_empty() {
                outln!("  (none besides this one)");
            }
            for id in &person.devices {
                let name = node.device_name(id).unwrap_or_default();
                outln!(
                    "  {:<24} {}  {}",
                    name,
                    identity::short_id(id),
                    state(node, id).1
                );
            }
            continue;
        }
        // A collaborator: their person, and only the devices that
        // let this one in (or, without --ssh, give it anything).
        let shown = collaborator_rows(node, &cfg, person, ssh);
        if ssh && shown.is_empty() {
            hidden += 1;
            continue;
        }
        let presence = person
            .devices
            .iter()
            .map(|id| state(node, id))
            .max_by_key(|(rank, _)| *rank)
            .map_or("offline".to_string(), |(_, text)| {
                text.split(" · ").next().unwrap_or_default().to_string()
            });
        outln!("@{}: {presence}", person.name);
        for (_, line) in shown {
            outln!("{line}");
        }
    }
    if hidden > 0 {
        outln!(
            "{}: no device accessible to you (see `remotesync devices`)",
            if hidden == 1 {
                "1 collaborator".to_string()
            } else {
                format!("{hidden} collaborators")
            }
        );
    }
}

/// Says that this device waits for approval (true), or which devices request
/// to join the account.
fn waiting(node: &Node) -> bool {
    let (waiting_here, waiting) = {
        use remotesync_coord::proto::DeviceStatus;
        let st = node.account.locked();
        (
            st.me
                .as_ref()
                .is_some_and(|m| m.status == DeviceStatus::Pending),
            st.devices
                .iter()
                .filter(|d| d.status == DeviceStatus::Pending)
                .map(|d| d.name.clone())
                .collect::<Vec<_>>(),
        )
    };
    if waiting_here {
        outln!(
            "This device is waiting for approval. On one of your devices, approve it \
             under Devices, or run `remotesync account approve \"{}\"`.",
            node.name()
        );
        return true;
    }
    for name in &waiting {
        outln!(
            "{name} requests to join your account. If it is yours, run \
             `remotesync account approve \"{name}\"`."
        );
    }
    false
}

/// How a device is now, and how well that reaches its person
/// (the best of their devices stands for them).
fn state(node: &Node, id: &str) -> (u8, String) {
    let lan = node.discovered.locked().contains_key(id);
    if node.device_asleep(id) {
        (1, "sleeping".to_string())
    } else if lan || node.online_via_account(id) || node.is_reachable(id) {
        let (rank, presence) = if node.device_cli(id) {
            (2, "online")
        } else if node.device_away(id) {
            (3, "away")
        } else {
            (4, "active")
        };
        match if lan { Some("local") } else { node.path_to(id) } {
            Some(path) => (rank, format!("{presence} · {path}")),
            None => (rank, presence.to_string()),
        }
    } else {
        (0, "offline".to_string())
    }
}

/// A collaborator's devices that let this one in (or, without `ssh`, that
/// have a name here), by ID, with the line shown of each.
fn collaborator_rows(
    node: &Node,
    cfg: &crate::config::Config,
    person: &crate::config::Person,
    ssh: bool,
) -> Vec<(String, String)> {
    person
        .devices
        .iter()
        .filter_map(|id| {
            let name = cfg
                .peer(id)
                .map(|p| p.name.clone())
                .filter(|n| !n.is_empty())?;
            let access = cfg.collaborator_access(id);
            if ssh && access.is_none() {
                return None;
            }
            let what = match access {
                Some(a) if a.ssh && !a.ports.is_empty() => {
                    format!("  SSH, ports {}", a.ports)
                }
                Some(a) if a.ssh => "  SSH".to_string(),
                Some(a) => format!("  ports {}", a.ports),
                None => String::new(),
            };
            Some((
                id.clone(),
                format!(
                    "  {:<24} {}  {}{what}",
                    format!("{name}@{}", person.name),
                    identity::short_id(id),
                    state(node, id).1
                ),
            ))
        })
        .collect()
}

/// `remotesync sync`.
pub(super) async fn sync(node: &Arc<Node>) {
    let peers: Vec<(String, String)> = node
        .config
        .locked()
        .peers
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let before = node.config.locked().peers.len();
    for (id, name) in peers {
        match node.sync_with(&id).await {
            Ok(()) => outln!("  {name:<24} {}  reachable", identity::short_id(&id)),
            Err(e) => outln!(
                "  {name:<24} {}  {}",
                identity::short_id(&id),
                node::describe_failure(&e, &name)
            ),
        }
    }
    let after = node.config.locked().peers.len();
    if after != before {
        outln!("Devices: {before} → {after} after syncing.");
    }
}
