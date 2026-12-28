//! Chat with other devices: delivery, files offered and fetched, read
//! receipts.

mod files;

pub(super) use files::{receive_blob, safe_attachment_name, send_blob};

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::*;
use crate::protocol::{Msg, Request, expect_msg};
use crate::{Locked, chat, fsutil, identity};

impl Node {
    pub(super) fn receive_chat(
        &self,
        peer: &str,
        id: String,
        ts: i64,
        body: chat::Body,
        path: Option<PathBuf>,
        status: chat::Status,
    ) {
        let copy_id = id.clone();
        {
            let mut store = self.chat.locked();
            if store.contains(peer, &id) {
                return; // a retry of something we already have
            }
            let msg = chat::Message {
                id,
                ts,
                outgoing: false,
                body,
                status,
                path,
                receipt: false,
            };
            log::info!(
                "message from {}: {}",
                self.device_name(peer).unwrap_or_default(),
                msg.preview()
            );
            if let Err(e) = store.add(peer, msg) {
                log::warn!("chat: {e:#}");
            }
            *store.unread.entry(peer.to_string()).or_default() += 1;
        }
        self.push_ui_event(UiEvent::Chat(peer.to_string()));
        self.copy_chat(peer, &copy_id);
    }

    fn set_chat_status(&self, peer: &str, id: &str, status: chat::Status) {
        if let Err(e) = self.chat.locked().set_status(peer, id, status) {
            log::warn!("chat: {e:#}");
        }
        self.notify();
        self.copy_chat(peer, id);
    }

    /// Queues a text message and starts delivering it.
    /// Queues a text message to each of `peers` (the devices of one
    /// conversation: a device, or every device of a person), under one ID.
    pub fn chat_send_text(self: &Arc<Self>, peers: &[String], text: String) {
        let msg = chat::Message {
            id: chat::new_id(),
            ts: chat::now_ms(),
            outgoing: true,
            body: chat::Body::Text(text),
            status: chat::Status::Sending,
            path: None,
            receipt: false,
        };
        for peer in peers {
            self.chat_queue(peer, msg.clone());
        }
    }

