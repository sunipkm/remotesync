//! Chat with other devices: delivery, files offered and fetched, read
//! receipts.

use crate::Locked;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::chat;
use crate::fsutil;
use crate::identity::{self};
use crate::protocol::{Msg, Request, Summary, expect_msg, write_msg};
use crate::sync::{self, Progress};
use crate::transport::Stream;

use super::*;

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

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn serve_chat_file(
        self: Arc<Self>,
        mut stream: Stream,
        peer_id: String,
        id: String,
        ts: i64,
        name: String,
        size: u64,
        contact: bool,
    ) -> Result<()> {
        // A retry of something already here: done, or still waiting for
        // this user to accept it.
        let existing = self.chat.locked().get(&peer_id, &id);
        if let Some(m) = existing {
            let waiting = matches!(m.status, chat::Status::Offered | chat::Status::Receiving);
            write_msg(
                &mut stream,
                if waiting { &Msg::Pending } else { &Msg::Done },
            )
            .await?;
            stream.finish().await;
            return Ok(());
        }
        let safe = safe_attachment_name(&name);
        // Large files from contacts wait for this user to accept them.
        if contact && size > chat::CONTACT_AUTO_ACCEPT {
            let kind = chat::FileKind::of(&safe);
            self.receive_chat(
                &peer_id,
                id,
                ts,
                chat::Body::File {
                    name: safe,
                    size,
                    kind,
                },
                None,
                chat::Status::Offered,
            );
            write_msg(&mut stream, &Msg::Pending).await?;
            stream.finish().await;
            return Ok(());
        }
        let dir = self.chat.locked().media_dir(&peer_id);
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(fsutil::unique_child(&dir, &safe));
        write_msg(&mut stream, &Msg::Accepted).await?;

        let peer = self.device_name(&peer_id).unwrap_or_default();
        let t = self.new_transfer(Direction::Incoming, &peer, safe.clone());
        *t.place.locked() = Some(target.clone());
        t.set_stream(&stream);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        let res = cancellable(&prog, async {
            receive_blob(&mut stream, &target, size, &prog).await?;
            write_msg(&mut stream, &Msg::Accepted).await
        })
        .await;
        if res.is_err() && prog.is_cancelled() {
            let _ = write_msg(&mut stream, &Msg::Cancelled).await;
        }
        stream.finish().await;
        match res {
            Ok(()) => {
                self.finish(&t, Ok(single_file_summary(size)));
                let kind = chat::FileKind::of(&safe);
                self.receive_chat(
                    &peer_id,
                    id,
                    ts,
                    chat::Body::File {
                        name: safe,
                        size,
                        kind,
                    },
                    Some(target),
                    chat::Status::Received,
                );
            }
            Err(e) => self.finish(&t, Err(e)),
        }
        Ok(())
    }

    /// A contact accepted an attachment this device offered (`Pending`):
    /// send it, if it really is one of ours to that contact.
    pub(super) async fn serve_chat_fetch(
        self: Arc<Self>,
        mut stream: Stream,
        peer_id: String,
        id: String,
    ) -> Result<()> {
        let msg = self.chat.locked().get(&peer_id, &id);
        let offer = msg.and_then(|m| match (&m.body, &m.path) {
            (chat::Body::File { name, .. }, Some(path))
                if m.outgoing && m.status == chat::Status::Awaiting =>
            {
                Some((name.clone(), path.clone()))
            }
            _ => None,
        });
        // Offered to all of a person's devices: the first to fetch it takes
        // it, and the offer ends on the others.
        let taken = self.sibling_devices(&peer_id).iter().any(|d| {
            self.chat.locked().get(d, &id).is_some_and(|m| {
                matches!(
                    m.status,
                    chat::Status::Sending | chat::Status::Delivered | chat::Status::Read
                )
            })
        });
        let offer = offer.filter(|_| !taken);
        let Some((name, path)) = offer else {
            let why = if taken {
                "accepted on another of their devices"
            } else {
                "that file is no longer offered"
            };
            write_msg(&mut stream, &Msg::Error(why.into())).await?;
            stream.finish().await;
            return Ok(());
        };
        let size = match std::fs::metadata(&path) {
            Ok(md) => md.len(),
            Err(e) => {
                write_msg(&mut stream, &Msg::Error(format!("{name} is gone: {e}"))).await?;
                stream.finish().await;
                return Ok(());
            }
        };
        write_msg(&mut stream, &Msg::Accepted).await?;
        let peer = self.device_name(&peer_id).unwrap_or_default();
        let t = self.new_transfer(Direction::Outgoing, &peer, name.clone());
        *t.place.locked() = Some(path.clone());
        t.set_stream(&stream);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .locked()
            .insert(progress_key(&peer_id, &id), prog.clone());
        self.set_chat_status(&peer_id, &id, chat::Status::Sending);
        let res = cancellable(&prog, async {
            send_blob(&mut stream, &path, size, &prog).await?;
            match sync::recv(&mut stream, &prog).await? {
                Msg::Accepted => Ok(()),
                other => bail!("unexpected reply {other:?}"),
            }
        })
        .await;
        if res.is_err() && prog.is_cancelled() {
            let _ = write_msg(&mut stream, &Msg::Cancelled).await;
        }
        stream.finish().await;
        self.chat_progress
            .locked()
            .remove(&progress_key(&peer_id, &id));
        // Not delivered: still on offer, they can accept again.
        let status = if res.is_ok() {
            chat::Status::Delivered
        } else {
            chat::Status::Awaiting
        };
        self.set_chat_status(&peer_id, &id, status);
        if res.is_ok() {
            // Delivered to one of the person's devices: done for all.
            for d in self.sibling_devices(&peer_id) {
                let awaiting = self
                    .chat
                    .locked()
                    .get(&d, &id)
                    .is_some_and(|m| m.status == chat::Status::Awaiting);
                if awaiting {
                    self.set_chat_status(&d, &id, chat::Status::Delivered);
                }
            }
        }
        let summary = res.map(|_| single_file_summary(size));
        self.finish(&t, summary);
        Ok(())
    }

    fn set_chat_status(&self, peer: &str, id: &str, status: chat::Status) {
        if let Err(e) = self.chat.locked().set_status(peer, id, status) {
            log::warn!("chat: {e:#}");
        }
        self.notify();
        self.copy_chat(peer, id);
    }

    /// The contact turned down an attachment this device offered.
    pub(super) fn chat_offer_declined(&self, peer: &str, id: &str) {
        let awaiting = self
            .chat
            .locked()
            .get(peer, id)
            .is_some_and(|m| m.outgoing && m.status == chat::Status::Awaiting);
        if awaiting {
            self.set_chat_status(peer, id, chat::Status::Declined);
        }
    }

    /// Downloads an attachment a contact offered (status `Offered`).
    /// Returns once it's here, or fails, leaving it on offer.
    pub async fn chat_accept(self: &Arc<Self>, peer: &str, id: &str) -> Result<()> {
        let msg = self.chat.locked().get(peer, id);
        let Some((name, size)) = msg.and_then(|m| match m.body {
            chat::Body::File { name, size, .. }
                if !m.outgoing && m.status == chat::Status::Offered =>
            {
                Some((name, size))
            }
            _ => None,
        }) else {
            bail!("that file is not waiting to be accepted");
        };
        self.set_chat_status(peer, id, chat::Status::Receiving);
        let res = self.fetch_offered(peer, id, &name, size).await;
        match &res {
            Ok(target) => {
                let target = target.clone();
                let _ = self.chat.locked().update(peer, id, |m| {
                    m.status = chat::Status::Received;
                    m.path = Some(target);
                });
                self.notify();
                self.copy_chat(peer, id);
            }
            Err(_) => self.set_chat_status(peer, id, chat::Status::Offered),
        }
        self.chat_progress.locked().remove(&progress_key(peer, id));
        let who = self.device_name(peer).unwrap_or_default();
        res.map(|_| ())
            .map_err(|e| anyhow!(describe_failure(&e, &who)))
    }

    async fn fetch_offered(
        self: &Arc<Self>,
        peer: &str,
        id: &str,
        name: &str,
        size: u64,
    ) -> Result<PathBuf> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
        write_msg(
            &mut s,
            &Msg::Request(Request::ChatFetch { id: id.to_string() }),
        )
        .await?;
        match expect_msg(&mut s).await? {
            Msg::Accepted => {}
            Msg::Error(e) => bail!("{e}"),
            other => bail!("unexpected reply {other:?}"),
        }
        let dir = self.chat.locked().media_dir(peer);
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(fsutil::unique_child(&dir, name));
        let who = self.device_name(peer).unwrap_or_default();
        let t = self.new_transfer(Direction::Incoming, &who, name.to_string());
        *t.place.locked() = Some(target.clone());
        *t.transport.locked() = Some(s.kind());
        t.set_peer(&s);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .locked()
            .insert(progress_key(peer, id), prog.clone());
        let res = cancellable(&prog, async {
            receive_blob(&mut s, &target, size, &prog).await?;
            write_msg(&mut s, &Msg::Accepted).await
        })
        .await;
        if res.is_err() && prog.is_cancelled() {
            let _ = write_msg(&mut s, &Msg::Cancelled).await;
        }
        s.finish().await;
        self.finish(
            &t,
            res.as_ref()
                .map(|_| single_file_summary(size))
                .map_err(|e| anyhow!("{e:#}")),
        );
        res.map(|_| target)
    }

    /// Turns down an attachment a contact offered, and tells them (if
    /// they can be reached; it stays declined here either way).
    pub async fn chat_decline(self: &Arc<Self>, peer: &str, id: &str) -> Result<()> {
        let offered = self
            .chat
            .locked()
            .get(peer, id)
            .is_some_and(|m| !m.outgoing && m.status == chat::Status::Offered);
        if !offered {
            bail!("that file is not waiting to be accepted");
        }
        self.set_chat_status(peer, id, chat::Status::Declined);
        let tell = async {
            let mut s = self.connect(&Target::Device(peer.to_string())).await?;
            write_msg(
                &mut s,
                &Msg::Request(Request::ChatDecline { id: id.to_string() }),
            )
            .await?;
            let _ = expect_msg(&mut s).await;
            s.finish().await;
            anyhow::Ok(())
        };
        if let Err(e) = tell.await {
            log::info!("could not tell the sender about the declined file: {e:#}");
        }
        Ok(())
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
        write_msg(
            &mut s,
            &Msg::Request(Request::ChatRead { ids: ids.to_vec() }),
        )
        .await?;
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
                    write_msg(&mut s, &Msg::Request(req)).await?;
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

    async fn deliver_file(
        &self,
        s: &mut Stream,
        peer: &str,
        msg: &chat::Message,
        name: &str,
        size: u64,
    ) -> Result<chat::Status> {
        self.config.locked().may_send_to(&s.peer_id)?;
        let path = msg
            .path
            .clone()
            .ok_or_else(|| anyhow!("attachment has no file"))?;
        let req = Request::ChatFile {
            id: msg.id.clone(),
            ts: msg.ts,
            name: name.to_string(),
            size,
        };
        write_msg(s, &Msg::Request(req)).await?;
        match expect_msg(s).await? {
            Msg::Done => return Ok(chat::Status::Delivered), // they already have it
            // A contact: their user accepts it first, then fetches it.
            Msg::Pending => return Ok(chat::Status::Awaiting),
            Msg::Accepted => {}
            other => bail!("unexpected reply {other:?}"),
        }
        let peer_name = self.device_name(peer).unwrap_or_default();
        let t = self.new_transfer(Direction::Outgoing, &peer_name, name.to_string());
        *t.place.locked() = Some(path.clone());
        *t.transport.locked() = Some(s.kind());
        t.set_peer(s);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .locked()
            .insert(progress_key(peer, &msg.id), prog.clone());
        let res = cancellable(&prog, async {
            send_blob(s, &path, size, &prog).await?;
            match sync::recv(s, &prog).await? {
                Msg::Accepted => Ok(()),
                other => bail!("unexpected reply {other:?}"),
            }
        })
        .await;
        if res.is_err() && prog.is_cancelled() {
            let _ = write_msg(s, &Msg::Cancelled).await;
        }
        let summary = res.as_ref().map(|_| single_file_summary(size));
        self.finish(
            &t,
            summary.map_err(|e| anyhow!("{}", describe_failure(e, &peer_name))),
        );
        res.map(|_| chat::Status::Delivered)
    }
}

