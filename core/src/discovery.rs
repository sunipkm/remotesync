//! LAN discovery over mDNS/DNS-SD (`_remotesync._tcp.local.`).
//!
//! Each device advertises its ID (certificate fingerprint) and display
//! name in TXT records and browses for everyone else. Discovery is
//! purely a convenience: nothing advertised is trusted. Every connection
//! is still authenticated against the fingerprint (see `node::connect`).

use crate::Locked;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::node::{Discovered, Node};

pub const SERVICE_TYPE: &str = "_remotesync._tcp.local.";

/// Set (to anything but `0`) to keep an instance off other devices'
/// Nearby lists, e.g. test instances with a throwaway `REMOTESYNC_HOME`. It
/// still browses and accepts connections (pair or send by address).
pub const NO_ADVERTISE_ENV: &str = "REMOTESYNC_NO_ADVERTISE";

pub fn advertising_disabled() -> bool {
    std::env::var_os(NO_ADVERTISE_ENV).is_some_and(|v| v != "0" && !v.is_empty())
}

/// Starts browsing, and advertising too when `advertise_port` is set (one-
/// shot CLI commands browse only, since they don't accept connections).
pub fn start(node: &Arc<Node>, advertise_port: Option<u16>) -> Result<()> {
    let daemon = ServiceDaemon::new()?;
    match advertise_port {
        Some(_) if advertising_disabled() => {
            log::info!("not advertising on the network ({NO_ADVERTISE_ENV} is set)");
        }
        Some(port) => advertise(node, &daemon, port)?,
        None => {}
    }
    let rx = daemon.browse(SERVICE_TYPE)?;
    *node.mdns.locked() = Some(daemon);
    follow(node, rx)
}

/// Handles a browse's events until it's stopped (see [`refresh`]).
fn follow(node: &Arc<Node>, rx: mdns_sd::Receiver<ServiceEvent>) -> Result<()> {
    let node = node.clone();
    std::thread::Builder::new()
        .name("mdns-browse".into())
        .spawn(move || {
            while let Ok(event) = rx.recv() {
                if matches!(event, ServiceEvent::SearchStopped(_)) {
                    break;
                }
                handle_event(&node, event);
            }
        })?;
    Ok(())
}

/// After waking or a network change: announces this device again and asks
/// for the others now, rather than when the last answers expire (others
/// re-ask less and less often, up to about an hour). Discovery is still a
/// convenience: devices are reached without it too.
pub fn refresh(node: &Arc<Node>) {
    // Address changes come in bursts: once in a while is enough.
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    let port = *node.listen_port.locked();
    let guard = node.mdns.locked();
    let Some(daemon) = guard.as_ref() else { return };
    if let Some(port) = port
        && !advertising_disabled()
        && let Err(e) = advertise(node, daemon, port)
    {
        log::debug!("mDNS: announcing again: {e}");
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    match daemon.browse(SERVICE_TYPE) {
        Ok(rx) => {
            drop(guard);
            if let Err(e) = follow(node, rx) {
                log::debug!("mDNS: browsing again: {e}");
            }
        }
        Err(e) => log::debug!("mDNS: browsing again: {e}"),
    }
}

fn instance_name(node: &Node) -> String {
    // The instance name must be unique on the network; the ID prefix makes
    // it so even when two machines share a hostname.
    format!("{} {}", node.name(), &node.id()[..12])
}

fn advertise(node: &Node, daemon: &ServiceDaemon, port: u16) -> Result<()> {
    // Our own host name, never the machine's: the OS's mDNS responder
    // (mDNSResponder, Avahi) owns `<hostname>.local.`, and publishing
    // address records under it from a second responder conflicts with
    // the system's, for every peer on the network.
    let host = format!("remotesync-{}.local.", &node.id()[..12]);
    let mut props = vec![
        ("id", node.id().to_string()),
        ("name", node.name()),
        ("v", crate::protocol::PROTOCOL.current.to_string()),
    ];
    // The port of the local path of the account's iroh endpoint, while it
    // has one: other devices reach this one through it, on one connection
    // that moves between paths.
    if let Some(lp) = node.account.locked().remote().and_then(|r| r.local_port()) {
        props.push(("lp", lp.to_string()));
    }
    let mut info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance_name(node),
        &host,
        "",
        port,
        &props[..],
    )?
    .enable_addr_auto();
    // How long peers keep showing this device online if it disappears
    // without a goodbye (crash, sleep, network drop). mdns-sd's default is
    // RFC 6762's 120 s; peers re-query at 80% of it, so a live device never
    // lapses.
    info.set_host_ttl(HOST_TTL_SECS)?;
    daemon.register(info)?;
    Ok(())
}

