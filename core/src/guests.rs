//! Collaborators let in to a user device: over SSH, to ports, or both
//! (tunnels, see `tunnel.rs`). None unless named here. A managed device
//! has capabilities for this instead (SSH In and Accept).
//!
//! The list is the device's own, kept and enforced there. Any of the
//! account's user devices may read and change it, over
//! `remotesync.guests/1`, while the device is online; a managed device
//! may not. A collaborator comes in from their user devices only, never
//! listens on ports here, and is taken off the list when the
//! collaboration ends.
//!
//! On the wire: the asker sends one [`Ask`] frame, the device answers one
//! [`Answer`] with the list as it is after (frames as in `tunnel.rs`).

use std::sync::Arc;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::Locked;
use crate::config::{Config, Relation};
use crate::node::Node;
use crate::service::{Flow, Rejected, ServiceConn, Who};
use crate::tunnel::{Port, PortRule, parse_port_list, port_list_text, read_frame, write_frame};

pub const SERVICE: &str = "remotesync.guests/1";
/// The most ports and ranges one person may be given.
const PORTS_MAX: usize = 64;

/// A collaborator let in to this device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Guest {
    /// Their account.
    pub account: u64,
    /// Their GitHub login, to show.
    pub login: String,
    /// The SSH server, on whichever port it listens.
    #[serde(default)]
    pub ssh: bool,
    /// Other ports on this device's localhost.
    #[serde(default)]
    pub ports: Vec<PortRule>,
}