/// Only ever a bare file name, kept inside this device's media folder.
pub(super) fn safe_attachment_name(name: &str) -> String {
    std::path::Path::new(&name.replace('\\', "/"))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "attachment".into())
}

/// Key of an attachment's live progress in `Node::chat_progress`: the same
/// message goes to every device of a person, each with its own transfer.
pub fn progress_key(peer: &str, id: &str) -> String {
    format!("{peer}/{id}")
}

fn single_file_summary(size: u64) -> Summary {
    Summary {
        files_total: 1,
        files_transferred: 1,
        bytes_sent: size,
        bytes_logical: size,
        ..Default::default()
    }
}

/// Streams one file as `Data` chunks followed by `FileEnd` with its hash.
pub(super) async fn send_blob(
    s: &mut Stream,
    path: &std::path::Path,
    size: u64,
    prog: &Progress,
) -> Result<()> {
    use tokio::io::AsyncReadExt as _;
    prog.total_files.store(1, Ordering::Relaxed);
    prog.total_bytes.store(size, Ordering::Relaxed);
    prog.mark_started();
    let mut f = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; crate::protocol::CHUNK];
    loop {
        if prog.is_cancelled() {
            return Err(sync::Abort::Local.into());
        }
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        write_msg(s, &Msg::Data(buf[..n].to_vec())).await?;
        prog.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    write_msg(
        s,
        &Msg::FileEnd {
            hash: *hasher.finalize().as_bytes(),
        },
    )
    .await?;
    prog.done_files.store(1, Ordering::Relaxed);
    Ok(())
}