/// Announces this device again at once, after what it announces changed (its
/// local path came or went).
pub fn announce(node: &Node) {
    let Some(port) = *node.listen_port.locked() else {
        return;
    };
    if advertising_disabled() {
        return;
    }
    let guard = node.mdns.locked();
    let Some(daemon) = guard.as_ref() else { return };
    if let Err(e) = advertise(node, daemon, port) {
        log::debug!("mDNS: announcing again: {e}");
    }
}

/// Re-announces after the device name changed.
pub fn readvertise(node: &Arc<Node>, old_name: &str) {
    let Some(port) = *node.listen_port.locked() else {
        return;
    };
    let guard = node.mdns.locked();
    let Some(daemon) = guard.as_ref() else { return };
    let old = format!("{} {}.{SERVICE_TYPE}", old_name, &node.id()[..12]);
    let _ = daemon.unregister(&escape_dots(&old));
    if let Err(e) = advertise(node, daemon, port) {
        log::warn!("mDNS re-advertise failed: {e}");
    }
}

fn escape_dots(fullname: &str) -> String {
    // Only the instance part may contain escaped dots; it ends right before
    // the service type suffix.
    match fullname.strip_suffix(&format!(".{SERVICE_TYPE}")) {
        Some(inst) => format!("{}.{SERVICE_TYPE}", inst.replace('.', "\\.")),
        None => fullname.to_string(),
    }
}

fn handle_event(node: &Arc<Node>, event: ServiceEvent) {
    match event {
        ServiceEvent::ServiceResolved(info) => {
            let Some(id) = info.get_property_val_str("id").map(str::to_string) else {
                return;
            };
            if id == node.id() || id.len() != 64 {
                return;
            }
            let name = info
                .get_property_val_str("name")
                .unwrap_or("unknown")
                .to_string();
            let port = info.get_port();
            let local_port = info
                .get_property_val_str("lp")
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|p| *p != 0);
            let mut addrs: Vec<SocketAddr> = info
                .get_addresses()
                .iter()
                .map(|a| a.to_ip_addr())
                .filter(|ip| match ip {
                    // Link-local v6 needs a scope ID we don't carry; skip it.
                    std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
                    _ => true,
                })
                .map(|ip| SocketAddr::new(ip, port))
                .collect();
            if addrs.is_empty() {
                return;
            }
            // Loopback only shows up for instances on this same machine
            // (handy for testing); prefer real interfaces otherwise.
            addrs.sort_by_key(|a| (a.ip().is_loopback(), a.is_ipv6()));
            if node.config.locked().peer(&id).is_some() {
                // Deliver chat messages that failed while it was away.
                node.chat_retry_failed(&id);
            }
            node.discovered.locked().insert(
                id.clone(),
                Discovered {
                    id: id.clone(),
                    name,
                    addrs,
                    fullname: info.get_fullname().to_string(),
                    local_port,
                },
            );
            node.local_path_for(&id);
            node.notify();
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            let gone: Vec<String> = {
                let mut found = node.discovered.locked();
                let gone = found
                    .values()
                    .filter(|d| d.fullname == fullname)
                    .map(|d| d.id.clone())
                    .collect();
                found.retain(|_, d| d.fullname != fullname);
                gone
            };
            for id in gone {
                node.local_path_for(&id);
            }
            node.notify();
        }
        _ => {}
    }
}

/// See `advertise`.
pub const HOST_TTL_SECS: u32 = 30;

/// Stops discovery, first telling peers this device is leaving (mDNS
/// goodbye packets) so they show it offline at once, then closes its
/// connections (see [`Node::close_connections`]). Waits briefly for those
/// to go out: the process usually exits right after.
///
/// Keyboard and mouse sharing goes first: input on another computer comes
/// back, and other computers' input here goes back to them.
pub fn shutdown(node: &Node) {
    node.stop_keyboard_mouse();
    if let Some(d) = node.mdns.locked().take()
        && let Ok(done) = d.shutdown()
    {
        let _ = done.recv_timeout(std::time::Duration::from_secs(1));
    }
    node.close_connections();
}
