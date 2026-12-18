//! Serving other devices: the listeners, and each incoming stream.

use crate::Locked;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

use crate::chat;
use crate::config::Relation;
use crate::fsutil;
use crate::protocol::{Msg, PROTOCOL, PushOffer, Request, Summary, SyncState, write_msg};
use crate::sync::{self, ReceiveOptions};
use crate::transport::{self, Stream};

use super::*;

impl Node {
    /// Binds TCP and UDP (QUIC) on the configured port (falling back to an
    /// OS-assigned port if it's taken) and serves both forever.
    pub async fn start_server(self: &Arc<Self>) -> Result<u16> {
        let port = self.config.locked().port;
        let listener = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(l) => l,
            Err(e) => {
                log::warn!("port {port} unavailable ({e}); using an ephemeral port");
                TcpListener::bind(("0.0.0.0", 0)).await?
            }
        };
        let port = listener.local_addr()?.port();
        *self.listen_port.locked() = Some(port);

        let acceptor = self.transports.tls_acceptor();
        let node = self.clone();
        self.rt.spawn(async move {
            loop {
                let (tcp, addr) = match listener.accept().await {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("accept: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                let node = node.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let res = async {
                        let stream = transport::accept_tcp(&acceptor, tcp, addr).await?;
                        node.handle_stream(stream).await
                    };
                    if let Err(e) = res.await {
                        log::debug!("TCP connection from {addr}: {e:#}");
                    }
                });
            }
        });

        // Sync with every paired device about once a minute: finds devices
        // mDNS can't (other networks, mDNS blocked), keeps contact books in
        // step across the user's devices, and introduces devices to
        // contacts. See `sync_all`.
        let node = self.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            loop {
                node.sync_all().await;
                tokio::time::sleep(SYNC_EVERY).await;
            }
        });

        // Undelivered chat messages are retried when a device shows up on
        // mDNS, but a device that crashed or slept never withdrew its
        // announcement, so "showing up" isn't guaranteed: sweep regularly.
        let node = self.clone();
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let peers: Vec<String> = node
                    .config
                    .locked()
                    .peers
                    .iter()
                    .map(|p| p.id.clone())
                    .collect();
                for peer in peers {
                    node.chat_retry_failed(&peer);
                }
            }
        });

        // QUIC on the same port number, over UDP.
        if let Err(e) = self.serve_quic(port) {
            self.log(format!("QUIC unavailable on UDP {port} ({e:#}); TCP only"));
        }
        Ok(port)
    }

    /// Opens the QUIC server on `port` and takes its connections.
    fn serve_quic(self: &Arc<Self>, port: u16) -> Result<()> {
        let endpoint = self.transports.bind_server(port)?;
        let node = self.clone();
        self.rt.spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                // "TCP only" holds whichever side connects: turn
                // QUIC away so the other device switches to TCP.
                if node.config.locked().transport == transport::Preference::Tcp {
                    incoming.refuse();
                    continue;
                }
                let node = node.clone();
                tokio::spawn(async move {
                    let addr = incoming.remote_address();
                    let first = match transport::accept_quic(incoming).await {
                        Ok(s) => s,
                        Err(e) => return log::debug!("QUIC connection from {addr}: {e:#}"),
                    };
                    // The other device keeps the connection for its next
                    // operations: each a stream, served as it comes.
                    let conn = first.quic_connection();
                    let serve = |stream: transport::Stream| {
                        let node = node.clone();
                        tokio::spawn(async move {
                            if let Err(e) = node.handle_stream(stream).await {
                                log::debug!("QUIC stream from {addr}: {e:#}");
                            }
                        });
                    };
                    serve(first);
                    if let Some(conn) = conn {
                        loop {
                            match transport::next_quic_stream(&conn).await {
                                Ok(stream) => serve(stream),
                                // One stream gone wrong: the next ones still come.
                                Err(e) if conn.close_reason().is_none() => {
                                    log::debug!("QUIC stream from {addr}: {e:#}");
                                }
                                Err(_) => break,
                            }
                        }
                    }
                });
            }
        });
        Ok(())
    }

    /// Closes the QUIC server and opens a fresh one on the same port (in
    /// the background, as soon as the port is free): after the system
    /// slept, a Mac's stopped answering new connections.
    /// Ends every connection to other devices, telling them (QUIC close),
    /// so they see this process gone at once rather than after the idle
    /// timeout, and connect again to whatever comes next: a daemon that
    /// starts again for a desktop session is found in seconds. For a
    /// process about to end; waits briefly for the closes to go out.
    pub fn close_connections(&self) {
        self.drop_punched();
        let _ = self.transports.close_server();
        let remote = self.account.locked().remote();
        if let Some(r) = remote {
            self.rt.spawn(async move { r.close().await });
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    pub(crate) fn reopen_quic(self: &Arc<Self>) {
        let Some(port) = self.transports.close_server() else {
            return;
        };
        let node = self.clone();
        self.rt.spawn(async move {
            let mut last = None;
            for _ in 0..50 {
                match node.serve_quic(port) {
                    Ok(()) => return log::info!("QUIC: opened again on UDP {port}"),
                    Err(e) => last = Some(e),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if let Some(e) = last {
                node.log(format!("QUIC unavailable on UDP {port} ({e:#}); TCP only"));
            }
        });
    }

    pub(crate) async fn handle_stream(self: Arc<Self>, mut stream: Stream) -> Result<()> {
        let peer_id = stream.peer_id.clone();
        self.paths.locked().insert(peer_id.clone(), stream.probe());
        // Only a LAN connection's address is worth remembering for later.
        let first = tokio::time::timeout(
            Duration::from_secs(30),
            crate::protocol::read_request(&mut stream),
        )
        .await??;
        let mut req = match first {
            Some(Msg::Request(r)) => r,
            Some(other) => bail!("expected a request, got {other:?}"),
            // A newer device's request: say what this one speaks.
            None => {
                write_msg(
                    &mut stream,
                    &Msg::Unsupported {
                        version: PROTOCOL.current,
                    },
                )
                .await?;
                stream.finish().await;
                return Ok(());
            }
        };
        // What the other device may do here is decided by this device's own
        // record of it (from the account server), never by anything the
        // other side claims.
        // A managed device with capabilities (docs/CAPABILITIES.md):
        // Accept decides who may reach it, and with what. Whoever it takes
        // in is served as one of its own devices, within their part (no
        // one is at it to answer an offer).
        let grant = self.config.locked().grant(&peer_id);
        let relation = match &grant {
            crate::config::Grant::Gets(_) => Some(Relation::Device),
            _ => self.config.locked().relation(&peer_id),
        };
        let own = relation == Some(Relation::Device);
        let known = relation.is_some();
        let chat = matches!(
            req,
            Request::ChatText { .. }
                | Request::ChatRead { .. }
                | Request::ChatFile { .. }
                | Request::ChatFetch { .. }
                | Request::ChatDecline { .. }
                | Request::ChatCopy { .. }
                | Request::ChatCatchUp { .. }
                | Request::ChatDeleted { .. }
                | Request::ChatMedia { .. }
        );
        let browsing = matches!(
            req,
            Request::List { .. } | Request::Search { .. } | Request::Pull { .. }
        );
        let managed = self.config.locked().is_managed(&peer_id);
        let caps_refuse = match &grant {
            // A device without capabilities: a managed device (an
            // instrument) may push files here, never chat or browse.
            crate::config::Grant::Usual if managed && (chat || browsing) => Some("Not allowed"),
            crate::config::Grant::Usual => None,
            // Services decide for themselves (SSH is apart from Accept;
            // the sponsor renames).
            _ if matches!(req, Request::Service { .. }) => None,
            crate::config::Grant::Refused => Some("Not allowed"),
            crate::config::Grant::Gets(g) => match &req {
                _ if chat => Some("No chat on this device"),
                Request::List { .. } | Request::Search { .. } if !g.browse => {
                    Some("Not allowed: browsing")
                }
                Request::Pull { .. } if !(g.browse && g.send) => Some("Not allowed: browsing"),
                Request::Push(_) if !g.receive => Some("Not allowed: receiving files"),
                _ => None,
            },
        };
        if let Some(why) = caps_refuse {
            reject(&mut stream, why).await?;
            stream.finish().await;
            return Ok(());
        }
        // Files from someone else's device (a collaborator Accept takes
        // in) land in the download folder, never mirrored with delete.
        if matches!(grant, crate::config::Grant::Gets(_))
            && !self.config.locked().is_sponsors(&peer_id)
            && let Request::Push(offer) = &mut req
        {
            offer.dest = None;
            offer.delete = false;
        }
        let role_refuses = {
            let cfg = self.config.locked();
            match &req {
                Request::List { .. } | Request::Search { .. } | Request::Pull { .. } if own => {
                    cfg.may_send_to(&peer_id).err()
                }
                Request::ChatFetch { .. } if known => cfg.may_send_to(&peer_id).err(),
                Request::Push(_) | Request::ChatFile { .. } if known => {
                    cfg.may_take_from(&peer_id).err()
                }
                _ => None,
            }
        };
        if let Some(why) = role_refuses {
            reject(&mut stream, &why.to_string()).await?;
            stream.finish().await;
            return Ok(());
        }
        const OWNER_ONLY: &str = "Only the owner's devices have access";
        const UNKNOWN: &str = "Not associated with this account or a collaborator";

        // A transfer into or out of a device with capabilities ends when
        // the caller's entry no longer allows it (see `until_ungranted`).
        let needs: Option<fn(&remotesync_coord::caps::Gets) -> bool> = match (&grant, &req) {
            (crate::config::Grant::Usual, _) => None,
            (_, Request::Push(_)) => Some(|g| g.receive),
            (_, Request::Pull { .. }) => Some(|g| g.browse && g.send),
            _ => None,
        };
        let node = self.clone();
        let watched_peer = peer_id.clone();
        let work = async move {
            let stream = match req {
                Request::Hello { .. } => {
                    let name = self.name();
                    write_msg(
                        &mut stream,
                        &Msg::Hello {
                            name,
                            version: PROTOCOL.current,
                        },
                    )
                    .await?;
                    stream
                }
                Request::List { path } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        let listing = {
                            let cfg = self.config.locked().clone();
                            if path.trim_matches('/').is_empty() {
                                Ok(fsutil::list_shares(&cfg))
                            } else {
                                fsutil::resolve_share_path(&cfg, &path, false)
                                    .and_then(|p| fsutil::list_dir(&p))
                            }
                        };
                        match listing {
                            Ok(l) => write_msg(&mut stream, &Msg::Listing(l)).await?,
                            Err(e) => write_msg(&mut stream, &Msg::Error(format!("{e:#}"))).await?,
                        }
                    }
                    stream
                }
                Request::Pull {
                    paths,
                    delete: _,
                    include_ignored,
                } => {
                    match self
                        .serve_pull(stream, &peer_id, own, paths, include_ignored)
                        .await?
                    {
                        Some(s) => s,
                        None => return Ok(()),
                    }
                }
                Request::Push(offer) => {
                    match self.serve_push(stream, peer_id, relation, offer).await? {
                        Some(s) => s,
                        None => return Ok(()),
                    }
                }
                Request::Probe { bytes } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        let mut sink = tokio::io::sink();
                        let n = tokio::io::copy(&mut (&mut stream).take(bytes), &mut sink).await?;
                        if n == bytes {
                            write_msg(&mut stream, &Msg::Accepted).await?;
                        }
                    }
                    stream
                }
                Request::Echo => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        use tokio::io::AsyncWriteExt;
                        write_msg(&mut stream, &Msg::Accepted).await?;
                        let mut ping = [0u8; 8];
                        while stream.read_exact(&mut ping).await.is_ok() {
                            stream.write_all(&ping).await?;
                            stream.flush().await?;
                        }
                    }
                    stream
                }
                Request::Fill { bytes } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        use tokio::io::AsyncWriteExt;
                        write_msg(&mut stream, &Msg::Accepted).await?;
                        let chunk = vec![0xA5u8; 256 << 10];
                        let mut left = bytes;
                        while left > 0 {
                            let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                            stream.write_all(&chunk[..n]).await?;
                            left -= n as u64;
                        }
                        stream.flush().await?;
                    }
                    stream
                }
                Request::Search {
                    path,
                    query,
                    include_hidden,
                } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        let cfg = self.config.locked().clone();
                        let roots: Result<Vec<(String, PathBuf)>> =
                            if path.trim_matches('/').is_empty() {
                                Ok(cfg
                                    .shares
                                    .iter()
                                    .map(|s| (s.name.clone(), s.path.clone()))
                                    .collect())
                            } else {
                                fsutil::resolve_share_path(&cfg, &path, false)
                                    .map(|p| vec![(path.trim_matches('/').to_string(), p)])
                            };
                        match roots {
                            Ok(roots) => {
                                let (hits, truncated) = tokio::task::spawn_blocking(move || {
                                    fsutil::search(&roots, &query, include_hidden)
                                })
                                .await?;
                                write_msg(&mut stream, &Msg::SearchResults { hits, truncated })
                                    .await?;
                            }
                            Err(e) => write_msg(&mut stream, &Msg::Error(format!("{e:#}"))).await?,
                        }
                    }
                    stream
                }
                Request::ChatText { id, ts, text } => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                    } else {
                        self.receive_chat(
                            &peer_id,
                            id,
                            ts,
                            chat::Body::Text(text),
                            None,
                            chat::Status::Received,
                        );
                        write_msg(&mut stream, &Msg::Accepted).await?;
                    }
                    stream
                }
                Request::ChatRead { ids } => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                    } else {
                        self.chat_read_by_peer(&peer_id, &ids);
                        write_msg(&mut stream, &Msg::Accepted).await?;
                    }
                    stream
                }
                Request::ChatFile { id, ts, name, size } => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                        stream
                    } else {
                        let contact = relation == Some(Relation::Contact);
                        return self
                            .serve_chat_file(stream, peer_id, id, ts, name, size, contact)
                            .await;
                    }
                }
                Request::Sync(state) => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                    } else {
                        let _ = state;
                        self.mark_reachable(&peer_id);
                        write_msg(&mut stream, &Msg::Sync(SyncState::default())).await?;
                        self.chat_retry_failed(&peer_id);
                    }
                    stream
                }
                Request::ChatFetch { id } => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                        stream
                    } else {
                        return self.serve_chat_fetch(stream, peer_id, id).await;
                    }
                }
                Request::ChatCopy { peer, msg, media } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                        stream
                    } else {
                        return self.serve_chat_copy(stream, peer, msg, media).await;
                    }
                }
                Request::ChatCatchUp { since, after } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        let page = self.chat_page(since, after);
                        write_msg(&mut stream, &Msg::ChatPage(crate::protocol::pack(&page)?))
                            .await?;
                    }
                    stream
                }
                Request::ChatDeleted { deletions } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                    } else {
                        self.chat_apply_deletions(&peer_id, deletions);
                        write_msg(&mut stream, &Msg::Accepted).await?;
                    }
                    stream
                }
                Request::Service { name } => return self.serve_service(stream, name).await,
                Request::ChatMedia { peer, id } => {
                    if !own {
                        reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                        stream
                    } else {
                        return self.serve_chat_media(stream, peer, id).await;
                    }
                }
                Request::ChatDecline { id } => {
                    if !known {
                        reject(&mut stream, UNKNOWN).await?;
                    } else {
                        self.chat_offer_declined(&peer_id, &id);
                        write_msg(&mut stream, &Msg::Accepted).await?;
                    }
                    stream
                }
            };
            stream.finish().await;
            Ok::<(), anyhow::Error>(())
        };
        match needs {
            Some(needs) => tokio::select! {
                r = work => r,
                _ = node.until_ungranted(&watched_peer, needs) => {
                    log::info!("transfer with {} ended: no longer allowed", crate::identity::short_id(&watched_peer));
                    Ok(())
                }
            },
            None => work.await,
        }
    }

    /// Runs a transfer to completion (or cancellation) and records the
    /// outcome. `fut` is responsible for closing its stream.
    pub(super) async fn run_transfer(
        &self,
        t: &Transfer,
        fut: impl std::future::Future<Output = Result<Summary>>,
    ) {
        let res = cancellable(&t.progress, fut).await;
        self.finish(t, res);
    }

    /// Returns the stream if it still needs closing, `None` once a
    /// transfer has consumed and closed it.
    async fn serve_pull(
        self: &Arc<Self>,
        mut stream: Stream,
        peer_id: &str,
        paired: bool,
        paths: Vec<String>,
        include_ignored: bool,
    ) -> Result<Option<Stream>> {
        if !paired {
            reject(&mut stream, "Only the owner's devices can do this").await?;
            return Ok(Some(stream));
        }
        let cfg = self.config.locked().clone();
        let resolved: Result<Vec<PathBuf>> = paths
            .iter()
            .map(|p| {
                if p.trim_matches('/').is_empty() {
                    bail!("pick something inside a share");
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
    async fn until_ungranted(&self, peer: &str, needs: fn(&remotesync_coord::caps::Gets) -> bool) {
        let mut rules = self.tunnel_rules();
        loop {
            if rules.changed().await.is_err() {
                return std::future::pending().await;
            }
            match self.config.locked().grant(peer) {
                crate::config::Grant::Gets(g) if needs(&g) => {}
                _ => return,
            }
        }
    }

    async fn serve_push(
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
        log::warn!("{}: old transfer didn't stop", t.label);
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
