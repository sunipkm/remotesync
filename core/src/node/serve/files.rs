//! Serving files: listings and searches, and transfers other devices start.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::AsyncReadExt;

use crate::config::{Grant, Relation};
use crate::node::*;
use crate::protocol::{Msg, PushOffer, write_msg};
use crate::sync::ReceiveOptions;
use crate::transport::Stream;
use crate::{Locked, fsutil, sync};

impl Node {
    /// Sends the folder's listing, or the shares' for an empty path.
    pub(super) async fn send_listing(&self, stream: &mut Stream, path: &str) -> Result<()> {
        let listing = {
            let cfg = self.config.locked().clone();
            if path.trim_matches('/').is_empty() {
                Ok(fsutil::list_shares(&cfg))
            } else {
                fsutil::resolve_share_path(&cfg, path, false).and_then(|p| fsutil::list_dir(&p))
            }
        };
        match listing {
            Ok(l) => write_msg(stream, &Msg::Listing(l)).await?,
            Err(e) => write_msg(stream, &Msg::Error(format!("{e:#}"))).await?,
        }
        Ok(())
    }

    /// Searches the folder, or every share for an empty path, and sends what
    /// matches.
    pub(super) async fn send_search(
        &self,
        stream: &mut Stream,
        path: &str,
        query: String,
        include_hidden: bool,
    ) -> Result<()> {
        let cfg = self.config.locked().clone();
        let roots: Result<Vec<(String, PathBuf)>> = if path.trim_matches('/').is_empty() {
            Ok(cfg
                .shares
                .iter()
                .map(|s| (s.name.clone(), s.path.clone()))
                .collect())
        } else {
            fsutil::resolve_share_path(&cfg, path, false)
                .map(|p| vec![(path.trim_matches('/').to_string(), p)])
        };
        match roots {
            Ok(roots) => {
                let (hits, truncated) = tokio::task::spawn_blocking(move || {
                    fsutil::search(&roots, &query, include_hidden)
                })
                .await?;
                write_msg(stream, &Msg::SearchResults { hits, truncated }).await?;
            }
            Err(e) => write_msg(stream, &Msg::Error(format!("{e:#}"))).await?,
        }
        Ok(())
    }

    /// Returns the stream if it still needs closing, `None` once a
    /// transfer has consumed and closed it.
    pub(super) async fn serve_pull(
        self: &Arc<Self>,
        mut stream: Stream,
        peer_id: &str,
        paired: bool,
        paths: Vec<String>,
        include_ignored: bool,
    ) -> Result<Option<Stream>> {
        if !paired {
            reject(&mut stream, "Permitted only for the owner's devices").await?;
            return Ok(Some(stream));
        }
        let cfg = self.config.locked().clone();
        let resolved: Result<Vec<PathBuf>> = paths
            .iter()
            .map(|p| {
                if p.trim_matches('/').is_empty() {
                    bail!("select an item inside a share");
                }
                fsutil::resolve_share_path(&cfg, p, false)
            })
            .collect();
        let mut first = None;
        let manifest = match resolved {
            Ok(r) => {
                first = r.first().cloned();
                let gitignore = cfg.respect_gitignore && !include_ignored;
                tokio::task::spawn_blocking(move || fsutil::build_manifest(&r, gitignore)).await?
            }
            Err(e) => Err(e),
        };
        let manifest = match manifest {
            Ok(m) => m,
            Err(e) => {
                write_msg(&mut stream, &Msg::Error(format!("{e:#}"))).await?;
                return Ok(Some(stream));
            }
        };
        write_msg(&mut stream, &Msg::Accepted).await?;
        let peer = self.device_name(peer_id).unwrap_or_default();
        let t = self.new_transfer(Direction::Outgoing, &peer, label(&manifest.roots));
        *t.place.locked() = first;
        t.set_stream(&stream);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.run_transfer(&t, async move {
            let res = sync::send(&mut stream, manifest, prog).await;
            stream.finish().await;
            res
        })
        .await;
        Ok(None)
    }

    /// Returns once `peer` no longer has what `needs` asks of its Accept
    /// entry here (rules come from the account server: see
    /// `tunnel_rules_changed`).
    pub(super) async fn until_ungranted(
        &self,
        peer: &str,
        needs: fn(&remotesync_coord::caps::Gets) -> bool,
    ) {
        let mut rules = self.tunnel_rules();
        loop {
            if rules.changed().await.is_err() {
                return std::future::pending().await;
            }
            match self.config.locked().grant(peer) {
                Grant::Gets(g) if needs(&g) => {}
                _ => return,
            }
        }
    }

