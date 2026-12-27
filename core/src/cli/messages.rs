//! The commands about chats: `msg`, `history`, `accept-file` and
//! `decline-file`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};

use super::one_shot::{chat_message, paired_id, wait_for};
use crate::Locked;
use crate::chat;
use crate::node::Node;
use crate::term::{errln, outln};

/// `remotesync msg`.
pub(super) async fn msg(
    node: &Arc<Node>,
    device: &str,
    text: Option<String>,
    file: Vec<PathBuf>,
) -> Result<()> {
    // A person (all their devices) or one device.
    let person = node.find_person(device).and_then(|id| {
        node.config
            .locked()
            .people
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.devices.clone())
    });
    let ids = match person {
        Some(ids) => ids,
        None => vec![paired_id(node, device)?],
    };
    for id in &ids {
        wait_for(node, id, 1.0).await;
    }
    if text.is_none() && file.is_empty() {
        bail!("nothing to send: give a message, --file, or both");
    }
    if let Some(text) = text {
        node.chat_send_text(&ids, text);
    }
    let files = file
        .into_iter()
        .map(crate::term::absolute)
        .collect::<std::io::Result<Vec<_>>>()?;
    if node.chat_send_files(&ids, files) > 0 {
        errln!("Skipped folders and missing files. Attachments must be files.");
    }
    // Wait for every queued message to be delivered or fail.
    let sending = |id: &String| {
        node.chat
            .locked()
            .messages(id)
            .iter()
            .filter(|m| m.status == chat::Status::Sending)
            .count()
    };
    while ids.iter().map(sending).sum::<usize>() > 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut failed = 0;
    for id in &ids {
        let name = node.device_name(id).unwrap_or_default();
        for m in node.chat.locked().messages(id).iter().rev().take(16) {
            if let chat::Status::Failed(e) = &m.status {
                errln!("Not delivered to {name}: {} ({e})", m.preview());
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} message(s) not delivered");
    }
    outln!("Delivered.");
    Ok(())
}

/// `remotesync history`.
pub(super) fn history(node: &Node, device: &str, limit: usize) -> Result<()> {
    let id = paired_id(node, device)?;
    let name = node.device_name(&id).unwrap_or_default();
    let msgs = node.chat.locked().messages(&id).clone();
    for m in msgs.iter().rev().take(limit).rev() {
        let when = chrono::DateTime::from_timestamp_millis(m.ts)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let who = if m.outgoing { "You" } else { name.as_str() };
        let status = match &m.status {
            chat::Status::Failed(e) => format!("  [not delivered: {e}]"),
            chat::Status::Awaiting => "  [waiting for acceptance]".into(),
            chat::Status::Declined => "  [declined]".into(),
            chat::Status::Offered => format!(
                "  [offered: remotesync accept-file {device} {}]",
                m.id.get(..8).unwrap_or(&m.id)
            ),
            _ => String::new(),
        };
        let path = m
            .path
            .as_ref()
            .filter(|_| !m.outgoing)
            .map(|p| format!("  ({})", p.display()))
            .unwrap_or_default();
        outln!("{when}  {who}: {}{path}{status}", m.preview());
    }
    Ok(())
}

/// `remotesync accept-file`.
pub(super) async fn accept_file(node: &Arc<Node>, device: &str, message: &str) -> Result<()> {
    let id = paired_id(node, device)?;
    let msg = chat_message(node, &id, message)?;
    wait_for(node, &id, 1.0).await;
    node.chat_accept(&id, &msg).await?;
    outln!("Downloaded.");
    Ok(())
}

/// `remotesync decline-file`.
pub(super) async fn decline_file(node: &Arc<Node>, device: &str, message: &str) -> Result<()> {
    let id = paired_id(node, device)?;
    let msg = chat_message(node, &id, message)?;
    wait_for(node, &id, 1.0).await;
    node.chat_decline(&id, &msg).await?;
    outln!("Declined.");
    Ok(())
}
