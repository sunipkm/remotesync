//! Forwards: a service on one device, shown as a port on another.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;

use super::flows::{tcp_join, udp_serve};
use super::{Open, Port};
use crate::Locked;
use crate::node::Node;

impl Node {
    /// Runs `rule` until the task is dropped: says when it's ready
    /// through `report`, errors through the result.
    pub async fn run_forward(
        self: Arc<Self>,
        rule: Rule,
        report: mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let ip: IpAddr = if rule.lan {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        match (&rule.from.device, &rule.to.device) {
            // A service there, shown here.
            (Some(device), None) => {
                let there = Port {
                    udp: rule.udp,
                    number: rule.from.port,
                };
                // Asked once up front, so a refusal shows now, not at the
                // first connection.
                drop(
                    self.open_tunnel(device, Open::Connect { port: there })
                        .await?,
                );
                let open = {
                    let node = self.clone();
                    let device = device.clone();
                    move || {
                        let node = node.clone();
                        let device = device.clone();
                        async move {
                            node.open_tunnel(&device, Open::Connect { port: there })
                                .await
                        }
                    }
                };
                if rule.udp {
                    let socket = UdpSocket::bind((ip, rule.to.port))
                        .await
                        .with_context(|| format!("port udp/{} here", rule.to.port))?;
                    let _ = report.send(format!("{rule}: ready"));
                    udp_serve(Arc::new(socket), open).await;
                    Ok(())
                } else {
                    let listener = TcpListener::bind((ip, rule.to.port))
                        .await
                        .with_context(|| format!("port {} here", rule.to.port))?;
                    let _ = report.send(format!("{rule}: ready"));
                    loop {
                        let (tcp, from) = listener.accept().await?;
                        let open = open.clone();
                        let report = report.clone();
                        let rule = rule.clone();
                        tokio::spawn(async move {
                            match open().await {
                                Ok(stream) => tcp_join(stream, tcp).await,
                                Err(e) => {
                                    let _ = report.send(format!("{rule}: {from}: {e:#}"));
                                }
                            }
                        });
                    }
                }
            }
            // A service here, shown there.
            (None, Some(device)) => {
                let here = Port {
                    udp: rule.udp,
                    number: rule.from.port,
                };
                let id = self.tunnel.next.fetch_add(1, Ordering::Relaxed) + 1;
                self.tunnel
                    .backs
                    .locked()
                    .insert(id, (device.clone(), here));
                let _forget = Forget(self.clone(), id);
                let mut control = self
                    .open_tunnel(
                        device,
                        Open::Listen {
                            port: Port {
                                udp: rule.udp,
                                number: rule.to.port,
                            },
                            lan: rule.lan,
                            id,
                        },
                    )
                    .await?;
                let _ = report.send(format!("{rule}: ready"));
                // Until the other side stops (or this is dropped).
                let mut sink = [0u8; 64];
                while matches!(control.read(&mut sink).await, Ok(n) if n > 0) {}
                bail!("{device} stopped it")
            }
            _ => bail!("one end must be here"),
        }
    }

    /// `rule` with its device (as written) turned into an ID.
    pub fn resolve_rule(&self, mut rule: Rule) -> Result<Rule> {
        for end in [&mut rule.from, &mut rule.to] {
            if let Some(d) = &end.device {
                end.device = Some(self.find_device(d).ok_or_else(|| {
                    anyhow!("no device matches {d:?} (see `remotesync devices`)")
                })?);
            }
        }
        Ok(rule)
    }
}

/// Forgets a listen's back-route when its forward ends.
struct Forget(Arc<Node>, u64);

impl Drop for Forget {
    fn drop(&mut self) {
        self.0.tunnel.backs.locked().remove(&self.1);
    }
}

/// One side of a forward: a port on a device (its ID), or here (None).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct End {
    pub device: Option<String>,
    pub port: u16,
}

/// `<from> to <to>`: the service at `from`, shown at `to`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub from: End,
    pub to: End,
    pub udp: bool,
    /// The listening side listens on every interface, not only localhost.
    pub lan: bool,
    /// How the devices were written, for messages.
    #[serde(default)]
    pub text: String,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// One side as written: `here:5432`, `5432`, `dragonfly:5432`,
/// `dragonfly:udp/53`. (device as written or None, port.)
fn parse_end(s: &str) -> Result<(Option<String>, Port)> {
    match s.rsplit_once(':') {
        Some((device, port)) => {
            let port: Port = port.parse()?;
            if device.is_empty() {
                bail!("{s:?}: a device before the colon");
            }
            let device = (device != "here").then(|| device.to_string());
            Ok((device, port))
        }
        None => Ok((None, s.parse()?)),
    }
}

/// Parses `A to B [C to D …]`. Devices stay as written (`resolve` turns
/// them into IDs).
pub fn parse_rules(
    args: &[String],
    lan: bool,
    resolve: impl Fn(&str) -> Result<String>,
) -> Result<Vec<Rule>> {
    let (given, rest) = args.as_chunks::<3>();
    if given.is_empty() || !rest.is_empty() {
        bail!(
            "no rule given: for example, `dragonfly:5432 to here:5432` or `here:3000 to dragonfly:3000`"
        );
    }
    let mut rules = Vec::new();
    for [from, to, dest] in given {
        if to != "to" {
            bail!("expected `to` between {from:?} and {dest:?}");
        }
        let (fd, fp) = parse_end(from)?;
        let (td, tp) = parse_end(dest)?;
        match (&fd, &td) {
            (None, None) => bail!("{from} to {dest}: one end must be another device"),
            (Some(_), Some(_)) => {
                bail!("{from} to {dest}: one end must be here")
            }
            _ => {}
        }
        let udp = fp.udp || tp.udp;
        rules.push(Rule {
            from: End {
                device: fd.as_deref().map(&resolve).transpose()?,
                port: fp.number,
            },
            to: End {
                device: td.as_deref().map(&resolve).transpose()?,
                port: tp.number,
            },
            udp,
            lan,
            text: format!("{from} to {dest}"),
        });
    }
    Ok(rules)
}
