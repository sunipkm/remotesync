//! Chat across the account's own devices: copies, catching up, deletions.

use crate::Locked;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};

use crate::chat;
use crate::config::Relation;
use crate::fsutil;
use crate::identity::{self};
use crate::protocol::{Msg, Request, expect_msg, write_msg};
use crate::sync::{self};
use crate::transport::Stream;

use super::*;

impl Node {
    /// The other devices of the person `device` belongs to.
    pub(super) fn sibling_devices(&self, device: &str) -> Vec<String> {
        self.config
            .locked()
            .person_of(device)
            .map(|p| p.devices.iter().filter(|d| *d != device).cloned().collect())
            .unwrap_or_default()
    }

    /// This account's other devices.
    fn own_devices(&self) -> Vec<String> {
        self.config
            .locked()
            .peers
            .iter()
            .filter(|p| p.relation == Relation::Device)
            .map(|p| p.id.clone())
            .collect()
    }

    /// Copies a message of a conversation with a collaborator to this
    /// account's other devices (best effort: those offline catch up when
    /// they're next synced with, see `catch_up_chat`). Small attachments go
    /// along; larger ones are fetched when first opened there.
    pub fn copy_chat(&self, peer: &str, id: &str) {
        if self.config.locked().relation(peer) != Some(Relation::Contact) {
            return;
        }
        // A one-shot CLI command exits before copies would land; the
        // running app catches up instead.
        if self.account.locked().passive {
            return;
        }
        let Some(msg) = self.chat.locked().get(peer, id) else {
            return;
        };
        if !chat::copyable(&msg.status) {
            return;
        }
        let media = match (&msg.body, &msg.path) {
            (chat::Body::File { size, .. }, Some(p))
                if *size <= chat::COPY_MEDIA_MAX && p.exists() =>
            {
                Some((p.clone(), *size))
            }
            _ => None,
        };
        let Some(node) = self.me.upgrade() else {
            return;
        };
        for device in self.own_devices() {
            let (node, peer, msg, media) =
                (node.clone(), peer.to_string(), msg.clone(), media.clone());
            self.rt.spawn(async move {
                if let Err(e) = node.send_chat_copy(&device, &peer, msg, media).await {
                    log::debug!("chat copy to {}: {e:#}", identity::short_id(&device));
                }
            });
        }
    }

    async fn send_chat_copy(
        &self,
        device: &str,
        peer: &str,
        msg: chat::Message,
        media: Option<(PathBuf, u64)>,
    ) -> Result<()> {
        let mut s = self.connect(&Target::Device(device.to_string())).await?;
        let req = Request::ChatCopy {
            peer: peer.to_string(),
            msg: chat::Message { path: None, ..msg },
            media: media.is_some(),
        };
        crate::protocol::write_request(&mut s, req).await?;
        match (expect_msg(&mut s).await?, media) {
            (Msg::Accepted, Some((path, size))) => {
                let prog = sync::Progress::default();
                send_blob(&mut s, &path, size, &prog).await?;
                expect_msg(&mut s).await?;
            }
            (Msg::Accepted | Msg::Done, _) => {}
            (other, _) => bail!("unexpected reply {other:?}"),
        }
        s.finish().await;
        Ok(())
    }

    pub(super) async fn serve_chat_copy(
        self: Arc<Self>,
        mut stream: Stream,
        peer: String,
        mut msg: chat::Message,
        media: bool,
    ) -> Result<()> {
        if media {
            let have = self
                .chat
                .locked()
                .get(&peer, &msg.id)
                .and_then(|m| m.path)
                .is_some_and(|p| p.exists());
            if have {
                write_msg(&mut stream, &Msg::Done).await?;
            } else if let chat::Body::File { name, size, .. } = &msg.body {
                let dir = self.chat.locked().media_dir(&peer);
                std::fs::create_dir_all(&dir)?;
                let target = dir.join(fsutil::unique_child(&dir, &safe_attachment_name(name)));
                write_msg(&mut stream, &Msg::Accepted).await?;
                let prog = sync::Progress::default();
                receive_blob(&mut stream, &target, *size, &prog).await?;
                write_msg(&mut stream, &Msg::Accepted).await?;
                msg.path = Some(target);
            }
        } else {
            msg.path = None;
            write_msg(&mut stream, &Msg::Accepted).await?;
        }
        stream.finish().await;
        let changed = self.chat.locked().merge(&peer, msg)?;
        if changed {
            self.notify();
        }
        Ok(())
    }