    pub(super) async fn serve_push(
        self: &Arc<Self>,
        mut tls: Stream,
        peer_id: String,
        relation: Option<Relation>,
        offer: PushOffer,
    ) -> Result<Option<Stream>> {
        let cfg = self.config.locked().clone();
        // Own devices send straight into a folder; collaborators offer, and
        // this device's user accepts and places it.
        let own = relation == Some(Relation::Device);
        if relation.is_none() {
            reject(
                &mut tls,
                "Not associated with this account or a collaborator",
            )
            .await?;
            return Ok(Some(tls));
        }
        let peer_name = self.peer_label(&peer_id);
        // The sender resuming an interrupted (or stalled) transfer of the
        // same items: continue it where it went.
        let previous = self.interrupted_incoming(&peer_id, &offer.items);
        let previous_dest = previous
            .as_ref()
            .and_then(|p| p.origin.locked().as_ref().map(|o| o.dest.clone()));
        let (dest, rename_roots) = if own {
            match &offer.dest {
                Some(d) => match fsutil::resolve_share_path(&cfg, d, true) {
                    Ok(p) => (p, false),
                    Err(e) => {
                        reject(&mut tls, &format!("{e:#}")).await?;
                        return Ok(Some(tls));
                    }
                },
                None => (
                    previous_dest.clone().unwrap_or(cfg.download_dir.clone()),
                    true,
                ),
            }
        } else {
            write_msg(&mut tls, &Msg::AwaitingApproval).await?;
            let answer = self
                .ask_unless_hangup(
                    &mut tls,
                    PromptKind::IncomingOffer {
                        peer_name: peer_name.clone(),
                        peer_id: peer_id.clone(),
                        items: offer.items.clone(),
                        total_files: offer.total_files,
                        total_bytes: offer.total_bytes,
                        default_dest: previous_dest.clone().unwrap_or(cfg.download_dir.clone()),
                    },
                )
                .await;
            match answer {
                Answer::Accept(Some(dir)) => (dir, true),
                Answer::Accept(None) => (
                    previous_dest.clone().unwrap_or(cfg.download_dir.clone()),
                    true,
                ),
                Answer::Reject => {
                    reject(&mut tls, "declined").await?;
                    return Ok(Some(tls));
                }
            }
        };
        // A host device's folder for received files, if they go there.
        #[cfg(target_os = "linux")]
        let place = crate::received::place().filter(|p| p.folder == dest);
        #[cfg(target_os = "linux")]
        if let Some(Err(e)) = place.as_ref().map(|p| p.check()) {
            log::warn!("{e}");
            reject(&mut tls, &e.to_string()).await?;
            return Ok(Some(tls));
        }
        // Only the user's own devices ever get to delete anything.
        let delete = own && offer.delete && !rename_roots;
        let previous = previous.filter(|_| previous_dest.as_ref() == Some(&dest));
        if let Some(p) = &previous {
            self.stop_stale(p).await;
        }
        write_msg(&mut tls, &Msg::Accepted).await?;
        let t = self.new_transfer(Direction::Incoming, &peer_name, label(&offer.items));
        *t.origin.locked() = Some(Origin {
            peer_id: peer_id.clone(),
            items: offer.items.clone(),
            dest: dest.clone(),
        });
        if let Some(p) = previous {
            // Take over its record of what was written (for Discard, and
            // the renamed top-level names) and replace its row.
            *t.journal.locked() = std::mem::take(&mut *p.journal.locked());
            self.transfers.locked().retain(|x| !Arc::ptr_eq(x, &p));
            self.log(format!("Resuming {} from {peer_name}", t.label));
        }
        t.set_stream(&tls);
        t.set(TransferState::Running);
        self.log(format!(
            "Receiving {} from {peer_name} into {}",
            t.label,
            dest.display()
        ));
        let prog = t.progress.clone();
        let journal = t.journal.clone();
        let t2 = t.clone();
        self.run_transfer(&t, async move {
            let res = sync::receive(
                &mut tls,
                ReceiveOptions {
                    dest: dest.clone(),
                    delete,
                    journal: journal.clone(),
                    rename_existing_roots: rename_roots,
                    protect_ignored: cfg.respect_gitignore && !offer.include_ignored,
                },
                prog,
            )
            .await;
            tls.finish().await;
            #[cfg(target_os = "linux")]
            if let (Ok(_), Some(place)) = (&res, place) {
                let names: Vec<String> = {
                    let journal = journal.locked();
                    let name = |i: &String| journal.roots.get(i).unwrap_or(i).clone();
                    offer.items.iter().map(name).collect()
                };
                let given = tokio::task::spawn_blocking(move || place.hand_over(&names)).await;
                if let Ok(Err(e)) = given {
                    log::warn!("handing received files over to their owner: {e:#}");
                }
            }
            // Where the first item landed (`Photos (2)` if it was renamed).
            if let Some(first) = offer.items.first() {
                let name = journal.locked().roots.get(first).cloned();
                *t2.place.locked() = Some(dest.join(name.as_deref().unwrap_or(first)));
            }
            res
        })
        .await;
        Ok(None)
    }

    /// The latest incoming transfer of `items` from `peer_id` that didn't
    /// complete: failed with something left to resume, or still marked
    /// running (its connection died without either side noticing).
    fn interrupted_incoming(&self, peer_id: &str, items: &[String]) -> Option<Arc<Transfer>> {
        self.transfers
            .locked()
            .iter()
            .rev()
            .find(|t| {
                let same = t
                    .origin
                    .locked()
                    .as_ref()
                    .is_some_and(|o| o.peer_id == peer_id && o.items == items);
                same && match t.state() {
                    TransferState::Failed(_) => !t.journal.locked().is_empty(),
                    TransferState::Done(_) => false,
                    _ => true,
                }
            })
            .cloned()
    }

    /// Cancels a transfer that's superseded by a new connection and waits
    /// for it to wind down, so the two never write the same files.
    async fn stop_stale(&self, t: &Transfer) {
        if t.is_finished() {
            return;
        }
        log::info!(
            "{}: superseded by a new connection; stopping the old one",
            t.label
        );
        t.progress.cancelled.store(true, Ordering::Relaxed);
        // `cancellable` gives up on it after 5 s.
        for _ in 0..80 {
            if t.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        log::warn!("{}: old transfer did not stop", t.label);
    }

    /// Prompts the user, but gives up as soon as the remote side hangs up
    /// (the client sends nothing while waiting, so any read completing
    /// means the connection closed).
    async fn ask_unless_hangup<S: tokio::io::AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        kind: PromptKind,
    ) -> Answer {
        let mut probe = [0u8; 1];
        tokio::select! {
            a = self.ask(kind) => a,
            _ = stream.read(&mut probe) => Answer::Reject,
        }
    }
}