#[derive(Debug, Serialize, Deserialize)]
enum Ask {
    List,
    /// Gives `account` SSH, `ports` or both, instead of what it had.
    Give {
        account: u64,
        ssh: bool,
        ports: Vec<PortRule>,
    },
    Remove {
        account: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum Answer {
    Guests(Vec<Guest>),
    Rejected(String),
}

impl Config {
    /// Why `peer`, a collaborator's device, may not connect to `port` on
    /// this user device (`listen`: listen on it; `ssh`: it's the SSH
    /// server), if it may not.
    pub(crate) fn guest_refusal(
        &self,
        peer: &str,
        port: Port,
        listen: bool,
        ssh: bool,
    ) -> Option<String> {
        // A person's own devices, not those enrolled with a key.
        let guest = self
            .peer(peer)
            .filter(|p| p.relation == Relation::Contact && p.user && p.caps.is_none())
            .and_then(|p| self.tunnel.guests.iter().find(|g| g.account == p.account));
        let Some(guest) = guest else {
            return Some("Only the owner's devices have access".into());
        };
        if listen {
            return Some("Listening on ports is not permitted for collaborators there".into());
        }
        if ssh {
            return (!guest.ssh).then(|| format!("SSH into {} is not permitted", self.name));
        }
        (!guest.ports.iter().any(|r| r.allows(port)))
            .then(|| format!("Port {port} is not permitted there"))
    }
}

/// Checks what a collaborator is to be given: something, and each port
/// named.
fn check(ssh: bool, ports: &[PortRule]) -> Result<()> {
    if !ssh && ports.is_empty() {
        bail!("SSH or at least one port is required");
    }
    if ports.contains(&PortRule::Any) {
        bail!("Ports must be entered one by one or as ranges");
    }
    if ports.len() > PORTS_MAX {
        bail!("At most {PORTS_MAX} ports and ranges are permitted");
    }
    Ok(())
}

impl Node {
    /// Answers the account's user devices about this one's guests.
    pub fn start_guests(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.answer_guests(conn).await
                {
                    log::info!("collaborator access: {e:#}");
                }
            }
        });
    }

    async fn answer_guests(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let mut s = conn.stream;
        let ask: Ask = read_frame(&mut s).await?;
        // A managed device doesn't act for the account.
        let result = if self.is_authorized_device(&conn.peer_id) {
            self.do_ask(ask, &conn.peer_name)
        } else {
            Err(anyhow::anyhow!("Not allowed"))
        };
        let answer = match result {
            Ok(g) => Answer::Guests(g),
            Err(e) => Answer::Rejected(format!("{e:#}")),
        };
        write_frame(&mut s, &answer).await?;
        s.finish().await;
        Ok(())
    }

    /// Does `ask` on this device (`by`: the device asking, for the log).
    fn do_ask(&self, ask: Ask, by: &str) -> Result<Vec<Guest>> {
        let (guests, said) = {
            let mut cfg = self.config.locked();
            if cfg.my_caps().is_some() {
                bail!("The capabilities of a managed device determine who may connect to it");
            }
            let said = match ask {
                Ask::List => return Ok(cfg.tunnel.guests.clone()),
                Ask::Give {
                    account,
                    ssh,
                    ports,
                } => {
                    check(ssh, &ports)?;
                    let me = cfg.account.as_ref().and_then(|a| a.id);
                    let id = account.to_string();
                    let login = cfg
                        .people
                        .iter()
                        .find(|p| p.id == id && me != Some(account))
                        .map(|p| p.name.clone());
                    let Some(login) = login else {
                        bail!("Only a collaborator can be given access");
                    };
                    let said = format!(
                        "@{login} may connect to this device: {}",
                        access_text(ssh, &ports)
                    );
                    let guest = Guest {
                        account,
                        login,
                        ssh,
                        ports,
                    };
                    let guests = &mut cfg.tunnel.guests;
                    match guests.iter_mut().find(|g| g.account == account) {
                        Some(g) => *g = guest,
                        None => guests.push(guest),
                    }
                    Some(said)
                }
                Ask::Remove { account } => {
                    let guests = &mut cfg.tunnel.guests;
                    let at = guests.iter().position(|g| g.account == account);
                    at.map(|i| guests.remove(i))
                        .map(|g| format!("@{} may no longer connect to this device", g.login))
                }
            };
            (cfg.tunnel.guests.clone(), said)
        };
        if let Some(said) = said {
            // Open tunnels check again, even if saving fails.
            self.tunnel_rules_changed();
            self.publish_guests();
            self.save_config()?;
            self.log(format!("{said} (set on {by})"));
            self.notify();
        }
        Ok(guests)
    }

    /// Tells the account server whom this user device lets in, so that
    /// each of them sees it, with what they may reach (protocol 1.5).
    /// Nothing on a managed device, or when not signed in.
    pub(crate) fn publish_guests(&self) {
        let guests = {
            let cfg = self.config.locked();
            if cfg.my_caps().is_some() {
                return;
            }
            cfg.tunnel
                .guests
                .iter()
                .map(|g| remotesync_coord::proto::Guest {
                    account: g.account,
                    access: remotesync_coord::proto::Access {
                        ssh: g.ssh,
                        ports: if g.ports.is_empty() {
                            String::new()
                        } else {
                            port_list_text(&g.ports)
                        },
                    },
                })
                .collect()
        };
        if let Err(e) = self.send_server(remotesync_coord::proto::ClientMsg::Guests { guests }) {
            log::debug!("telling the server whom this device lets in: {e:#}");
        }
    }

    /// Asks `device` (an ID, this one's too).
    async fn ask_guests(&self, device: &str, ask: Ask) -> Result<Vec<Guest>> {
        if device == self.id() {
            return self.do_ask(ask, &self.name());
        }
        let name = {
            let cfg = self.config.locked();
            match cfg.peer(device) {
                Some(p) if p.relation == Relation::Device => p.name.clone(),
                _ => bail!("That device is not on your account"),
            }
        };
        let mut s = match self.open_service(device, SERVICE, Flow::Any).await {
            Ok(s) => s,
            Err(e) => match e.downcast_ref::<Rejected>() {
                Some(r) if r.no_service() => bail!("{name} requires an update of RemoteSync"),
                Some(r) => bail!("{}", r.0),
                None => bail!("{name} is not reachable"),
            },
        };
        write_frame(&mut s, &ask).await?;
        match read_frame::<_, Answer>(&mut s).await? {
            Answer::Guests(g) => Ok(g),
            Answer::Rejected(why) => bail!("{why}"),
        }
    }

    /// The collaborators let in to `device`, one of the account's user
    /// devices (an ID; this one or another, which has to be online).
    pub async fn device_guests(&self, device: &str) -> Result<Vec<Guest>> {
        self.ask_guests(device, Ask::List).await
    }

    /// Lets the collaborator `account` in to `device`: over SSH, to
    /// `ports` (as typed: `5432, 8000-8100`), or both. The list after.
    pub async fn give_access(
        &self,
        device: &str,
        account: u64,
        ssh: bool,
        ports: &str,
    ) -> Result<Vec<Guest>> {
        let ports = parse_port_list(ports)?;
        check(ssh, &ports)?;
        let ask = Ask::Give {
            account,
            ssh,
            ports,
        };
        self.ask_guests(device, ask).await
    }

    /// Takes the collaborator `account`'s access to `device` away, closing
    /// what they have open. The list after.
    pub async fn remove_access(&self, device: &str, account: u64) -> Result<Vec<Guest>> {
        self.ask_guests(device, Ask::Remove { account }).await
    }
}

