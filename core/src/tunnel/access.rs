//! Which tunnels to this device are allowed, and closing those that no longer
//! are.

use super::Port;
use crate::Locked;
use crate::node::Node;

impl Node {
    /// Returns once the rules no longer allow `device`'s tunnel to `port`
    /// (`listen`: listening on it): it's then closed.
    pub(super) async fn until_refused(&self, device: &str, port: Port, listen: bool, ssh: bool) {
        let mut rules = self.tunnel.rules.subscribe();
        loop {
            if rules.changed().await.is_err() {
                return std::future::pending().await;
            }
            if let Some(why) = self.refusal(device, port, listen, ssh) {
                log::info!("tunnel: closing port {port} for {device}: {why}");
                return;
            }
        }
    }

    /// Whether this device is headless and its tunnel setting was never
    /// chosen: then the account's authorized devices may come in.
    pub(super) fn cli_default(&self) -> bool {
        self.cli.load(std::sync::atomic::Ordering::Relaxed) && !self.config.locked().tunnel.chosen
    }

    /// Whether `peer` is one of the account's authorized devices: a user
    /// device (signed in through GitHub, without capabilities), headless
    /// or not, as the account server lists it.
    pub(crate) fn is_authorized_device(&self, peer: &str) -> bool {
        if self.config.locked().relation(peer) != Some(crate::config::Relation::Device) {
            return false;
        }
        self.account
            .locked()
            .devices
            .iter()
            .find(|d| remotesync_coord::ids::device_id(d).is_ok_and(|id| id == peer))
            .is_some_and(|d| d.user && d.caps.is_none())
    }

    /// Why a tunnel from `peer` to `port` (`listen`: listening on it)
    /// isn't allowed here, if it isn't.
    pub(super) fn tunnel_refusal(&self, peer: &str, port: Port, listen: bool) -> Option<String> {
        // Port 22 means the ssh server, wherever it listens (sshport.rs).
        let ssh = !listen
            && !port.udp
            && (port.number == 22 || crate::sshport::ports().contains(&port.number));
        self.refusal(peer, port, listen, ssh)
    }

    /// [`Node::tunnel_refusal`], with whether it reaches the ssh server
    /// decided (see `answer_tunnel`: a port sshd's settings don't name).
    pub(super) fn refusal(
        &self,
        peer: &str,
        port: Port,
        listen: bool,
        ssh: bool,
    ) -> Option<String> {
        let name = self.name();
        let (grant, ssh_ok, theirs, chosen) = {
            let cfg = self.config.locked();
            (
                cfg.grant(peer),
                cfg.ssh_allowed(peer),
                cfg.caps_of(peer),
                cfg.tunnel.chosen,
            )
        };
        // A managed device that may only SSH to some devices.
        if ssh && theirs.is_some_and(|c| !c.ssh_out.includes(self.id())) {
            return Some(format!("SSH from that device to {name} is not permitted"));
        }
        // A managed device's capabilities decide: SSH apart (its
        // sponsor, and the collaborators SSH In names), ports by Accept.
        // Its own settings, once chosen, can only narrow them.
        if grant != crate::config::Grant::Usual {
            let ok = if ssh {
                ssh_ok == Some(true)
            } else {
                match &grant {
                    crate::config::Grant::Gets(g) => remotesync_coord::caps::covers(
                        if listen { &g.listen } else { &g.tunnel },
                        port.number,
                    ),
                    _ => false,
                }
            };
            if !ok {
                return Some(if ssh {
                    format!("SSH into {name} is not permitted")
                } else if grant == crate::config::Grant::Refused {
                    "Not allowed".to_string()
                } else if listen {
                    format!("Listening on port {port} is not permitted there")
                } else {
                    format!("Port {port} is not permitted there")
                });
            }
            if !chosen {
                return None;
            }
        } else {
            // A user device: its own devices as below, and the
            // collaborators it lets in.
            let cfg = self.config.locked();
            match cfg.relation(peer) {
                Some(crate::config::Relation::Device) => {}
                Some(crate::config::Relation::Contact) => {
                    return cfg.guest_refusal(peer, port, listen, ssh);
                }
                None => {
                    return Some("Not associated with this account or a collaborator".into());
                }
            }
        }
        let allowed = self.config.locked().tunnel.allow
            || (self.cli_default() && self.is_authorized_device(peer));
        if !allowed {
            return Some(if self.cli_default() {
                format!(
                    "{} permits only your authorized devices by default. To permit others, run `remotesync tunnel allow on` on that device.",
                    self.name()
                )
            } else {
                format!(
                    "{} does not permit tunnels. Enable them on that device (`remotesync tunnel allow on`, or Settings → Remote Access).",
                    self.name()
                )
            });
        }
        // In by a headless device's default: any port of its own to
        // reach (forwards to its services); listening still as allowed.
        if !listen && !self.config.locked().tunnel.allow && self.cli_default() {
            return None;
        }
        let cfg = self.config.locked();
        let t = &cfg.tunnel;
        let list = if listen { &t.listen } else { &t.connect };
        if !list.iter().any(|r| r.allows(port)) {
            return Some(if listen {
                format!("Listening on port {port} is not permitted there")
            } else {
                format!("Port {port} is not permitted there")
            });
        }
        None
    }
}
