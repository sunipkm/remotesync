//! Pushes and pulls: started, resumed, finished.

use crate::Locked;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::chat;
use crate::fsutil;
use crate::protocol::{Msg, PushOffer, Request, Summary, write_msg};
use crate::sync::{self, Progress, ReceiveOptions};
use crate::transport::{self, Stream};

use super::*;

impl Transfer {
    pub(super) fn set_stream(&self, s: &Stream) {
        *self.transport.locked() = Some(s.kind());
        *self.path.locked() = Some(s.probe());
        self.set_peer(s);
    }

    pub(super) fn set_peer(&self, s: &Stream) {
        *self.peer_id.locked() = Some(s.peer_id.clone());
    }

    /// The path the transfer runs over now (or ran over last).
    pub fn path_kind(&self) -> Option<transport::Kind> {
        let probe = self.path.locked().clone();
        match probe {
            Some(p) if !self.is_finished() => {
                let k = p.kind();
                *self.transport.locked() = Some(k);
                Some(k)
            }
            _ => *self.transport.locked(),
        }
    }

    pub fn state(&self) -> TransferState {
        self.state.locked().clone()
    }
    pub fn is_finished(&self) -> bool {
        matches!(
            self.state(),
            TransferState::Done(_) | TransferState::Failed(_)
        )
    }
    pub(super) fn set(&self, s: TransferState) {
        *self.state.locked() = s;
    }
}

impl Node {
    pub(super) fn new_transfer(
        &self,
        direction: Direction,
        peer: &str,
        label: String,
    ) -> Arc<Transfer> {
        self.new_transfer_with(direction, peer, label, None)
    }

    pub(super) fn new_transfer_with(
        &self,
        direction: Direction,
        peer: &str,
        label: String,
        resume: Option<ResumeSpec>,
    ) -> Arc<Transfer> {
        let t = Arc::new(Transfer {
            id: self.next_id(),
            started_ms: chat::now_ms(),
            direction,
            peer: peer.to_string(),
            label,
            progress: Arc::new(Progress::default()),
            state: Mutex::new(TransferState::Waiting("Preparing…".into())),
            transport: Mutex::new(None),
            path: Mutex::new(None),
            activity: Mutex::new(Some(crate::power::Activity::begin("Transferring files"))),
            journal: Default::default(),
            resume,
            origin: Mutex::new(None),
            place: Mutex::new(None),
            peer_id: Mutex::new(None),
        });
        self.transfers.locked().push(t.clone());
        self.notify();
        t
    }

    pub(super) fn finish(&self, t: &Transfer, res: Result<Summary>) {
        t.activity.locked().take();
        t.progress.mark_ended();
        let hook = self.transfer_hook.locked().clone();
        if let Some(hook) = hook {
            hook(TransferEnded {
                id: t.id,
                direction: t.direction,
                peer_id: t.peer_id.locked().clone(),
                peer: t.peer.clone(),
                label: t.label.clone(),
                started_ms: t.started_ms,
                ended_ms: chat::now_ms(),
                received: t.journal.locked().received.clone(),
                outcome: match &res {
                    Ok(s) => Ok(s.clone()),
                    Err(e) => Err(describe_failure(e, &t.peer)),
                },
            });
        }
        if res.is_ok() {
            // Complete: nothing to discard.
            *t.journal.locked() = sync::Journal::default();
        }
        match res {
            Ok(s) => {
                let verb = match t.direction {
                    Direction::Outgoing => "Sent",
                    Direction::Incoming => "Received",
                };
                let mut msg = format!(
                    "{verb} {} ({} of {} files updated, {} on the wire",
                    t.label,
                    s.files_transferred,
                    s.files_total,
                    fsutil::human_bytes(s.bytes_sent)
                );
                if s.deleted > 0 {
                    msg += &format!(", {} deleted", s.deleted);
                }
                if s.files_failed > 0 {
                    msg += &format!(", {} FAILED", s.files_failed);
                }
                msg += ")";
                self.log(msg);
                let title = match t.direction {
                    Direction::Outgoing => format!("Sent {}", t.label),
                    Direction::Incoming => format!("Received {}", t.label),
                };
                let mut body = format!(
                    "{} {} · {}",
                    match t.direction {
                        Direction::Outgoing => "to",
                        Direction::Incoming => "from",
                    },
                    t.peer,
                    fsutil::human_bytes(s.bytes_logical)
                );
                if s.files_failed > 0 {
                    body += &format!(" · {} failed", s.files_failed);
                }
                t.set(TransferState::Done(s));
                self.push_ui_event(UiEvent::TransferFinished { title, body });
            }
            Err(e) => {
                // The full cause chain: the UI shows only a summary.
                log::warn!(
                    "transfer of {} with {} failed (via {:?}, cancel flag {}): {e:#}",
                    t.label,
                    t.peer,
                    *t.transport.locked(),
                    t.progress.is_cancelled()
                );
                let msg = describe_failure(&e, &t.peer);
                self.log(format!("{}: {msg}", t.label));
                t.set(TransferState::Failed(msg.clone()));
                // The user cancelled it themselves: no need to tell them.
                if !t.progress.is_cancelled() {
                    self.push_ui_event(UiEvent::TransferFinished {
                        title: format!("{} stopped", t.label),
                        body: msg,
                    });
                }
            }
        }
        self.notify();
    }