    /// One page of a chat catch-up (see `Request::ChatCatchUp`): settled
    /// messages with collaborators' devices since `since`, oldest first,
    /// after `after`; and, on the first page, the deletions since.
    pub(super) fn chat_page(
        &self,
        since: i64,
        after: Option<(i64, String)>,
    ) -> crate::protocol::ChatPage {
        /// Messages per page (about 100 kB compressed).
        const PAGE: usize = 2000;
        let peers: Vec<String> = self
            .config
            .locked()
            .peers
            .iter()
            .filter(|p| p.relation == Relation::Contact)
            .map(|p| p.id.clone())
            .collect();
        let mut store = self.chat.locked();
        let mut copies: Vec<(String, chat::Message)> = Vec::new();
        for p in peers {
            copies.extend(store.since(&p, since).into_iter().map(|m| (p.clone(), m)));
        }
        copies.sort_by(|(_, a), (_, b)| (a.ts, &a.id).cmp(&(b.ts, &b.id)));
        if let Some((ts, id)) = &after {
            copies.retain(|(_, m)| (m.ts, &m.id) > (*ts, id));
        }
        let more = copies.len() > PAGE;
        copies.truncate(PAGE);
        let deletions = if after.is_none() {
            store.deletions_since(since)
        } else {
            Vec::new()
        };
        crate::protocol::ChatPage {
            copies,
            deletions,
            more,
        }
    }

    /// Takes in what another of the account's devices has of the
    /// conversations with collaborators, and the deletions made there,
    /// since the last time (kept across restarts), page by page.
    pub(crate) async fn catch_up_chat(&self, device: &str) -> Result<()> {
        let since = self.chat.locked().caught_up(device);
        let started = chat::now_ms();
        let mut after: Option<(i64, String)> = None;
        let mut changed = false;
        // At most this many pages in one go (2,000 messages each).
        for _ in 0..500 {
            let mut s = self.connect(&Target::Device(device.to_string())).await?;
            let req = Request::ChatCatchUp {
                since,
                after: after.clone(),
            };
            crate::protocol::write_request(&mut s, req).await?;
            let reply = expect_msg(&mut s).await;
            s.finish().await;
            let page: crate::protocol::ChatPage = match reply? {
                Msg::ChatPage(bytes) => crate::protocol::unpack(&bytes)?,
                other => bail!("unexpected reply {other:?}"),
            };
            // Deletions first, so no copy brings back what they removed.
            changed |= self.chat_apply_deletions_quiet(device, page.deletions);
            {
                let mut store = self.chat.locked();
                for (peer, msg) in &page.copies {
                    changed |= store.merge(
                        peer,
                        chat::Message {
                            path: None,
                            ..msg.clone()
                        },
                    )?;
                }
            }
            match (page.more, page.copies.last()) {
                (true, Some((_, last))) => after = Some((last.ts, last.id.clone())),
                _ => break,
            }
        }
        // Clocks differ between devices: overlap a little (merging twice
        // changes nothing).
        self.chat
            .locked()
            .set_caught_up(device, started - 10 * 60 * 1000)?;
        if changed {
            self.notify();
        }
        Ok(())
    }

    /// Deletions from another of the account's devices (`from`): a
    /// conversation that device had with this one is, here, the one with
    /// `from`. Returns whether anything went.
    fn chat_apply_deletions_quiet(&self, from: &str, deletions: Vec<chat::Deletion>) -> bool {
        let me = self.id().to_string();
        let mut store = self.chat.locked();
        let mut changed = false;
        for d in deletions {
            let d = if d.peer() == me { d.for_peer(from) } else { d };
            match store.apply(&d, true) {
                Ok(c) => changed |= c,
                Err(e) => log::warn!("chat deletion: {e:#}"),
            }
        }
        changed
    }

    pub(super) fn chat_apply_deletions(&self, from: &str, deletions: Vec<chat::Deletion>) {
        if self.chat_apply_deletions_quiet(from, deletions) {
            self.notify();
        }
    }

    /// Passes deletions made here on to the account's other devices; any
    /// that's offline gets them with its next catch-up.
    fn share_deletions(self: &Arc<Self>, deletions: Vec<chat::Deletion>) {
        if deletions.is_empty() || self.account.locked().passive {
            return;
        }
        for device in self.own_devices() {
            let (node, deletions) = (self.clone(), deletions.clone());
            self.rt.spawn(async move {
                let send = async {
                    let mut s = node.connect(&Target::Device(device.clone())).await?;
                    crate::protocol::write_request(&mut s, Request::ChatDeleted { deletions })
                        .await?;
                    let reply = expect_msg(&mut s).await;
                    s.finish().await;
                    match reply? {
                        Msg::Accepted => Ok(()),
                        other => bail!("unexpected reply {other:?}"),
                    }
                };
                if let Err(e) = send.await {
                    log::debug!("chat deletions to {}: {e:#}", identity::short_id(&device));
                }
            });
        }
    }

