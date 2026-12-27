//! Commands on the settings.

use std::path::PathBuf;
use std::sync::Arc;

use super::dto::Settings;
use super::{Res, plain};
use crate::node::Node;
use crate::{Locked, config, discovery};

pub(super) fn save_settings(node: &Arc<Node>, settings: Settings) -> Res<()> {
    if settings.name.trim().is_empty() {
        return Err("A device name must not be empty".into());
    }
    let mut names = std::collections::HashSet::new();
    for s in &settings.shares {
        if s.name.is_empty() || s.name.contains('/') || !names.insert(s.name.clone()) {
            return Err("Share names must be unique and must not contain '/'".into());
        }
    }
    let old_name = {
        let mut c = node.config.locked();
        let old = c.name.clone();
        c.name = settings.name.trim().to_string();
        c.port = settings.port;
        c.download_dir = PathBuf::from(settings.download_dir.trim());
        c.close_to_tray = settings.close_to_tray;
        c.read_receipts = settings.read_receipts;
        c.chat_keep_days = settings.chat_keep_days;
        c.transport = settings.transport;
        c.respect_gitignore = settings.respect_gitignore;
        settings.notifications.apply(&mut c.notifications);
        c.shares = settings
            .shares
            .iter()
            .map(|s| config::Share {
                name: s.name.clone(),
                path: PathBuf::from(&s.path),
                writable: s.writable,
            })
            .collect();
        old
    };
    node.save_config().map_err(plain)?;
    if old_name != settings.name.trim() {
        discovery::readvertise(node, &old_name);
        node.publish_name(settings.name.trim());
    }
    node.notify();
    Ok(())
}

/// Something changed for the front end (it shows a fresh state).
pub(super) fn refresh(node: &Arc<Node>) -> Res<()> {
    node.notify();
    Ok(())
}
