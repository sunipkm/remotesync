//! Whether this computer was moved to another network since it
//! disconnected from all desks: then it's no longer at the desk it left,
//! and desks are used again as usual (also that one, back there).

use std::time::{Duration, Instant};

use remotesync_core::Locked;

use super::Kvm;

/// On another network this long, with no device it left in reach: moved.
/// (A cable plugged in at the same desk can change the network too, but
/// its devices are soon reached again.)
const MOVED_AFTER: Duration = Duration::from_secs(60);

/// The network this computer is on: its default router's hardware and IPv4
/// addresses. Both, as a virtual router's hardware address (VRRP, HSRP) is
/// the same at many sites, and private IP addresses are too. None without
/// a router whose hardware address is known (offline, some VPNs).
fn current_network() -> Option<String> {
    let router = netdev::get_default_interface().ok()?.gateway?;
    let hardware = router.mac_addr.octets();
    if hardware.iter().all(|b| *b == 0) {
        return None;
    }
    let ip = router.ipv4.first()?;
    Some(format!("{} {ip}", router.mac_addr))
}

/// Whether a computer that disconnected on the network `left` and is on
/// `now` is elsewhere: both known and different, with none of the devices
/// it left in reach.
fn elsewhere(left: Option<&str>, now: Option<&str>, left_in_reach: bool) -> bool {
    matches!((left, now), (Some(a), Some(b)) if a != b) && !left_in_reach
}

impl Kvm {
    /// While disconnected from all desks: remembers the network that was
    /// on, and ends the disconnection once this computer was moved to
    /// another. Called every few seconds.
    pub(crate) async fn watch_network(&self) {
        if self
            .node
            .config
            .locked()
            .keyboard_mouse
            .disconnected
            .is_none()
        {
            *self.kvm.elsewhere_since.locked() = None;
            return;
        }
        // It may wait for the router's answer (Windows).
        let now = tokio::task::spawn_blocking(current_network)
            .await
            .ok()
            .flatten();
        let here = self.devices_here();
        {
            let mut cfg = self.node.config.locked();
            let mut since = self.kvm.elsewhere_since.locked();
            let Some(left) = &mut cfg.keyboard_mouse.disconnected else {
                *since = None;
                return;
            };
            if left.network.is_none() && now.is_some() {
                left.network = now;
            } else {
                let in_reach = left.devices.iter().any(|d| here.contains(d));
                if !elsewhere(left.network.as_deref(), now.as_deref(), in_reach) {
                    *since = None;
                    return;
                }
                if since.get_or_insert_with(Instant::now).elapsed() < MOVED_AFTER {
                    return;
                }
                *since = None;
                cfg.keyboard_mouse.disconnected = None;
                log::info!("keyboard and mouse: on another network, desks are used again");
            }
        }
        if let Err(e) = self.node.save_config() {
            log::warn!("keyboard and mouse: saving the disconnection: {e:#}");
        }
        self.node.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_when_the_network_differs_and_the_desk_is_out_of_reach() {
        let home = Some("aa:aa:aa:aa:aa:aa 192.168.1.1");
        let cafe = Some("bb:bb:bb:bb:bb:bb 192.168.1.1");
        assert!(elsewhere(home, cafe, false));
        // The same one, also after a drop or a restart.
        assert!(!elsewhere(home, home, false));
        // Another network at the same desk (a cable plugged in).
        assert!(!elsewhere(home, cafe, true));
        // Offline, or not known at the time: no telling.
        assert!(!elsewhere(home, None, false));
        assert!(!elsewhere(None, cafe, false));
    }

    #[test]
    fn the_network_is_told_by_the_routers_addresses() {
        // Depends on where it runs: none, or both addresses, the same twice.
        let network = current_network();
        println!("network: {network:?}");
        if let Some(n) = &network {
            let (hardware, ip) = n.split_once(' ').unwrap();
            assert_eq!(hardware.split(':').count(), 6);
            assert!(ip.parse::<std::net::Ipv4Addr>().is_ok());
        }
        assert_eq!(network, current_network());
    }
}