/// `SSH`, `SSH, 5432` or `5432`.
fn access_text(ssh: bool, ports: &[PortRule]) -> String {
    match (ssh, ports.is_empty()) {
        (true, true) => "SSH".into(),
        (true, false) => format!("SSH, {}", port_list_text(ports)),
        (false, _) => port_list_text(ports),
    }
}

/// The list as text, a person a line.
pub fn guests_text(guests: &[Guest]) -> String {
    if guests.is_empty() {
        return "No collaborators have access".into();
    }
    guests
        .iter()
        .map(|g| format!("@{}: {}", g.login, access_text(g.ssh, &g.ports)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        toml::from_str(
            r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [[tunnel.guests]]
            account = 9
            login = "bob"
            ssh = true
            ports = ["5432", "8000-8100"]
            [[tunnel.guests]]
            account = 10
            login = "eve"
            ports = ["80"]
            [[peers]]
            id = "bobs"
            name = "laptop"
            account = 9
            relation = "contact"
            user = true
            [[peers]]
            id = "bobs-nas"
            name = "nas"
            account = 9
            relation = "contact"
            [[peers]]
            id = "eves"
            name = "pc"
            account = 10
            relation = "contact"
            user = true
            [[peers]]
            id = "carols"
            name = "pc"
            account = 11
            relation = "contact"
            user = true
        "#,
        )
        .unwrap()
    }

    #[test]
    fn a_guest_gets_what_it_was_given() {
        let cfg = config();
        let port = |s: &str| s.parse::<Port>().unwrap();
        let no = |peer: &str, p: &str, listen: bool, ssh: bool| {
            cfg.guest_refusal(peer, port(p), listen, ssh)
        };
        assert_eq!(no("bobs", "22", false, true), None);
        assert_eq!(no("bobs", "5432", false, false), None);
        assert_eq!(no("bobs", "8050", false, false), None);
        // Other ports, UDP, and listening here: not given.
        assert!(no("bobs", "5433", false, false).is_some());
        assert!(no("bobs", "udp/5432", false, false).is_some());
        assert!(no("bobs", "5432", true, false).is_some());
        // Ports without SSH: no SSH server on one of them either.
        assert_eq!(no("eves", "80", false, false), None);
        assert!(no("eves", "80", false, true).is_some());
        // Not Bob's managed device, nor someone not named.
        let owner = Some("Only the owner's devices have access".to_string());
        assert_eq!(no("bobs-nas", "22", false, true), owner);
        assert_eq!(no("carols", "22", false, true), owner);
        assert_eq!(no("unknown", "22", false, true), owner);
    }

    #[test]
    fn access_names_its_ports() {
        let ports = |s: &str| parse_port_list(s).unwrap();
        assert!(check(true, &[]).is_ok());
        assert!(check(false, &ports("5432, udp/53")).is_ok());
        assert!(check(false, &[]).is_err(), "nothing given");
        assert!(check(true, &ports("any")).is_err(), "not every port");
        assert_eq!(
            guests_text(&config().tunnel.guests),
            "@bob: SSH, 5432, 8000-8100\n@eve: 80"
        );
    }
}