    /// Sends local `sources` to `target`. `dest` is a remote directory
    /// (paired targets only); `None` lets the receiver choose. Returns
    /// immediately; follow progress through the returned handle.
    pub fn start_push(
        self: &Arc<Self>,
        target: Target,
        sources: Vec<PathBuf>,
        dest: Option<String>,
        opts: SyncOpts,
    ) -> Arc<Transfer> {
        let label = label(
            &sources
                .iter()
                .map(|s| {
                    s.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>(),
        );
        let spec = ResumeSpec::Push {
            target: target.clone(),
            sources: sources.clone(),
            dest: dest.clone(),
            opts,
        };
        let t = self.new_transfer_with(
            Direction::Outgoing,
            &self.target_label(&target),
            label,
            Some(spec),
        );
        *t.place.locked() = sources.first().cloned();
        let node = self.clone();
        let t2 = t.clone();
        self.rt.spawn(async move {
            node.run_transfer(&t2, node.push(&target, sources, dest, opts, &t2))
                .await;
        });
        t
    }

    /// Re-runs an interrupted transfer this device started, replacing its
    /// row. Completed files are skipped; partial ones continue.
    pub fn resume_transfer(self: &Arc<Self>, t: &Arc<Transfer>) -> Option<Arc<Transfer>> {
        let spec = t.resume.clone()?;
        self.transfers.locked().retain(|x| !Arc::ptr_eq(x, t));
        Some(match spec {
            ResumeSpec::Push {
                target,
                sources,
                dest,
                opts,
            } => self.start_push(target, sources, dest, opts),
            ResumeSpec::Pull {
                peer_id,
                paths,
                dest,
                opts,
            } => self.start_pull(peer_id, paths, dest, opts),
        })
    }

    /// Deletes what an interrupted incoming transfer created here (new
    /// files and folders, partial files). Returns how many were removed.
    pub fn discard_transfer(&self, t: &Transfer) -> usize {
        let n = t.journal.locked().discard();
        if let TransferState::Failed(why) = t.state() {
            t.set(TransferState::Failed(format!(
                "{why} · received files removed"
            )));
        }
        self.log(format!("Discarded {} ({n} items removed)", t.label));
        self.notify();
        n
    }

    pub(super) async fn push(
        self: &Arc<Self>,
        target: &Target,
        sources: Vec<PathBuf>,
        dest: Option<String>,
        opts: SyncOpts,
        t: &Transfer,
    ) -> Result<Summary> {
        let gitignore = self.config.locked().respect_gitignore && !opts.include_ignored;
        let manifest =
            tokio::task::spawn_blocking(move || fsutil::build_manifest(&sources, gitignore))
                .await??;
        if !manifest.skipped.is_empty() {
            self.log(format!(
                "Skipping {} symlinks/special files (e.g. {})",
                manifest.skipped.len(),
                manifest.skipped[0]
            ));
        }
        t.set(TransferState::Waiting("Connecting…".into()));
        if let Target::Person(person) = target {
            return self.push_to_person(person, manifest, opts, t).await;
        }
        let mut tls = self.connect(target).await?;
        let res = self
            .push_on(&mut tls, target, manifest, dest, opts, t)
            .await;
        tls.finish().await;
        res
    }

    /// Offers files to all of a person's devices at once. The first to
    /// accept receives them; the other offers are withdrawn (their
    /// connections close, which takes the prompt off those screens).
    pub(super) async fn push_to_person(
        self: &Arc<Self>,
        person: &str,
        manifest: fsutil::Manifest,
        opts: SyncOpts,
        t: &Transfer,
    ) -> Result<Summary> {
        let who = self.person_label(person);
        let devices: Vec<String> = {
            let cfg = self.config.locked();
            let all = cfg
                .people
                .iter()
                .find(|p| p.id == person)
                .map(|p| p.devices.clone())
                .unwrap_or_default();
            if all.is_empty() {
                bail!("{who} has no devices");
            }
            // Only those that take files in (and only if this one sends).
            let mut why = None;
            let able: Vec<String> = all
                .into_iter()
                .filter(|d| match cfg.may_send_to(d) {
                    Ok(()) => true,
                    Err(e) => {
                        why = Some(e);
                        false
                    }
                })
                .collect();
            match (able.is_empty(), why) {
                (true, Some(e)) => return Err(e),
                _ => able,
            }
        };
        let offer = PushOffer {
            sender_name: self.name(),
            dest: None,
            items: manifest.roots.clone(),
            total_files: manifest.total_files(),
            total_bytes: manifest.total_bytes(),
            delete: false,
            include_ignored: opts.include_ignored,
        };
        enum Outcome {
            Offline,
            Declined,
        }
        let mut set = tokio::task::JoinSet::new();
        let asking = Arc::new(AtomicU64::new(0));
        for d in devices {
            let node = self.clone();
            let offer = offer.clone();
            let asking = asking.clone();
            let progress = t.progress.clone();
            set.spawn(async move {
                let target = Target::Device(d.clone());
                let mut s = node.connect(&target).await.map_err(|_| Outcome::Offline)?;
                write_msg(&mut s, &Msg::Request(Request::Push(offer)))
                    .await
                    .map_err(|_| Outcome::Offline)?;
                loop {
                    match sync::recv(&mut s, &progress).await {
                        Ok(Msg::Accepted) => return Ok((s, d)),
                        Ok(Msg::AwaitingApproval) => {
                            asking.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(Msg::Rejected(_)) => return Err(Outcome::Declined),
                        _ => return Err(Outcome::Offline),
                    }
                }
            });
        }
        let mut declined = false;
        let mut winner = None;
        loop {
            let n = asking.load(Ordering::Relaxed);
            t.set(TransferState::Waiting(if n > 0 {
                format!("Waiting for {who} to accept")
            } else {
                format!("Reaching {who}…")
            }));
            let next = tokio::select! {
                r = set.join_next() => r,
                // Refresh the waiting text as devices start asking.
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            };
            match next {
                Some(Ok(Ok(w))) => {
                    winner = Some(w);
                    break;
                }
                Some(Ok(Err(Outcome::Declined))) => declined = true,
                Some(_) => {}
                None => break,
            }
        }
        // Withdraw the offer everywhere else.
        set.abort_all();
        let Some((mut s, device)) = winner else {
            if declined {
                bail!("rejected: declined");
            }
            bail!("{who} is offline");
        };
        let name = self.device_name(&device).unwrap_or_default();
        self.log(format!("{name} ({who}) accepted {}", t.label));
        t.set_stream(&s);
        t.set(TransferState::Running);
        let res = sync::send(&mut s, manifest, t.progress.clone()).await;
        s.finish().await;
        res
    }

    pub(super) async fn push_on(
        &self,
        tls: &mut Stream,
        target: &Target,
        manifest: fsutil::Manifest,
        dest: Option<String>,
        opts: SyncOpts,
        t: &Transfer,
    ) -> Result<Summary> {
        let peer_id = tls.peer_id.clone();
        t.set_stream(tls);
        self.config.locked().may_send_to(&peer_id)?;
        // A folder on the other side only for our own devices; a
        // collaborator picks where files go.
        let own = self.config.locked().is_own_device(&peer_id);
        t.set(TransferState::Waiting("Waiting for the receiver…".into()));
        let offer = PushOffer {
            sender_name: self.name(),
            dest: if own { dest } else { None },
            items: manifest.roots.clone(),
            total_files: manifest.total_files(),
            total_bytes: manifest.total_bytes(),
            delete: opts.delete,
            include_ignored: opts.include_ignored,
        };
        write_msg(tls, &Msg::Request(Request::Push(offer))).await?;
        loop {
            match sync::recv(tls, &t.progress).await? {
                Msg::Accepted => break,
                // A collaborator: their user decides, and picks where it goes.
                Msg::AwaitingApproval => t.set(TransferState::Waiting(format!(
                    "Waiting for {} to accept",
                    self.target_label(target)
                ))),
                other => bail!("unexpected reply {other:?}"),
            }
        }
        t.set(TransferState::Running);
        sync::send(tls, manifest, t.progress.clone()).await
    }

    /// Fetches remote `paths` from a paired device into `local_dest`.
    pub fn start_pull(
        self: &Arc<Self>,
        peer_id: String,
        paths: Vec<String>,
        local_dest: PathBuf,
        opts: SyncOpts,
    ) -> Arc<Transfer> {
        let names: Vec<String> = paths
            .iter()
            .map(|p| {
                p.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(p)
                    .to_string()
            })
            .collect();
        let spec = ResumeSpec::Pull {
            peer_id: peer_id.clone(),
            paths: paths.clone(),
            dest: local_dest.clone(),
            opts,
        };
        let target = Target::Device(peer_id);
        let t = self.new_transfer_with(
            Direction::Incoming,
            &self.target_label(&target),
            label(&names),
            Some(spec),
        );
        *t.place.locked() = names.first().map(|n| local_dest.join(n));
        let journal = t.journal.clone();
        let gitignore = self.config.locked().respect_gitignore && !opts.include_ignored;
        let delete = opts.delete;
        let node = self.clone();
        let t2 = t.clone();
        self.rt.spawn(async move {
            let fut = async {
                t2.set(TransferState::Waiting("Connecting…".into()));
                let mut tls = node.connect(&target).await?;
                *t2.transport.locked() = Some(tls.kind());
                t2.set_peer(&tls);
                node.config.locked().may_take_from(&tls.peer_id)?;
                let res = async {
                    let req = Request::Pull {
                        paths,
                        delete,
                        include_ignored: opts.include_ignored,
                    };
                    write_msg(&mut tls, &Msg::Request(req)).await?;
                    match sync::recv(&mut tls, &t2.progress).await? {
                        Msg::Accepted => {}
                        other => bail!("unexpected reply {other:?}"),
                    }
                    t2.set(TransferState::Running);
                    sync::receive(
                        &mut tls,
                        ReceiveOptions {
                            dest: local_dest,
                            delete,
                            journal,
                            rename_existing_roots: false,
                            protect_ignored: gitignore,
                        },
                        t2.progress.clone(),
                    )
                    .await
                }
                .await;
                tls.finish().await;
                res
            };
            node.run_transfer(&t2, fut).await;
        });
        t
    }

    /// A person by "@login" (or plain login), or "me" for this account.
    /// Returns the account ID.
    pub fn find_person(&self, query: &str) -> Option<String> {
        let cfg = self.config.locked();
        if query.eq_ignore_ascii_case("me") {
            return cfg.account.as_ref()?.id.map(|id| id.to_string());
        }
        let login = query.trim_start_matches('@');
        cfg.people
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(login))
            .map(|p| p.id.clone())
    }

    /// Resolves a known device by (case-insensitive) name or ID prefix.
    pub fn find_device(&self, query: &str) -> Option<String> {
        let name_q = query.to_lowercase();
        // IDs are matched by prefix, ignoring the dash of the short form
        // (`3FA9-1C07`); names exactly (they may contain dashes).
        let q = name_q.replace('-', "");
        let cfg = self.config.locked();
        let candidates = cfg.peers.iter().map(|p| (p.id.clone(), p.name.clone()));
        let mut found = None;
        for (id, name) in candidates {
            if name.to_lowercase() == name_q || (q.len() >= 4 && id.starts_with(&q)) {
                found = Some(id);
                break;
            }
        }
        found
    }
}