    /// Queues each file as an attachment. Folders can't be attachments
    /// (use Send for those); returns how many paths were skipped.
    pub fn chat_send_files(self: &Arc<Self>, peers: &[String], paths: Vec<PathBuf>) -> usize {
        let mut skipped = 0;
        for path in paths {
            let Ok(md) = std::fs::metadata(&path) else {
                skipped += 1;
                continue;
            };
            if !md.is_file() {
                skipped += 1;
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let msg = chat::Message {
                id: chat::new_id(),
                ts: chat::now_ms(),
                outgoing: true,
                body: chat::Body::File {
                    kind: chat::FileKind::of(&name),
                    name,
                    size: md.len(),
                },
                status: chat::Status::Sending,
                path: Some(path),
                receipt: false,
            };
            for peer in peers {
                self.chat_queue(peer, msg.clone());
            }
        }
        skipped
    }

    /// Sends pasted media (an image, or a file the clipboard held) as an
    /// attachment. It has no file of its own, so it is saved with the
    /// conversation's attachments, once for each device (a hard link where
    /// the file system allows it): it is there until delivered, and goes
    /// when the message is deleted.
    pub fn chat_send_pasted(
        self: &Arc<Self>,
        peers: &[String],
        name: &str,
        data: &[u8],
    ) -> Result<()> {
        if data.len() as u64 > chat::PASTE_MAX {
            bail!("too large to paste: attach the file instead");
        }
        if peers.is_empty() {
            bail!("no device to send to");
        }
        let name = safe_attachment_name(name);
        let mut paths: Vec<(String, PathBuf)> = Vec::new();
        let saved = peers.iter().try_for_each(|peer| -> Result<()> {
            let dir = self.chat.locked().media_dir(peer);
            std::fs::create_dir_all(&dir).context("creating the attachments folder")?;
            let path = dir.join(fsutil::unique_child(&dir, &name));
            match paths.first() {
                None => std::fs::write(&path, data).context("saving the pasted file")?,
                Some((_, first)) => {
                    if std::fs::hard_link(first, &path).is_err() {
                        std::fs::copy(first, &path).context("saving the pasted file")?;
                    }
                }
            }
            paths.push((peer.clone(), path));
            Ok(())
        });
        if let Err(e) = saved {
            // Nothing is sent: the copies already saved go too.
            for (_, p) in &paths {
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }
        let msg = chat::Message {
            id: chat::new_id(),
            ts: chat::now_ms(),
            outgoing: true,
            body: chat::Body::File {
                kind: chat::FileKind::of(&name),
                name,
                size: data.len() as u64,
            },
            status: chat::Status::Sending,
            path: None,
            receipt: false,
        };
        for (peer, path) in paths {
            self.chat_queue(
                &peer,
                chat::Message {
                    path: Some(path),
                    ..msg.clone()
                },
            );
        }
        Ok(())
    }

    fn chat_queue(self: &Arc<Self>, peer: &str, msg: chat::Message) {
        if let Err(e) = self.chat.locked().add(peer, msg.clone()) {
            log::warn!("chat: {e:#}");
        }
        self.notify();
        self.spawn_deliver(peer.to_string(), msg);
    }

    pub fn chat_retry(self: &Arc<Self>, peer: &str, id: &str) {
        let msg = {
            let mut store = self.chat.locked();
            let msg = store.messages(peer).iter().find(|m| m.id == id).cloned();
            if msg.is_some() {
                let _ = store.set_status(peer, id, chat::Status::Sending);
            }
            msg
        };
        if let Some(msg) = msg {
            self.notify();
            self.spawn_deliver(peer.to_string(), msg);
        }
    }

    /// `peer` showed up: delivers what was waiting for it, and read
    /// receipts it hasn't had; at most every 25 seconds.
    pub fn chat_retry_failed(self: &Arc<Self>, peer: &str) {
        if self.leaves_chats.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let (waiting, receipts) = {
            let mut store = self.chat.locked();
            (store.waiting(peer), store.receipts_due(peer))
        };
        if waiting.is_empty() && receipts.is_empty() {
            return;
        }
        {
            let mut last = self.chat_retry.locked();
            if last
                .get(peer)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(25))
            {
                return;
            }
            last.insert(peer.to_string(), std::time::Instant::now());
        }
        for m in waiting {
            self.chat_retry(peer, &m.id);
        }
        if !receipts.is_empty() {
            self.spawn_receipts(peer.to_string());
        }
    }

    /// The user saw the conversation with `devices` (one, or a person's):
    /// received messages become read, and each sender is told (if read
    /// receipts are on).
    pub fn chat_seen(self: &Arc<Self>, devices: &[String]) {
        let mut changed = false;
        for d in devices {
            let due = {
                let mut store = self.chat.locked();
                changed |= store.unread.remove(d).is_some();
                store.mark_seen(d).unwrap_or_else(|e| {
                    log::warn!("chat: {e:#}");
                    Vec::new()
                })
            };
            if !due.is_empty() {
                changed = true;
                self.spawn_receipts(d.clone());
            }
        }
        if changed {
            self.notify();
        }
    }

    /// Tells `peer` which of its messages were read here (if read receipts
    /// are on); what can't be sent now goes when it's next seen.
    fn spawn_receipts(self: &Arc<Self>, peer: String) {
        if !self.config.locked().read_receipts {
            return;
        }
        let node = self.clone();
        self.rt.spawn(async move {
            let ids = node.chat.locked().receipts_due(&peer);
            // In batches, so a long unread history doesn't make one huge
            // request.
            for batch in ids.chunks(500) {
                match node.send_receipts(&peer, batch).await {
                    Ok(()) => {
                        if let Err(e) = node.chat.locked().receipts_sent(&peer, batch) {
                            log::warn!("chat: {e:#}");
                        }
                    }
                    Err(e) => {
                        log::debug!("read receipts to {}: {e:#}", identity::short_id(&peer));
                        return;
                    }
                }
            }
        });
    }

    async fn send_receipts(&self, peer: &str, ids: &[String]) -> Result<()> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
        crate::protocol::write_request(&mut s, Request::ChatRead { ids: ids.to_vec() }).await?;
        let reply = expect_msg(&mut s).await;
        s.finish().await;
        match reply? {
            Msg::Accepted => Ok(()),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    /// `peer` read these messages this device sent it.
    pub(super) fn chat_read_by_peer(&self, peer: &str, ids: &[String]) {
        let changed = self.chat.locked().read_by_peer(peer, ids);
        match changed {
            Ok(changed) => {
                if !changed.is_empty() {
                    self.notify();
                    for id in &changed {
                        self.copy_chat(peer, id);
                    }
                }
            }
            Err(e) => log::warn!("chat: {e:#}"),
        }
    }

    fn spawn_deliver(self: &Arc<Self>, peer: String, msg: chat::Message) {
        let node = self.clone();
        self.rt.spawn(async move {
            let res = node.deliver(&peer, &msg).await;
            let status = match res {
                Ok(status) => status,
                Err(e) => {
                    let name = node.device_name(&peer).unwrap_or_default();
                    log::debug!("chat delivery to {name} failed: {e:#}");
                    chat::Status::Failed(describe_failure(&e, &name))
                }
            };
            let _ = node.chat.locked().set_status(&peer, &msg.id, status);
            node.chat_progress
                .locked()
                .remove(&progress_key(&peer, &msg.id));
            node.notify();
            node.copy_chat(&peer, &msg.id);
        });
    }

    /// Delivers one message; returns its new status (`Delivered`,
    /// `Awaiting` for an attachment the receiver has to accept first, or
    /// `Waiting` if the device can't be reached now).
    async fn deliver(self: &Arc<Self>, peer: &str, msg: &chat::Message) -> Result<chat::Status> {
        let mut s = match self.connect(&Target::Device(peer.to_string())).await {
            Ok(s) => s,
            Err(e) => {
                log::debug!("chat to {} waits: {e:#}", identity::short_id(peer));
                return Ok(chat::Status::Waiting);
            }
        };
        let res = match &msg.body {
            chat::Body::Text(text) => {
                async {
                    let req = Request::ChatText {
                        id: msg.id.clone(),
                        ts: msg.ts,
                        text: text.clone(),
                    };
                    crate::protocol::write_request(&mut s, req).await?;
                    match expect_msg(&mut s).await? {
                        Msg::Accepted => Ok(chat::Status::Delivered),
                        other => bail!("unexpected reply {other:?}"),
                    }
                }
                .await
            }
            chat::Body::File { name, size, .. } => {
                self.deliver_file(&mut s, peer, msg, name, *size).await
            }
        };
        s.finish().await;
        res
    }
}

/// Key of an attachment's live progress in `Node::chat_progress`: the same
/// message goes to every device of a person, each with its own transfer.
pub fn progress_key(peer: &str, id: &str) -> String {
    format!("{peer}/{id}")
}
