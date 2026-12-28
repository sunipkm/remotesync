//! Serving other devices: the listeners, and each incoming stream.

mod files;
mod speed;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::net::TcpListener;

use super::*;
use crate::config::{Grant, Relation};
use crate::protocol::{Msg, PROTOCOL, Request, Summary, SyncState, write_msg};
use crate::transport::Stream;
use crate::{Locked, chat, transport};
use speed::{echo, fill, take_probe};

impl Node {
    /// Binds TCP on the configured port (falling back to an OS-assigned port
    /// if it's taken) and the iroh endpoint, whose local path takes the same
    /// port over UDP, and serves both forever.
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

        // Chat history that another RemoteSync still had as this one started
        // (the version before, closing) is shown once it is free.
        let node = self.clone();
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if node.chat.locked().open_again() {
                    log::info!("chat history: open");
                    node.notify();
                }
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

        // The iroh endpoint, its local path on the same port number over UDP.
        if let Err(e) = self.bind_endpoint().await {
            self.log(format!("iroh endpoint unavailable ({e:#}); TCP only"));
        }
        Ok(port)
    }

    /// Ends every connection to other devices, telling them (QUIC close),
    /// so they see this process gone at once rather than after the idle
    /// timeout, and connect again to whatever comes next: a daemon that
    /// starts again for a desktop session is found in seconds. For a
    /// process about to end; waits briefly for the closes to go out.
    pub fn close_connections(&self) {
        let remote = self.endpoint.locked().take();
        if let Some(r) = remote {
            self.rt.spawn(async move { r.close().await });
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    pub(crate) async fn handle_stream(self: Arc<Self>, mut stream: Stream) -> Result<()> {
        let peer_id = stream.peer_id.clone();
        // Only a LAN connection's address is worth remembering for later.
        let first = tokio::time::timeout(
            Duration::from_secs(30),
            crate::protocol::read_request(&mut stream),
        )
        .await??;
        let mut req = match first {
            Some(Msg::Request(r)) => {
                // What this device sends back goes in the request's class.
                crate::protocol::classify(&mut stream, &r);
                r
            }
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
            Grant::Gets(_) => Some(Relation::Device),
            _ => self.config.locked().relation(&peer_id),
        };
        let caps_refuse = self.caps_refusal(&grant, &peer_id, &req);
        if let Some(why) = caps_refuse {
            reject(&mut stream, why).await?;
            stream.finish().await;
            return Ok(());
        }
        // Files from someone else's device (a collaborator Accept takes
        // in) land in the download folder, never mirrored with delete.
        if matches!(grant, Grant::Gets(_))
            && !self.config.locked().is_sponsors(&peer_id)
            && let Request::Push(offer) = &mut req
        {
            offer.dest = None;
            offer.delete = false;
        }
        let role_refuses = self.role_refusal(&peer_id, &req, relation);
        if let Some(why) = role_refuses {
            reject(&mut stream, &why.to_string()).await?;
            stream.finish().await;
            return Ok(());
        }
        // A transfer into or out of a device with capabilities ends when
        // the caller's entry no longer allows it (see `until_ungranted`).
        let needs: Option<fn(&remotesync_coord::caps::Gets) -> bool> = match (&grant, &req) {
            (Grant::Usual, _) => None,
            (_, Request::Push(_)) => Some(|g| g.receive),
            (_, Request::Pull { .. }) => Some(|g| g.browse && g.send),
            _ => None,
        };
        let node = self.clone();
        let watched_peer = peer_id.clone();
        let work = self.serve_request(stream, req, peer_id, relation);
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

    /// Why the device's capabilities here refuse `req`, if they do.
    fn caps_refusal(&self, grant: &Grant, peer_id: &str, req: &Request) -> Option<&'static str> {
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
        let managed = self.config.locked().is_managed(peer_id);
        match grant {
            // A device without capabilities: a managed device (an
            // instrument) may push files here, never chat or browse.
            Grant::Usual if managed && (chat || browsing) => Some("Not allowed"),
            Grant::Usual => None,
            // Services decide for themselves (SSH is apart from Accept;
            // the sponsor renames).
            _ if matches!(req, Request::Service { .. }) => None,
            Grant::Refused => Some("Not allowed"),
            Grant::Gets(g) => match req {
                _ if chat => Some("No chat on this device"),
                Request::List { .. } | Request::Search { .. } if !g.browse => {
                    Some("Not allowed: browsing")
                }
                Request::Pull { .. } if !(g.browse && g.send) => Some("Not allowed: browsing"),
                Request::Push(_) if !g.receive => Some("Not allowed: receiving files"),
                _ => None,
            },
        }
    }

    /// Why the roles of the two devices refuse `req`, if they do.
    fn role_refusal(
        &self,
        peer_id: &str,
        req: &Request,
        relation: Option<Relation>,
    ) -> Option<anyhow::Error> {
        let own = relation == Some(Relation::Device);
        let known = relation.is_some();
        let cfg = self.config.locked();
        match req {
            Request::List { .. } | Request::Search { .. } | Request::Pull { .. } if own => {
                cfg.may_send_to(peer_id).err()
            }
            Request::ChatFetch { .. } if known => cfg.may_send_to(peer_id).err(),
            Request::Push(_) | Request::ChatFile { .. } if known => {
                cfg.may_take_from(peer_id).err()
            }
            _ => None,
        }
    }

    /// Answers `req`, from the device `peer_id`, as far as its relation to
    /// this one allows.
    async fn serve_request(
        self: Arc<Self>,
        mut stream: Stream,
        req: Request,
        peer_id: String,
        relation: Option<Relation>,
    ) -> Result<()> {
        let own = relation == Some(Relation::Device);
        let known = relation.is_some();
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
                    self.send_listing(&mut stream, &path).await?;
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
                    take_probe(&mut stream, bytes).await?;
                }
                stream
            }
            Request::Echo => {
                if !own {
                    reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                } else {
                    echo(&mut stream).await?;
                }
                stream
            }
            Request::Fill { bytes } => {
                if !own {
                    reject(&mut stream, if known { OWNER_ONLY } else { UNKNOWN }).await?;
                } else {
                    fill(&mut stream, bytes).await?;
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
                    self.send_search(&mut stream, &path, query, include_hidden)
                        .await?;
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
                    write_msg(&mut stream, &Msg::ChatPage(crate::protocol::pack(&page)?)).await?;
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
        Ok(())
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
}

/// What a device may ask only of its account's other devices.
const OWNER_ONLY: &str = "Only the owner's devices have access";
const UNKNOWN: &str = "Not associated with this account or a collaborator";
