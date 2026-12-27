//! `remotesync account status`: the account, its devices, collaborators and
//! enrollment keys.

use remotesync_coord::ids;
use remotesync_coord::proto::{DeviceInfo, DeviceStatus, Role};

use crate::Locked;
use crate::identity;
use crate::node::Node;
use crate::term::outln;

pub(super) fn print_status(node: &Node) {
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