/// Receives `send_blob`'s stream into `target` (via a temp file, verified
/// against the sender's hash before it's moved into place).
pub(super) async fn receive_blob(
    s: &mut Stream,
    target: &std::path::Path,
    size: u64,
    prog: &Progress,
) -> Result<()> {
    use std::io::Write as _;
    prog.total_files.store(1, Ordering::Relaxed);
    prog.total_bytes.store(size, Ordering::Relaxed);
    prog.mark_started();
    let tmp = target.with_extension("remotesync-part");
    // Removes the temp file however this ends, including the future being
    // dropped on cancel/disconnect (chat attachments are simply re-sent).
    struct RemoveOnDrop<'a>(&'a std::path::Path, bool);
    impl Drop for RemoveOnDrop<'_> {
        fn drop(&mut self) {
            if self.1 {
                let _ = std::fs::remove_file(self.0);
            }
        }
    }
    let mut guard = RemoveOnDrop(&tmp, true);
    let res = async {
        let mut f = std::fs::File::create(&tmp)?;
        let mut hasher = blake3::Hasher::new();
        loop {
            match sync::recv(s, prog).await? {
                Msg::Data(d) => {
                    hasher.update(&d);
                    f.write_all(&d)?;
                    prog.done_bytes.fetch_add(d.len() as u64, Ordering::Relaxed);
                }
                Msg::FileEnd { hash } => {
                    f.sync_all()?;
                    if hasher.finalize().as_bytes() != &hash {
                        bail!("checksum mismatch");
                    }
                    break;
                }
                other => bail!("unexpected {other:?} during attachment"),
            }
        }
        std::fs::rename(&tmp, target)?;
        prog.done_files.store(1, Ordering::Relaxed);
        anyhow::Ok(())
    }
    .await;
    guard.1 = res.is_err();
    res
}
