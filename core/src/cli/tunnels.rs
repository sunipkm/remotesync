//! `tunnel` and `forward`, where no app or daemon runs them.

use std::sync::Arc;

use anyhow::Result;

use super::args::{CollaboratorsCmd, TunnelCmd};
use super::one_shot::{collaborator, paired_id};
use crate::node::Node;
use crate::term::outln;

/// `remotesync tunnel allow`, `deny`, `status` and `collaborators`.
pub(super) async fn settings(node: &Arc<Node>, cmd: TunnelCmd) -> Result<()> {
    match cmd {
        TunnelCmd::Allow { what } => outln!("{}", node.tunnel_settings(&what, true)?),
        TunnelCmd::Deny { what } => outln!("{}", node.tunnel_settings(&what, false)?),
        TunnelCmd::Status => outln!("{}", node.tunnel_status()),
        TunnelCmd::Collaborators { device, cmd } => {
            let id = if device == "here" {
                node.id().to_string()
            } else {
                paired_id(node, &device)?
            };
            let guests = match cmd {
                None => node.device_guests(&id).await?,
                Some(CollaboratorsCmd::Add {
                    login,
                    ports,
                    no_ssh,
                }) => {
                    let account = collaborator(node, &login)?;
                    node.give_access(&id, account, !no_ssh, &ports).await?
                }
                Some(CollaboratorsCmd::Remove { login }) => {
                    node.remove_access(&id, collaborator(node, &login)?).await?
                }
            };
            outln!("{}", crate::guests::guests_text(&guests));
        }
    }
    Ok(())
}

/// `remotesync tunnel <device> <port>`.
pub(super) async fn tunnel(node: &Arc<Node>, device: &str, port: u16) -> Result<()> {
    let id = paired_id(node, device)?;
    crate::tunnel::client::tunnel_here(node, &id, port).await?;
    Ok(())
}

/// `remotesync forward`.
pub(super) async fn forward(node: &Arc<Node>, lan: bool, rule: &[String]) -> Result<()> {
    let rules = crate::tunnel::parse_rules(rule, lan, |d| paired_id(node, d))?;
    crate::tunnel::client::forward_here(node, rules).await?;
    Ok(())
}
