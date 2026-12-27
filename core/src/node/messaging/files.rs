//! Files in chats: offered, fetched, delivered and received.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, anyhow, bail};

use super::progress_key;
use crate::node::*;
use crate::protocol::{Msg, Request, Summary, expect_msg, write_msg};
use crate::sync::Progress;
use crate::transport::Stream;
use crate::{Locked, chat, fsutil, sync};

impl Node {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::node) async fn serve_chat_file(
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
    pub(in crate::node) async fn serve_chat_fetch(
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

    /// The contact turned down an attachment this device offered.
    pub(in crate::node) fn chat_offer_declined(&self, peer: &str, id: &str) {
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
        crate::protocol::write_request(&mut s, Request::ChatFetch { id: id.to_string() }).await?;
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
            crate::protocol::write_request(&mut s, Request::ChatDecline { id: id.to_string() })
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

    pub(super) async fn deliver_file(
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
        crate::protocol::write_request(s, req).await?;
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
pub(in crate::node) fn safe_attachment_name(name: &str) -> String {
    std::path::Path::new(&name.replace('\\', "/"))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "attachment".into())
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
pub(in crate::node) async fn send_blob(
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
        let data = buf.get(..n).unwrap_or_default();
        hasher.update(data);
        write_msg(s, &Msg::Data(data.to_vec())).await?;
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
pub(in crate::node) async fn receive_blob(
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