    fn chat_delete_with(
        self: &Arc<Self>,
        devices: &[String],
        f: impl Fn(&mut chat::Store, &str) -> Result<chat::Deletion>,
    ) -> Result<()> {
        let mut deletions = Vec::new();
        let mut first_error = None;
        {
            let mut store = self.chat.locked();
            for d in devices {
                match f(&mut store, d) {
                    Ok(del) => deletions.push(del),
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
        }
        self.notify();
        self.share_deletions(deletions);
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Deletes a message from the conversation with `devices` (one, or a
    /// person's), here and on the account's other devices.
    pub fn chat_delete_message(self: &Arc<Self>, devices: &[String], id: &str) -> Result<()> {
        self.chat_delete_with(devices, |s, d| s.delete(d, id))
    }

    /// Deletes the messages sent between `from` and `to` (ms), here and on
    /// the account's other devices.
    pub fn chat_delete_range(
        self: &Arc<Self>,
        devices: &[String],
        from: i64,
        to: i64,
    ) -> Result<()> {
        if from >= to {
            bail!("the range is empty");
        }
        self.chat_delete_with(devices, |s, d| s.delete_range(d, from, to, true))
    }

    /// Deletes the whole conversation, here and on the account's other
    /// devices.
    pub fn chat_delete_chat(self: &Arc<Self>, devices: &[String]) -> Result<()> {
        self.chat_delete_with(devices, |s, d| s.delete_chat(d))
    }

    /// Applies this device's "keep chat history" limit, at most hourly:
    /// older messages go here (not on the account's other devices, which
    /// have their own setting).
    pub(super) fn chat_apply_retention(&self) {
        let days = self.config.locked().chat_keep_days;
        if days == 0 || self.leaves_chats.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        {
            let mut swept = self.chat_swept.locked();
            if swept.is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
                return;
            }
            *swept = Some(std::time::Instant::now());
        }
        let before = chat::now_ms() - i64::from(days) * 86_400_000;
        let mut store = self.chat.locked();
        let mut changed = false;
        for peer in store.peers() {
            let gone = store.messages(&peer).iter().any(|m| m.ts < before);
            if gone {
                match store.delete_range(&peer, i64::MIN, before, false) {
                    Ok(_) => changed = true,
                    Err(e) => log::warn!("chat retention: {e:#}"),
                }
            }
        }
        drop(store);
        if changed {
            self.notify();
        }
    }

    pub(super) async fn serve_chat_media(
        self: Arc<Self>,
        mut stream: Stream,
        peer: String,
        id: String,
    ) -> Result<()> {
        let file = self
            .chat
            .locked()
            .get(&peer, &id)
            .and_then(|m| m.path)
            .filter(|p| p.exists());
        let size = file
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        let (Some(path), Some(size)) = (file, size) else {
            write_msg(&mut stream, &Msg::Error("not on this device".into())).await?;
            stream.finish().await;
            return Ok(());
        };
        write_msg(&mut stream, &Msg::Accepted).await?;
        let prog = sync::Progress::default();
        send_blob(&mut stream, &path, size, &prog).await?;
        expect_msg(&mut stream).await?;
        stream.finish().await;
        Ok(())
    }

    /// Fetches an attachment of a copied message from whichever of the
    /// account's other devices has it.
    pub async fn chat_fetch_copy(self: &Arc<Self>, peer: &str, id: &str) -> Result<()> {
        let msg = self
            .chat
            .locked()
            .get(peer, id)
            .ok_or_else(|| anyhow!("no such message"))?;
        let chat::Body::File { name, size, .. } = &msg.body else {
            bail!("not an attachment");
        };
        let dir = self.chat.locked().media_dir(peer);
        std::fs::create_dir_all(&dir)?;
        for device in self.own_devices() {
            let got = async {
                let mut s = self.connect(&Target::Device(device.clone())).await?;
                crate::protocol::write_request(
                    &mut s,
                    Request::ChatMedia {
                        peer: peer.to_string(),
                        id: id.to_string(),
                    },
                )
                .await?;
                match expect_msg(&mut s).await? {
                    Msg::Accepted => {}
                    other => bail!("{other:?}"),
                }
                let target = dir.join(fsutil::unique_child(&dir, &safe_attachment_name(name)));
                let prog = self
                    .chat_progress
                    .locked()
                    .entry(progress_key(peer, id))
                    .or_default()
                    .clone();
                receive_blob(&mut s, &target, *size, &prog).await?;
                write_msg(&mut s, &Msg::Accepted).await?;
                s.finish().await;
                anyhow::Ok(target)
            }
            .await;
            self.chat_progress.locked().remove(&progress_key(peer, id));
            match got {
                Ok(target) => {
                    self.chat
                        .locked()
                        .update(peer, id, |m| m.path = Some(target))?;
                    self.notify();
                    return Ok(());
                }
                Err(e) => log::debug!("attachment from {}: {e:#}", identity::short_id(&device)),
            }
        }
        bail!("none of your other devices with this file is reachable")
    }
}
