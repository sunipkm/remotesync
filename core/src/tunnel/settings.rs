//! What the settings allow of tunnels to this device, and the commands that
//! change and show it.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{PortRule, parse_port_list, port_list_text};
use crate::Locked;
use crate::node::Node;

/// The settings, in `config.toml` (`[tunnel]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelSettings {
    /// The account's other devices may open tunnels to this one.
    #[serde(default)]
    pub allow: bool,
    /// `allow` was set (`tunnel allow on|off`, or the switch): no default
    /// for a headless device then.
    #[serde(default)]
    pub chosen: bool,
    /// Listening ports: on this device's localhost, something listens
    /// there for them to connect to (ssh on 22 unless changed).
    #[serde(default = "default_connect")]
    pub connect: Vec<PortRule>,
    /// Incoming ports: this device may open them for them, each attached
    /// to a port of theirs (their services shown here).
    #[serde(default)]
    pub listen: Vec<PortRule>,
    /// Collaborators let in, whatever `allow` says (see `guests.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guests: Vec<crate::guests::Guest>,
}

pub(super) fn default_connect() -> Vec<PortRule> {
    vec![PortRule::Range {
        udp: false,
        from: 22,
        to: 22,
    }]
}

impl Default for TunnelSettings {
    fn default() -> Self {
        TunnelSettings {
            allow: false,
            chosen: false,
            connect: default_connect(),
            listen: Vec::new(),
            guests: Vec::new(),
        }
    }
}

impl Node {
    /// `remotesync tunnel allow`/`deny`: `on`/`off`, listening ports
    /// (`5432`, `udp/53`, `8000-8100`, `any`), and `incoming` (or
    /// `listen`) before incoming ports. The settings after, as text.
    pub fn tunnel_settings(&self, what: &[String], allow: bool) -> Result<String> {
        {
            let mut cfg = self.config.locked();
            let t = &mut cfg.tunnel;
            let mut listen = false;
            for w in what {
                match w.as_str() {
                    "on" => (t.allow, t.chosen) = (true, true),
                    "off" => (t.allow, t.chosen) = (false, true),
                    "listen" | "incoming" => listen = true,
                    p => {
                        let rules = parse_port_list(p)?;
                        let list = if listen {
                            &mut t.listen
                        } else {
                            &mut t.connect
                        };
                        for rule in rules {
                            list.retain(|x| *x != rule);
                            if allow && !list.contains(&PortRule::Any) {
                                if rule == PortRule::Any {
                                    list.clear();
                                }
                                list.push(rule);
                            }
                        }
                    }
                }
            }
        }
        if !what.is_empty() {
            self.save_config()?;
            self.notify();
        }
        Ok(self.tunnel_status())
    }

    /// The tunnel settings, as text.
    pub fn tunnel_status(&self) -> String {
        let t = self.config.locked().tunnel.clone();
        let from = if t.allow {
            "on"
        } else if self.cli_default() {
            "from your authorized devices (the default on a headless device)"
        } else {
            "off"
        };
        format!(
            "Tunnels from your devices: {}\nListening ports (your devices connect to these on this device): {}\nIncoming ports (your devices attach their ports to these on this device): {}",
            from,
            if !t.allow && self.cli_default() {
                "any".to_string()
            } else {
                port_list_text(&t.connect)
            },
            port_list_text(&t.listen)
        )
    }

    /// Sets a whole list (`listen`: the incoming ports; else the listening
    /// ones) from text: `none`, `any`, or `22, 5432, 8000-8100`.
    pub fn set_tunnel_ports(&self, listen: bool, text: &str) -> Result<()> {
        let rules = parse_port_list(text)?;
        {
            let mut cfg = self.config.locked();
            let t = &mut cfg.tunnel;
            if listen {
                t.listen = rules;
            } else {
                t.connect = rules;
            }
        }
        self.save_config()?;
        self.notify();
        Ok(())
    }
}
