//! The running device: listener, outbound operations, pairing, prompts,
//! and transfer bookkeeping. Shared by the GUI, the headless daemon and
//! the one-shot CLI commands.
//!
//! Prompts (pair requests, incoming offers from unpaired devices, and the
//! local "do the codes match?" check) are kept in a list that whichever
//! front end is running answers: the GUI shows dialogs, the CLI asks on
//! stdin, and the daemon waits for `remotesync accept <id>`.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::chat;
use crate::config::{Config, DEFAULT_PORT, Peer, Relation};
use crate::fsutil;
use crate::identity::{self, Identity};
use crate::protocol::{
    ContactCard, DeviceCard, DirEntry, Msg, PROTOCOL_VERSION, PushOffer, Request, Summary,
    SyncState, expect_msg, read_msg, write_msg,
};
use crate::sync::{self, Progress, ReceiveOptions};
use crate::transport::{self, Stream, Transports};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LOG: usize = 200;

/// Where to connect: a known device (paired, or seen over mDNS) by ID, or
/// a raw `host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Device(String),
    Addr(String),
}

#[derive(Debug, Clone)]
pub struct Discovered {
    pub id: String,
    pub name: String,
    pub addrs: Vec<SocketAddr>,
    pub fullname: String,
}

#[derive(Debug, Clone)]
pub enum PromptKind {
    /// Another device wants to pair with us, as one of our devices or as
    /// a contact (`relation`).
    IncomingPair {
        peer_name: String,
        peer_id: String,
        code: String,
        relation: Relation,
    },
    /// We asked to pair: does the code match the other screen?
    OutgoingPair {
        peer_name: String,
        peer_id: String,
        code: String,
        relation: Relation,
    },
    /// A contact or an unpaired device offers files; the user decides
    /// where they go.
    IncomingOffer {
        peer_name: String,
        peer_id: String,
        /// A contact (identity known) rather than an unpaired device.
        contact: bool,
        code: String,
        items: Vec<String>,
        total_files: u64,
        total_bytes: u64,
        default_dest: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub enum Answer {
    /// Accept; for offers, optionally into a chosen folder.
    Accept(Option<PathBuf>),
    /// Accept a request to pair as one of our devices as a contact only.
    AcceptAsContact,
    Reject,
}

pub struct Prompt {
    pub id: u64,
    pub kind: PromptKind,
    tx: Mutex<Option<oneshot::Sender<Answer>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
}

#[derive(Debug, Clone)]
pub enum TransferState {
    Waiting(String),
    Running,
    Done(Summary),
    Failed(String),
}

pub struct Transfer {
    /// Unique within this run; how the UI refers to it.
    pub id: u64,
    pub direction: Direction,
    pub peer: String,
    pub label: String,
    pub progress: Arc<Progress>,
    pub state: Mutex<TransferState>,
    /// Which transport carried it, once connected.
    pub transport: Mutex<Option<transport::Kind>>,
    /// Follows the path while it runs (relay → direct), see `path_kind`.
    pub path: Mutex<Option<transport::PathProbe>>,
    /// Held while the transfer runs (see `power.rs`).
    activity: Mutex<Option<crate::power::Activity>>,
    /// What an incoming transfer created here, for discarding it if it's
    /// interrupted.
    pub journal: Arc<Mutex<sync::Journal>>,
    /// How to run a transfer this device started again.
    pub resume: Option<ResumeSpec>,
    /// For incoming pushes: who sent what where, so the sender resuming
    /// it continues this transfer instead of starting a new copy.
    pub origin: Mutex<Option<Origin>>,
    /// The item on this device the transfer is about, to show it in the
    /// file manager: what was received (where it landed, renamed or not),
    /// downloaded, or sent.
    pub place: Mutex<Option<PathBuf>>,
}

#[derive(Debug, Clone)]
pub struct Origin {
    pub peer_id: String,
    pub items: Vec<String>,
    pub dest: PathBuf,
}

/// Enough to re-run an interrupted transfer this device started. Files
/// already complete are skipped and partial ones continue where they
/// stopped (see `sync::partial_path`).
#[derive(Debug, Clone)]
pub enum ResumeSpec {
    Push {
        target: Target,
        sources: Vec<PathBuf>,
        dest: Option<String>,
        opts: SyncOpts,
    },
    Pull {
        peer_id: String,
        paths: Vec<String>,
        dest: PathBuf,
        opts: SyncOpts,
    },
}

/// rsync-style options for a push or pull.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncOpts {
    /// Remove files in the destination that the source doesn't have.
    pub delete: bool,
    /// Override `.gitignore` rules on both ends: send ignored files too,
    /// and let `delete` remove ignored files.
    pub include_ignored: bool,
}

impl Transfer {
    fn set_stream(&self, s: &Stream) {
        *self.transport.lock().unwrap() = Some(s.kind());
        *self.path.lock().unwrap() = Some(s.probe());
    }

    /// The path the transfer runs over now (or ran over last).
    pub fn path_kind(&self) -> Option<transport::Kind> {
        let probe = self.path.lock().unwrap().clone();
        match probe {
            Some(p) if !self.is_finished() => {
                let k = p.kind();
                *self.transport.lock().unwrap() = Some(k);
                Some(k)
            }
            _ => *self.transport.lock().unwrap(),
        }
    }

    pub fn state(&self) -> TransferState {
        self.state.lock().unwrap().clone()
    }
    pub fn is_finished(&self) -> bool {
        matches!(
            self.state(),
            TransferState::Done(_) | TransferState::Failed(_)
        )
    }
    fn set(&self, s: TransferState) {
        *self.state.lock().unwrap() = s;
    }
}

/// Requests from outside the GUI's own event loop (second instance
/// launches, context-menu "Send with RemoteSync", tray menu).
#[derive(Debug, Clone)]
pub enum UiEvent {
    Show,
    Send(Vec<PathBuf>),
    /// A chat message arrived from this device.
    Chat(String),
    /// A notification was clicked: open this conversation / Transfers.
    OpenChat(String),
    OpenTransfers,
    /// Open this URL in the browser (account sign-in).
    OpenUrl(String),
    /// A transfer ended; shown as a notification if the window isn't in
    /// front (the Transfers tab already shows it otherwise).
    TransferFinished {
        title: String,
        body: String,
    },
}

type Hook<T> = Mutex<Option<Arc<dyn Fn(T) + Send + Sync>>>;

pub struct Node {
    pub home: PathBuf,
    pub identity: Identity,
    pub config: Mutex<Config>,
    pub discovered: Mutex<BTreeMap<String, Discovered>>,
    /// When each paired device last answered a sync exchange: online even
    /// where mDNS doesn't get through.
    reachable: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    pub transfers: Mutex<Vec<Arc<Transfer>>>,
    pub prompts: Mutex<Vec<Arc<Prompt>>>,
    pub log: Mutex<VecDeque<String>>,
    pub ui_events: Mutex<Vec<UiEvent>>,
    pub listen_port: Mutex<Option<u16>>,
    pub rt: tokio::runtime::Handle,
    pub mdns: Mutex<Option<mdns_sd::ServiceDaemon>>,
    notifier: Hook<()>,
    prompt_hook: Hook<Arc<Prompt>>,
    transports: Transports,
    next_id: AtomicU64,
    pub chat: Mutex<chat::Store>,
    /// Live progress of attachment transfers, by `progress_key`.
    pub chat_progress: Mutex<std::collections::HashMap<String, Arc<Progress>>>,
    /// When failed chat messages to a device were last retried.
    chat_retry: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// The account this device is signed in to (see `account.rs`).
    pub account: Mutex<crate::account::State>,
}

impl Node {
    pub fn new(home: PathBuf, rt: tokio::runtime::Handle) -> Result<Arc<Node>> {
        let identity = Identity::load_or_create(&home)?;
        let config = Config::load(&home)?;
        Ok(Arc::new(Node {
            transports: Transports::new(identity.server_config()?, identity.client_config()?)?,
            chat: Mutex::new(chat::Store::new(&home)),
            chat_progress: Default::default(),
            chat_retry: Default::default(),
            home,
            identity,
            config: Mutex::new(config),
            discovered: Default::default(),
            reachable: Default::default(),
            transfers: Default::default(),
            prompts: Default::default(),
            log: Default::default(),
            ui_events: Default::default(),
            listen_port: Default::default(),
            rt,
            mdns: Default::default(),
            notifier: Default::default(),
            prompt_hook: Default::default(),
            next_id: AtomicU64::new(1),
            account: Default::default(),
        }))
    }

    pub fn id(&self) -> &str {
        &self.identity.id
    }

    pub fn name(&self) -> String {
        self.config.lock().unwrap().name.clone()
    }

    pub fn set_notifier(&self, f: impl Fn(()) + Send + Sync + 'static) {
        *self.notifier.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn set_prompt_hook(&self, f: impl Fn(Arc<Prompt>) + Send + Sync + 'static) {
        *self.prompt_hook.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn notify(&self) {
        let f = self.notifier.lock().unwrap().clone();
        if let Some(f) = f {
            f(());
        }
    }

    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        log::info!("{msg}");
        let mut log = self.log.lock().unwrap();
        log.push_back(msg);
        while log.len() > MAX_LOG {
            log.pop_front();
        }
        drop(log);
        self.notify();
    }

    pub fn push_ui_event(&self, ev: UiEvent) {
        self.ui_events.lock().unwrap().push(ev);
        self.notify();
    }

    /// Re-reads config.toml after another process (a CLI command) changed it.
    pub fn reload_config(&self) -> Result<()> {
        let cfg = Config::load(&self.home)?;
        *self.config.lock().unwrap() = cfg;
        // Chat history may have been written by another process too.
        {
            let mut chat = self.chat.lock().unwrap();
            let unread = std::mem::take(&mut chat.unread);
            *chat = chat::Store::new(&self.home);
            chat.unread = unread;
        }
        self.notify();
        Ok(())
    }

    pub fn save_config(&self) -> Result<()> {
        self.config.lock().unwrap().save(&self.home)
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// A display name for a device ID: paired name, else mDNS name.
    pub fn device_name(&self, id: &str) -> Option<String> {
        if let Some(p) = self.config.lock().unwrap().peer(id) {
            return Some(p.name.clone());
        }
        self.discovered
            .lock()
            .unwrap()
            .get(id)
            .map(|d| d.name.clone())
    }

    pub fn target_label(&self, t: &Target) -> String {
        match t {
            Target::Device(id) => self
                .device_name(id)
                .unwrap_or_else(|| identity::short_id(id)),
            Target::Addr(a) => a.clone(),
        }
    }

    pub fn unpair(&self, id: &str) -> Result<()> {
        let name = {
            let mut cfg = self.config.lock().unwrap();
            let name = cfg.peer(id).map(|p| p.name.clone());
            // A removed contact is remembered, so the user's other devices
            // drop it too and syncing doesn't bring it back.
            if cfg.relation(id) == Some(Relation::Contact) {
                cfg.remember_removed(id, chat::now_ms());
            }
            cfg.peers.retain(|p| p.id != id);
            cfg.set_person(id, None);
            name
        };
        self.save_config()?;
        self.log(format!(
            "Unpaired {}",
            name.unwrap_or_else(|| identity::short_id(id))
        ));
        Ok(())
    }

    // ───────────────────────────── prompts ─────────────────────────────

    /// Asks the user (via whichever front end is running) and waits for
    /// the answer, rejecting after [`PROMPT_TIMEOUT`].
    pub async fn ask(&self, kind: PromptKind) -> Answer {
        let (tx, rx) = oneshot::channel();
        let prompt = Arc::new(Prompt {
            id: self.next_id(),
            kind,
            tx: Mutex::new(Some(tx)),
        });
        self.prompts.lock().unwrap().push(prompt.clone());
        struct Remove<'a>(&'a Node, u64);
        impl Drop for Remove<'_> {
            fn drop(&mut self) {
                self.0.prompts.lock().unwrap().retain(|p| p.id != self.1);
                self.0.notify();
            }
        }
        let _guard = Remove(self, prompt.id);
        self.notify();
        let hook = self.prompt_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(prompt);
        }
        match tokio::time::timeout(PROMPT_TIMEOUT, rx).await {
            Ok(Ok(a)) => a,
            _ => Answer::Reject,
        }
    }

    pub fn answer(&self, prompt_id: u64, answer: Answer) -> bool {
        let prompt = self
            .prompts
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.id == prompt_id)
            .cloned();
        match prompt.and_then(|p| p.tx.lock().unwrap().take()) {
            Some(tx) => tx.send(answer).is_ok(),
            None => false,
        }
    }

    // ───────────────────────────── server ─────────────────────────────

    /// Binds TCP and UDP (QUIC) on the configured port (falling back to an
    /// OS-assigned port if it's taken) and serves both forever.
    pub async fn start_server(self: &Arc<Self>) -> Result<u16> {
        let port = self.config.lock().unwrap().port;
        let listener = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(l) => l,
            Err(e) => {
                log::warn!("port {port} unavailable ({e}); using an ephemeral port");
                TcpListener::bind(("0.0.0.0", 0)).await?
            }
        };
        let port = listener.local_addr()?.port();
        *self.listen_port.lock().unwrap() = Some(port);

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
                    .lock()
                    .unwrap()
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
        match self.transports.bind_server(port) {
            Ok(endpoint) => {
                let node = self.clone();
                self.rt.spawn(async move {
                    while let Some(incoming) = endpoint.accept().await {
                        // "TCP only" holds whichever side connects: turn
                        // QUIC away so the other device switches to TCP.
                        if node.config.lock().unwrap().transport == transport::Preference::Tcp {
                            incoming.refuse();
                            continue;
                        }
                        let node = node.clone();
                        tokio::spawn(async move {
                            let addr = incoming.remote_address();
                            let res = async {
                                let stream = transport::accept_quic(incoming).await?;
                                node.handle_stream(stream).await
                            };
                            if let Err(e) = res.await {
                                log::debug!("QUIC connection from {addr}: {e:#}");
                            }
                        });
                    }
                });
            }
            Err(e) => self.log(format!("QUIC unavailable on UDP {port} ({e:#}); TCP only")),
        }
        Ok(port)
    }

    pub(crate) async fn handle_stream(self: Arc<Self>, mut stream: Stream) -> Result<()> {
        let peer_id = stream.peer_id.clone();
        // Only a LAN connection's address is worth remembering for later.
        let addr = if matches!(stream.kind(), transport::Kind::Quic | transport::Kind::Tcp) {
            stream.peer_addr
        } else {
            SocketAddr::from(([0, 0, 0, 0], 0))
        };
        let req =
            match tokio::time::timeout(Duration::from_secs(30), read_msg(&mut stream)).await?? {
                Msg::Request(r) => r,
                other => bail!("expected a request, got {other:?}"),
            };
        // What the other device may do here is decided by this device's own
        // record of the pairing, never by anything the other side claims.
        let relation = self.config.lock().unwrap().relation(&peer_id);
        let own = relation == Some(Relation::Device);
        let known = relation.is_some();
        const OWNER_ONLY: &str = "only its owner's devices can browse it";

        let stream = match req {
            Request::Hello { .. } => {
                let name = self.name();
                write_msg(
                    &mut stream,
                    &Msg::Hello {
                        name,
                        version: PROTOCOL_VERSION,
                    },
                )
                .await?;
                stream
            }
            Request::Pair {
                name,
                port,
                relation,
            } => {
                let addr = SocketAddr::new(addr.ip(), port);
                self.serve_pair(stream, peer_id, name, addr, relation)
                    .await?
            }
            Request::List { path } => {
                if !own {
                    reject(&mut stream, if known { OWNER_ONLY } else { "not paired" }).await?;
                } else {
                    let listing = {
                        let cfg = self.config.lock().unwrap().clone();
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
                    reject(&mut stream, if known { OWNER_ONLY } else { "not paired" }).await?;
                } else {
                    let mut sink = tokio::io::sink();
                    let n = tokio::io::copy(&mut (&mut stream).take(bytes), &mut sink).await?;
                    if n == bytes {
                        write_msg(&mut stream, &Msg::Accepted).await?;
                    }
                }
                stream
            }
            Request::Search {
                path,
                query,
                include_hidden,
            } => {
                if !own {
                    reject(&mut stream, if known { OWNER_ONLY } else { "not paired" }).await?;
                } else {
                    let cfg = self.config.lock().unwrap().clone();
                    let roots: Result<Vec<(String, PathBuf)>> = if path.trim_matches('/').is_empty()
                    {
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
                            write_msg(&mut stream, &Msg::SearchResults { hits, truncated }).await?;
                        }
                        Err(e) => write_msg(&mut stream, &Msg::Error(format!("{e:#}"))).await?,
                    }
                }
                stream
            }
            Request::ChatText { id, ts, text } => {
                if !known {
                    reject(&mut stream, "not paired").await?;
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
            Request::ChatFile { id, ts, name, size } => {
                if !known {
                    reject(&mut stream, "not paired").await?;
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
                    reject(&mut stream, "not paired").await?;
                } else {
                    self.apply_sync(&peer_id, state);
                    self.mark_reachable(&peer_id);
                    let mine = self.sync_state_for(&peer_id);
                    write_msg(&mut stream, &Msg::Sync(mine)).await?;
                    self.chat_retry_failed(&peer_id);
                }
                stream
            }
            Request::ChatFetch { id } => {
                if !known {
                    reject(&mut stream, "not paired").await?;
                    stream
                } else {
                    return self.serve_chat_fetch(stream, peer_id, id).await;
                }
            }
            Request::ChatDecline { id } => {
                if !known {
                    reject(&mut stream, "not paired").await?;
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
    async fn run_transfer(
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
            reject(&mut stream, "not paired").await?;
            return Ok(Some(stream));
        }
        let cfg = self.config.lock().unwrap().clone();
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
        *t.place.lock().unwrap() = first;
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

    async fn serve_pair(
        self: &Arc<Self>,
        mut tls: Stream,
        peer_id: String,
        peer_name: String,
        addr: SocketAddr,
        requested: Relation,
    ) -> Result<Stream> {
        if peer_id == self.id() {
            reject(&mut tls, "can't pair a device with itself").await?;
            return Ok(tls);
        }
        let code = identity::pairing_code(self.id(), &peer_id);
        let answer = self
            .ask_unless_hangup(
                &mut tls,
                PromptKind::IncomingPair {
                    peer_name: peer_name.clone(),
                    peer_id: peer_id.clone(),
                    code,
                    relation: requested,
                },
            )
            .await;
        // Never more than was asked for; the user may grant less.
        let relation = match answer {
            Answer::Accept(_) => Some(requested),
            Answer::AcceptAsContact => Some(Relation::Contact),
            Answer::Reject => None,
        };
        write_msg(
            &mut tls,
            &Msg::PairAnswer {
                accepted: relation.is_some(),
                name: self.name(),
                relation: relation.unwrap_or(Relation::Contact),
            },
        )
        .await?;
        let Some(relation) = relation else {
            return Ok(tls);
        };
        // The initiator's user has to confirm the code too before either
        // side stores anything.
        match tokio::time::timeout(PROMPT_TIMEOUT, read_msg(&mut tls)).await {
            Ok(Ok(Msg::PairConfirm)) => {}
            _ => {
                self.log(format!(
                    "Pairing with {peer_name} was cancelled on their side"
                ));
                return Ok(tls);
            }
        }
        self.add_peer(&peer_id, &peer_name, Some(addr), relation);
        write_msg(&mut tls, &Msg::Accepted).await?;
        if relation == Relation::Contact {
            self.contacts_changed();
        }
        self.log(format!(
            "Paired with {peer_name} ({})",
            relation_label(relation)
        ));
        Ok(tls)
    }

    async fn serve_push(
        self: &Arc<Self>,
        mut tls: Stream,
        peer_id: String,
        relation: Option<Relation>,
        offer: PushOffer,
    ) -> Result<Option<Stream>> {
        let cfg = self.config.lock().unwrap().clone();
        // Own devices send straight into a folder; contacts and unpaired
        // devices offer, and this device's user accepts and places it.
        let own = relation == Some(Relation::Device);
        let peer_name = if relation.is_some() {
            self.device_name(&peer_id)
                .unwrap_or(offer.sender_name.clone())
        } else {
            offer.sender_name.clone()
        };
        // The sender resuming an interrupted (or stalled) transfer of the
        // same items: continue it where it went.
        let previous = self.interrupted_incoming(&peer_id, &offer.items);
        let previous_dest = previous
            .as_ref()
            .and_then(|p| p.origin.lock().unwrap().as_ref().map(|o| o.dest.clone()));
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
            if relation.is_none() && !cfg.accept_unpaired {
                reject(
                    &mut tls,
                    "this device doesn't accept files from unpaired devices",
                )
                .await?;
                return Ok(Some(tls));
            }
            write_msg(&mut tls, &Msg::AwaitingApproval).await?;
            let answer = self
                .ask_unless_hangup(
                    &mut tls,
                    PromptKind::IncomingOffer {
                        peer_name: peer_name.clone(),
                        peer_id: peer_id.clone(),
                        contact: relation.is_some(),
                        code: identity::pairing_code(self.id(), &peer_id),
                        items: offer.items.clone(),
                        total_files: offer.total_files,
                        total_bytes: offer.total_bytes,
                        default_dest: previous_dest.clone().unwrap_or(cfg.download_dir.clone()),
                    },
                )
                .await;
            match answer {
                Answer::Accept(Some(dir)) => (dir, true),
                Answer::Accept(None) | Answer::AcceptAsContact => (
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
        *t.origin.lock().unwrap() = Some(Origin {
            peer_id: peer_id.clone(),
            items: offer.items.clone(),
            dest: dest.clone(),
        });
        if let Some(p) = previous {
            // Take over its record of what was written (for Discard, and
            // the renamed top-level names) and replace its row.
            *t.journal.lock().unwrap() = std::mem::take(&mut *p.journal.lock().unwrap());
            self.transfers
                .lock()
                .unwrap()
                .retain(|x| !Arc::ptr_eq(x, &p));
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
                let name = journal.lock().unwrap().roots.get(first).cloned();
                *t2.place.lock().unwrap() = Some(dest.join(name.as_deref().unwrap_or(first)));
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
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|t| {
                let same = t
                    .origin
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|o| o.peer_id == peer_id && o.items == items);
                same && match t.state() {
                    TransferState::Failed(_) => !t.journal.lock().unwrap().is_empty(),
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

    fn add_peer(&self, id: &str, name: &str, addr: Option<SocketAddr>, relation: Relation) {
        {
            let mut cfg = self.config.lock().unwrap();
            // People group contacts only.
            if relation == Relation::Device {
                cfg.set_person(id, None);
            }
            match cfg.peer_mut(id) {
                Some(p) => {
                    p.name = name.to_string();
                    // Pairing again sets the relation anew (e.g. a contact
                    // that's now one of the user's devices, or vice versa).
                    p.relation = relation;
                    // The users compared the code.
                    p.verified = true;
                }
                None => cfg.peers.push(Peer {
                    id: id.to_string(),
                    name: name.to_string(),
                    relation,
                    manual_addr: None,
                    last_addrs: addr
                        .filter(|a| !a.ip().is_unspecified())
                        .into_iter()
                        .collect(),
                    updated_ms: 0,
                    ..Default::default()
                }),
            }
            cfg.touch(id);
        }
        if let Err(e) = self.save_config() {
            self.log(format!("Couldn't save config: {e:#}"));
        }
    }

    // ───────────────────────────── client ─────────────────────────────

    async fn candidates(&self, target: &Target) -> Result<Vec<SocketAddr>> {
        let mut out: Vec<SocketAddr> = Vec::new();
        let mut manual: Vec<String> = Vec::new();
        match target {
            Target::Device(id) => {
                if let Some(d) = self.discovered.lock().unwrap().get(id) {
                    out.extend(d.addrs.iter().copied());
                }
                if let Some(p) = self.config.lock().unwrap().peer(id) {
                    manual.extend(p.manual_addr.clone());
                    out.extend(p.last_addrs.iter().copied());
                }
            }
            Target::Addr(a) => manual.push(a.clone()),
        }
        for m in manual {
            match resolve_addr(&m).await {
                Ok(addrs) => out.extend(addrs),
                // Debug: the minutely sync would repeat it.
                Err(e) => log::debug!("{m}: {e:#}"),
            }
        }
        // IPv4 first: link-local IPv6 from mDNS often lacks a usable scope.
        out.sort_by_key(|a| a.is_ipv6());
        out.dedup();
        if out.is_empty() {
            // Not seen on the network and no address on record.
            bail!("{} is offline", self.target_label(target));
        }
        Ok(out)
    }

    /// Connects and authenticates, QUIC first with TCP fallback (see
    /// `transport.rs`). For a `Target::Device` the peer must present
    /// exactly that certificate fingerprint.
    ///
    /// Failures are reported as one plain sentence ("bravo is offline");
    /// the per-address, per-transport details go to the debug log.
    pub async fn connect(&self, target: &Target) -> Result<Stream> {
        let pref = self.config.lock().unwrap().transport;
        let label = self.target_label(target);
        let mut failure = ConnectFailure::Other;
        // Seen on the LAN: our own QUIC/TCP first. Otherwise, a device the
        // account server says is online: iroh first (direct or relayed),
        // then any remembered or typed-in address.
        let (lan_seen, remote_key) = match target {
            Target::Device(id) => (
                self.discovered.lock().unwrap().contains_key(id),
                self.remote_key(id).filter(|_| self.online_via_account(id)),
            ),
            Target::Addr(_) => (false, None),
        };
        let addrs = match self.candidates(target).await {
            Ok(a) => a,
            Err(e) if remote_key.is_none() => return Err(e),
            Err(_) => Vec::new(),
        };
        if !lan_seen && let Some(key) = &remote_key {
            match self.connect_remote(key).await {
                Ok(s) => return self.check_identity(target, s),
                Err(e) => {
                    log::debug!("connecting to {label} through the account: {e:#}");
                    failure = failure.max(ConnectFailure::of(&e));
                }
            }
        }
        for addr in addrs {
            match self.transports.connect(addr, pref).await {
                Ok(stream) => {
                    let stream = self.check_identity(target, stream)?;
                    log::debug!("connected to {addr} over {}", stream.kind());
                    self.remember_addr(&stream.peer_id, addr);
                    return Ok(stream);
                }
                Err(e) => {
                    log::debug!("connecting to {label} at {addr}: {e:#}");
                    failure = failure.max(ConnectFailure::of(&e));
                }
            }
        }
        if lan_seen && let Some(key) = &remote_key {
            match self.connect_remote(key).await {
                Ok(s) => return self.check_identity(target, s),
                Err(e) => {
                    log::debug!("connecting to {label} through the account: {e:#}");
                    failure = failure.max(ConnectFailure::of(&e));
                }
            }
        }
        Err(match failure {
            ConnectFailure::Refused => anyhow!("{label} is offline"),
            ConnectFailure::Timeout => anyhow!("{label} is unreachable"),
            ConnectFailure::Other => anyhow!("Couldn't connect to {label}"),
        })
    }

    /// For a `Target::Device` the peer must present exactly that
    /// certificate: a different one is refused, like a changed SSH host key.
    fn check_identity(&self, target: &Target, stream: Stream) -> Result<Stream> {
        if let Target::Device(want) = target
            && *want != stream.peer_id
        {
            bail!(
                "WARNING: {} answered with a different identity ({}) than the one paired ({}). \
                 If that device was reinstalled, unpair and pair again; otherwise someone may be \
                 impersonating it.",
                self.target_label(target),
                identity::short_id(&stream.peer_id),
                identity::short_id(want)
            );
        }
        Ok(stream)
    }

    fn remember_addr(&self, id: &str, addr: SocketAddr) {
        let changed = {
            let mut cfg = self.config.lock().unwrap();
            match cfg.peer_mut(id) {
                Some(p) if p.last_addrs.first() != Some(&addr) => {
                    p.last_addrs.retain(|a| *a != addr);
                    p.last_addrs.insert(0, addr);
                    p.last_addrs.truncate(4);
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.save_config();
        }
    }

    pub async fn hello(&self, target: &Target) -> Result<(String, String)> {
        let mut tls = self.connect(target).await?;
        let id = tls.peer_id.clone();
        write_msg(
            &mut tls,
            &Msg::Request(Request::Hello { name: self.name() }),
        )
        .await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::Hello { name, .. } => Ok((id, name)),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    /// Pairs with `target`. Both users must confirm the same code: the
    /// remote one in their incoming prompt, the local one in an
    /// `OutgoingPair` prompt raised here.
    /// Pairs with `target` as one of this user's devices or as a contact.
    /// The other side may accept a device request as a contact only; the
    /// relation both store is what they agreed.
    pub async fn pair(self: &Arc<Self>, target: &Target, relation: Relation) -> Result<String> {
        let (peer_id, peer_name) = self.hello(target).await?;
        if peer_id == self.id() {
            bail!("that's this device");
        }
        let mut tls = self.connect(target).await?;
        if tls.peer_id != peer_id {
            bail!("device identity changed between connections");
        }
        let port = self
            .listen_port
            .lock()
            .unwrap()
            .unwrap_or(self.config.lock().unwrap().port);
        write_msg(
            &mut tls,
            &Msg::Request(Request::Pair {
                name: self.name(),
                port,
                relation,
            }),
        )
        .await?;
        let code = identity::pairing_code(self.id(), &peer_id);
        let (local_ok, remote) = {
            let local = self.ask(PromptKind::OutgoingPair {
                peer_name: peer_name.clone(),
                peer_id: peer_id.clone(),
                code,
                relation,
            });
            let remote = expect_msg(&mut tls);
            tokio::pin!(local, remote);
            let mut l: Option<bool> = None;
            let mut r: Option<(bool, String, Relation)> = None;
            loop {
                tokio::select! {
                    a = &mut local, if l.is_none() => {
                        l = Some(matches!(a, Answer::Accept(_)));
                        if l == Some(false) { break; }
                    }
                    m = &mut remote, if r.is_none() => {
                        match m? {
                            Msg::PairAnswer { accepted, name, relation: agreed } => {
                                r = Some((accepted, name, agreed));
                                if !accepted { break; }
                            }
                            other => bail!("unexpected reply {other:?}"),
                        }
                    }
                }
                if l.is_some() && r.is_some() {
                    break;
                }
            }
            (l, r)
        };
        match (local_ok, remote) {
            (Some(false), _) => bail!("pairing cancelled"),
            (_, Some((false, _, _))) => bail!("{peer_name} declined pairing"),
            (Some(true), Some((true, name, agreed))) => {
                // Never more than we asked for, whatever the answer says.
                let agreed = agreed.min(relation);
                write_msg(&mut tls, &Msg::PairConfirm).await?;
                match expect_msg(&mut tls).await? {
                    Msg::Accepted => {}
                    other => bail!("unexpected reply {other:?}"),
                }
                let addr = matches!(tls.kind(), transport::Kind::Quic | transport::Kind::Tcp)
                    .then_some(tls.peer_addr);
                tls.finish().await;
                self.add_peer(&peer_id, &name, addr, agreed);
                if let Target::Addr(a) = target
                    && let Some(p) = self.config.lock().unwrap().peer_mut(&peer_id)
                {
                    p.manual_addr = Some(a.clone());
                }
                let _ = self.save_config();
                self.log(format!("Paired with {name} ({})", relation_label(agreed)));
                if agreed < relation {
                    self.log(format!(
                        "{name} accepted the pairing as a contact, not as one of your devices"
                    ));
                }
                if agreed == Relation::Contact {
                    self.contacts_changed();
                }
                Ok(name)
            }
            _ => bail!("pairing interrupted"),
        }
    }

    pub async fn list(&self, peer_id: &str, path: &str) -> Result<Vec<DirEntry>> {
        let mut tls = self.connect(&Target::Device(peer_id.to_string())).await?;
        write_msg(
            &mut tls,
            &Msg::Request(Request::List {
                path: path.to_string(),
            }),
        )
        .await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::Listing(l) => Ok(l),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    pub async fn search(
        &self,
        peer_id: &str,
        path: &str,
        query: &str,
        include_hidden: bool,
    ) -> Result<(Vec<crate::protocol::SearchHit>, bool)> {
        let mut tls = self.connect(&Target::Device(peer_id.to_string())).await?;
        let req = Request::Search {
            path: path.to_string(),
            query: query.to_string(),
            include_hidden,
        };
        write_msg(&mut tls, &Msg::Request(req)).await?;
        let reply = expect_msg(&mut tls).await;
        tls.finish().await;
        match reply? {
            Msg::SearchResults { hits, truncated } => Ok((hits, truncated)),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    fn new_transfer(&self, direction: Direction, peer: &str, label: String) -> Arc<Transfer> {
        self.new_transfer_with(direction, peer, label, None)
    }

    fn new_transfer_with(
        &self,
        direction: Direction,
        peer: &str,
        label: String,
        resume: Option<ResumeSpec>,
    ) -> Arc<Transfer> {
        let t = Arc::new(Transfer {
            id: self.next_id(),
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
        });
        self.transfers.lock().unwrap().push(t.clone());
        self.notify();
        t
    }

    fn finish(&self, t: &Transfer, res: Result<Summary>) {
        t.activity.lock().unwrap().take();
        t.progress.mark_ended();
        if res.is_ok() {
            // Complete: nothing to discard.
            *t.journal.lock().unwrap() = sync::Journal::default();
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
                    *t.transport.lock().unwrap(),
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
        *t.place.lock().unwrap() = sources.first().cloned();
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
        self.transfers
            .lock()
            .unwrap()
            .retain(|x| !Arc::ptr_eq(x, t));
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
        let n = t.journal.lock().unwrap().discard();
        if let TransferState::Failed(why) = t.state() {
            t.set(TransferState::Failed(format!(
                "{why} · received files removed"
            )));
        }
        self.log(format!("Discarded {} ({n} items removed)", t.label));
        self.notify();
        n
    }

    async fn push(
        &self,
        target: &Target,
        sources: Vec<PathBuf>,
        dest: Option<String>,
        opts: SyncOpts,
        t: &Transfer,
    ) -> Result<Summary> {
        let gitignore = self.config.lock().unwrap().respect_gitignore && !opts.include_ignored;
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
        let mut tls = self.connect(target).await?;
        let res = self
            .push_on(&mut tls, target, manifest, dest, opts, t)
            .await;
        tls.finish().await;
        res
    }

    async fn push_on(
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
        // A folder on the other side only for our own devices; a contact or
        // an unpaired device picks where files go.
        let own = self.config.lock().unwrap().is_own_device(&peer_id);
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
                // A contact, unpaired, or not one of their own devices on
                // their side: their user decides, and picks where it goes.
                Msg::AwaitingApproval => t.set(TransferState::Waiting(
                    if self.config.lock().unwrap().is_paired(&peer_id) {
                        format!("Waiting for {} to accept", self.target_label(target))
                    } else {
                        format!(
                            "Waiting for {} to accept · code {}",
                            self.target_label(target),
                            identity::pairing_code(self.id(), &peer_id)
                        )
                    },
                )),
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
        *t.place.lock().unwrap() = names.first().map(|n| local_dest.join(n));
        let journal = t.journal.clone();
        let gitignore = self.config.lock().unwrap().respect_gitignore && !opts.include_ignored;
        let delete = opts.delete;
        let node = self.clone();
        let t2 = t.clone();
        self.rt.spawn(async move {
            let fut = async {
                t2.set(TransferState::Waiting("Connecting…".into()));
                let mut tls = node.connect(&target).await?;
                *t2.transport.lock().unwrap() = Some(tls.kind());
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

    /// Resolves a device by (case-insensitive) name or ID prefix among
    /// paired and discovered devices.
    pub fn find_device(&self, query: &str) -> Option<String> {
        let name_q = query.to_lowercase();
        // IDs are matched by prefix, ignoring the dash of the short form
        // (`3FA9-1C07`); names exactly (they may contain dashes).
        let q = name_q.replace('-', "");
        let cfg = self.config.lock().unwrap();
        let disc = self.discovered.lock().unwrap();
        let candidates = cfg
            .peers
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .chain(disc.values().map(|d| (d.id.clone(), d.name.clone())));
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

/// How often every paired device is synced with (see `Node::sync_all`).
const SYNC_EVERY: Duration = Duration::from_secs(60);
/// A device that answered a sync this recently counts as online.
const REACHABLE_FOR: Duration = Duration::from_secs(150);

impl Node {
    /// Answered a sync exchange recently (online even without mDNS).
    pub fn is_reachable(&self, id: &str) -> bool {
        self.reachable
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|t| t.elapsed() < REACHABLE_FOR)
    }

    fn mark_reachable(&self, id: &str) {
        let was = self.is_reachable(id);
        self.reachable
            .lock()
            .unwrap()
            .insert(id.to_string(), std::time::Instant::now());
        if !was {
            self.notify();
        }
    }

    /// What `recipient` should learn in a sync: its own devices get this
    /// device's contact book; contacts get the user's other devices.
    fn sync_state_for(&self, recipient: &str) -> SyncState {
        let cfg = self.config.lock().unwrap().clone();
        let disc = self.discovered.lock().unwrap().clone();
        let addrs = |p: &Peer| {
            let mut a: Vec<SocketAddr> =
                disc.get(&p.id).map(|d| d.addrs.clone()).unwrap_or_default();
            for x in &p.last_addrs {
                if !a.contains(x) {
                    a.push(*x);
                }
            }
            a.truncate(6);
            a
        };
        match cfg.relation(recipient) {
            Some(Relation::Device) => SyncState {
                devices: Vec::new(),
                contacts: cfg
                    .peers
                    .iter()
                    .filter(|p| p.relation == Relation::Contact)
                    .map(|p| ContactCard {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        addrs: addrs(p),
                        manual_addr: p.manual_addr.clone(),
                        person: cfg.person_of(&p.id).map(|x| x.name.clone()),
                        updated_ms: p.updated_ms,
                    })
                    .collect(),
                removed: cfg
                    .removed_contacts
                    .iter()
                    .map(|r| (r.id.clone(), r.ms))
                    .collect(),
            },
            Some(Relation::Contact) => SyncState {
                devices: cfg
                    .peers
                    .iter()
                    .filter(|p| p.relation == Relation::Device && p.id != recipient)
                    .map(|p| DeviceCard {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        addrs: addrs(p),
                    })
                    .collect(),
                ..Default::default()
            },
            None => SyncState::default(),
        }
    }

    /// Applies what a paired device sent in a sync. From one of the user's
    /// own devices: its contact book (newest change wins, removals spread).
    /// From a contact: its owner's other devices, added as contacts under
    /// the same person. Nothing here ever adds or changes one of the
    /// user's own devices, and removed contacts stay removed.
    fn apply_sync(&self, from: &str, state: SyncState) {
        let mut cfg = self.config.lock().unwrap();
        let mut changed = false;
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let merge_addrs = |p: &mut Peer, addrs: &[SocketAddr]| {
            let mut changed = false;
            for a in addrs {
                if !p.last_addrs.contains(a) && p.last_addrs.len() < 6 {
                    p.last_addrs.push(*a);
                    changed = true;
                }
            }
            changed
        };
        match cfg.relation(from) {
            Some(Relation::Device) => {
                for card in state.contacts {
                    if card.id == self.id()
                        || cfg.relation(&card.id) == Some(Relation::Device)
                        || cfg
                            .removed_at(&card.id)
                            .is_some_and(|ms| ms >= card.updated_ms)
                    {
                        continue;
                    }
                    match cfg.peer_mut(&card.id) {
                        Some(p) => {
                            changed |= merge_addrs(p, &card.addrs);
                            if card.updated_ms > p.updated_ms {
                                p.name = card.name.clone();
                                if card.manual_addr.is_some() {
                                    p.manual_addr = card.manual_addr.clone();
                                }
                                p.updated_ms = card.updated_ms;
                                cfg.set_person(&card.id, card.person.as_deref());
                                changed = true;
                            }
                        }
                        None => {
                            cfg.peers.push(Peer {
                                id: card.id.clone(),
                                name: card.name.clone(),
                                relation: Relation::Contact,
                                manual_addr: card.manual_addr.clone(),
                                last_addrs: card.addrs.clone(),
                                updated_ms: card.updated_ms,
                                ..Default::default()
                            });
                            cfg.set_person(&card.id, card.person.as_deref());
                            added.push(card.name.clone());
                            changed = true;
                        }
                    }
                }
                for (id, ms) in state.removed {
                    if cfg.removed_at(&id).is_some_and(|m| m >= ms) {
                        continue;
                    }
                    let older = cfg
                        .peer(&id)
                        .map(|p| p.relation == Relation::Contact && p.updated_ms < ms);
                    match older {
                        Some(true) => {
                            removed.extend(cfg.peer(&id).map(|p| p.name.clone()));
                            cfg.peers.retain(|p| p.id != id);
                            cfg.set_person(&id, None);
                        }
                        // Changed here since it was removed there (or one of
                        // our own devices): keep it.
                        Some(false) => continue,
                        None => {}
                    }
                    cfg.remember_removed(&id, ms);
                    changed = true;
                }
            }
            Some(Relation::Contact) => {
                let person = cfg
                    .person_of(from)
                    .map(|p| p.name.clone())
                    .or_else(|| cfg.peer(from).map(|p| p.name.clone()))
                    .unwrap_or_default();
                for card in state.devices {
                    if card.id == self.id() || card.id == from {
                        continue;
                    }
                    if let Some(p) = cfg.peer_mut(&card.id) {
                        if p.relation == Relation::Contact {
                            changed |= merge_addrs(p, &card.addrs);
                        }
                        continue;
                    }
                    if cfg.removed_at(&card.id).is_some() {
                        continue;
                    }
                    cfg.peers.push(Peer {
                        id: card.id.clone(),
                        name: card.name.clone(),
                        relation: Relation::Contact,
                        manual_addr: None,
                        last_addrs: card.addrs.clone(),
                        updated_ms: chat::now_ms(),
                        ..Default::default()
                    });
                    // One of the contact's owner's devices: same person.
                    if cfg.person_of(from).is_none() {
                        cfg.set_person(from, Some(&person));
                        cfg.touch(from);
                    }
                    cfg.set_person(&card.id, Some(&person));
                    added.push(format!("{} ({person}'s device)", card.name));
                    changed = true;
                }
            }
            None => {}
        }
        drop(cfg);
        if changed {
            if let Err(e) = self.save_config() {
                log::warn!("saving synced contacts: {e:#}");
            }
            for name in added {
                self.log(format!("Added contact {name}"));
            }
            for name in removed {
                self.log(format!(
                    "Removed contact {name} (removed on another of your devices)"
                ));
            }
            self.notify();
        }
    }

    /// One sync exchange with a paired device (see `Request::Sync`).
    pub async fn sync_with(self: &Arc<Self>, peer: &str) -> Result<()> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
        let mine = self.sync_state_for(peer);
        write_msg(&mut s, &Msg::Request(Request::Sync(mine))).await?;
        let theirs = match expect_msg(&mut s).await? {
            Msg::Sync(state) => state,
            other => bail!("unexpected reply {other:?}"),
        };
        s.finish().await;
        self.mark_reachable(peer);
        self.apply_sync(peer, theirs);
        Ok(())
    }

    /// Syncs with every paired device at once; returns (reachable, total).
    /// Undelivered chat messages to the ones that answered are retried.
    pub async fn sync_all(self: &Arc<Self>) -> (usize, usize) {
        let peers: Vec<String> = self
            .config
            .lock()
            .unwrap()
            .peers
            .iter()
            .map(|p| p.id.clone())
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for peer in peers.clone() {
            let node = self.clone();
            set.spawn(async move {
                let res = node.sync_with(&peer).await;
                if let Err(e) = &res {
                    log::debug!("sync with {}: {e:#}", identity::short_id(&peer));
                } else {
                    node.chat_retry_failed(&peer);
                }
                res.is_ok()
            });
        }
        let mut ok = 0;
        while let Some(r) = set.join_next().await {
            if matches!(r, Ok(true)) {
                ok += 1;
            }
        }
        (ok, peers.len())
    }

    /// The contact book changed here: tell the user's other devices now
    /// rather than at the next round.
    pub fn contacts_changed(self: &Arc<Self>) {
        // Only the app/daemon (which listens, and keeps running): a one-shot
        // CLI command exits before it would finish; the running instance
        // reloads the config and syncs on its own.
        if self.listen_port.lock().unwrap().is_none() {
            return;
        }
        let own: Vec<String> = self
            .config
            .lock()
            .unwrap()
            .peers
            .iter()
            .filter(|p| p.relation == Relation::Device)
            .map(|p| p.id.clone())
            .collect();
        for peer in own {
            let node = self.clone();
            self.rt.spawn(async move {
                if let Err(e) = node.sync_with(&peer).await {
                    log::debug!("sync with {}: {e:#}", identity::short_id(&peer));
                }
            });
        }
    }
}

pub fn relation_label(r: Relation) -> &'static str {
    match r {
        Relation::Device => "your device",
        Relation::Contact => "contact",
    }
}

/// The most telling reason a connection attempt failed, across all of a
/// device's addresses. Ordered: a refusal anywhere means the machine is up
/// but RemoteSync isn't listening, the clearest thing to tell the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ConnectFailure {
    Other,
    Timeout,
    Refused,
}

impl ConnectFailure {
    fn of(e: &anyhow::Error) -> ConnectFailure {
        use std::io::ErrorKind::*;
        let mut timeout = false;
        for cause in e.chain() {
            if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    ConnectionRefused => return ConnectFailure::Refused,
                    TimedOut | HostUnreachable | NetworkUnreachable => timeout = true,
                    _ => {}
                }
            }
        }
        if timeout || format!("{e:#}").contains("timed out") {
            ConnectFailure::Timeout
        } else {
            ConnectFailure::Other
        }
    }
}

/// Runs `fut` until it finishes or the transfer's Cancel button is hit.
/// Operations watch the cancel flag themselves (to tell the peer and close
/// cleanly); this only drops `fut` if it doesn't wind down promptly.
async fn cancellable<T>(
    prog: &Progress,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::pin!(fut);
    let watch = async {
        while !prog.cancelled.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    };
    tokio::select! {
        r = &mut fut => return r,
        _ = watch => {}
    }
    match tokio::time::timeout(Duration::from_secs(5), &mut fut).await {
        Ok(r) => r,
        Err(_) => Err(sync::Abort::Local.into()),
    }
}

/// A user-facing description of why a transfer stopped. Raw transport
/// errors ("peer closed connection without sending TLS close_notify")
/// mean nothing to users; they all amount to "the connection dropped".
pub fn describe_failure(e: &anyhow::Error, peer: &str) -> String {
    for cause in e.chain() {
        if let Some(abort) = cause.downcast_ref::<sync::Abort>() {
            return match abort {
                sync::Abort::Local => "Cancelled".into(),
                sync::Abort::Remote => format!("Cancelled by {peer}"),
            };
        }
    }
    for cause in e.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            match io.kind() {
                UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected => {
                    return format!("Connection to {peer} lost");
                }
                TimedOut => return format!("Connection to {peer} timed out"),
                ConnectionRefused => return format!("{peer} refused the connection"),
                _ => {}
            }
        }
        if cause.downcast_ref::<quinn::ConnectionError>().is_some()
            || cause.downcast_ref::<quinn::ReadError>().is_some()
            || cause.downcast_ref::<quinn::WriteError>().is_some()
        {
            return format!("Connection to {peer} lost");
        }
    }
    let text = format!("{e:#}");
    let lower = text.to_lowercase();
    if lower.contains("close_notify") || lower.contains("connection lost") || lower.contains("eof")
    {
        return format!("Connection to {peer} lost");
    }
    if lower.contains("timed out") {
        return format!("Connection to {peer} timed out");
    }
    // Protocol-level rejections arrive as "rejected: <reason>".
    match text.strip_prefix("rejected: ") {
        Some("declined") => format!("Declined by {peer}"),
        Some(reason) => format!("Declined by {peer}: {reason}"),
        None => text,
    }
}

fn label(items: &[String]) -> String {
    match items {
        [] => "nothing".into(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} + {} more", rest.len()),
    }
}

async fn reject<S: tokio::io::AsyncWrite + Unpin>(s: &mut S, why: &str) -> Result<()> {
    write_msg(s, &Msg::Rejected(why.to_string())).await
}

/// Parses `host`, `host:port`, `ip`, `ip:port` or `[v6]:port`.
pub async fn resolve_addr(s: &str) -> Result<Vec<SocketAddr>> {
    let s = s.trim();
    if let Ok(sa) = s.parse::<SocketAddr>() {
        return Ok(vec![sa]);
    }
    if let Ok(ip) = s.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, DEFAULT_PORT)]);
    }
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (
            h,
            p.parse::<u16>()
                .with_context(|| format!("bad port in {s:?}"))?,
        ),
        _ => (s, DEFAULT_PORT),
    };
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("resolving {host}"))?
        .collect();
    if addrs.is_empty() {
        bail!("{host} has no addresses");
    }
    Ok(addrs)
}

// ───────────────────────────── chat ─────────────────────────────

impl Node {
    fn receive_chat(
        &self,
        peer: &str,
        id: String,
        ts: i64,
        body: chat::Body,
        path: Option<PathBuf>,
        status: chat::Status,
    ) {
        {
            let mut store = self.chat.lock().unwrap();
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
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_chat_file(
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
        let existing = self.chat.lock().unwrap().get(&peer_id, &id);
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
        let dir = self.chat.lock().unwrap().media_dir(&peer_id);
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(fsutil::unique_child(&dir, &safe));
        write_msg(&mut stream, &Msg::Accepted).await?;

        let peer = self.device_name(&peer_id).unwrap_or_default();
        let t = self.new_transfer(Direction::Incoming, &peer, safe.clone());
        *t.place.lock().unwrap() = Some(target.clone());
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
    async fn serve_chat_fetch(
        self: Arc<Self>,
        mut stream: Stream,
        peer_id: String,
        id: String,
    ) -> Result<()> {
        let msg = self.chat.lock().unwrap().get(&peer_id, &id);
        let offer = msg.and_then(|m| match (&m.body, &m.path) {
            (chat::Body::File { name, .. }, Some(path))
                if m.outgoing && m.status == chat::Status::Awaiting =>
            {
                Some((name.clone(), path.clone()))
            }
            _ => None,
        });
        let Some((name, path)) = offer else {
            write_msg(
                &mut stream,
                &Msg::Error("that file isn't offered any more".into()),
            )
            .await?;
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
        *t.place.lock().unwrap() = Some(path.clone());
        t.set_stream(&stream);
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .lock()
            .unwrap()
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
            .lock()
            .unwrap()
            .remove(&progress_key(&peer_id, &id));
        // Not delivered: still on offer, they can accept again.
        let status = if res.is_ok() {
            chat::Status::Sent
        } else {
            chat::Status::Awaiting
        };
        self.set_chat_status(&peer_id, &id, status);
        let summary = res.map(|_| single_file_summary(size));
        self.finish(&t, summary);
        Ok(())
    }

    fn set_chat_status(&self, peer: &str, id: &str, status: chat::Status) {
        if let Err(e) = self.chat.lock().unwrap().set_status(peer, id, status) {
            log::warn!("chat: {e:#}");
        }
        self.notify();
    }

    /// The contact turned down an attachment this device offered.
    fn chat_offer_declined(&self, peer: &str, id: &str) {
        let awaiting = self
            .chat
            .lock()
            .unwrap()
            .get(peer, id)
            .is_some_and(|m| m.outgoing && m.status == chat::Status::Awaiting);
        if awaiting {
            self.set_chat_status(peer, id, chat::Status::Declined);
        }
    }

    /// Downloads an attachment a contact offered (status `Offered`).
    /// Returns once it's here, or fails, leaving it on offer.
    pub async fn chat_accept(self: &Arc<Self>, peer: &str, id: &str) -> Result<()> {
        let msg = self.chat.lock().unwrap().get(peer, id);
        let Some((name, size)) = msg.and_then(|m| match m.body {
            chat::Body::File { name, size, .. }
                if !m.outgoing && m.status == chat::Status::Offered =>
            {
                Some((name, size))
            }
            _ => None,
        }) else {
            bail!("that file isn't waiting to be accepted");
        };
        self.set_chat_status(peer, id, chat::Status::Receiving);
        let res = self.fetch_offered(peer, id, &name, size).await;
        match &res {
            Ok(target) => {
                let target = target.clone();
                let _ = self.chat.lock().unwrap().update(peer, id, |m| {
                    m.status = chat::Status::Received;
                    m.path = Some(target);
                });
                self.notify();
            }
            Err(_) => self.set_chat_status(peer, id, chat::Status::Offered),
        }
        self.chat_progress
            .lock()
            .unwrap()
            .remove(&progress_key(peer, id));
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
        let dir = self.chat.lock().unwrap().media_dir(peer);
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(fsutil::unique_child(&dir, name));
        let who = self.device_name(peer).unwrap_or_default();
        let t = self.new_transfer(Direction::Incoming, &who, name.to_string());
        *t.place.lock().unwrap() = Some(target.clone());
        *t.transport.lock().unwrap() = Some(s.kind());
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .lock()
            .unwrap()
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
            .lock()
            .unwrap()
            .get(peer, id)
            .is_some_and(|m| !m.outgoing && m.status == chat::Status::Offered);
        if !offered {
            bail!("that file isn't waiting to be accepted");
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
            log::info!("couldn't tell the sender about the declined file: {e:#}");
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
            };
            for peer in peers {
                self.chat_queue(peer, msg.clone());
            }
        }
        skipped
    }

    fn chat_queue(self: &Arc<Self>, peer: &str, msg: chat::Message) {
        if let Err(e) = self.chat.lock().unwrap().add(peer, msg.clone()) {
            log::warn!("chat: {e:#}");
        }
        self.notify();
        self.spawn_deliver(peer.to_string(), msg);
    }

    pub fn chat_retry(self: &Arc<Self>, peer: &str, id: &str) {
        let msg = {
            let mut store = self.chat.lock().unwrap();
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

    /// Retries undelivered messages to `peer`, at most every 30 seconds
    /// (called when the device shows up on the network).
    pub fn chat_retry_failed(self: &Arc<Self>, peer: &str) {
        let failed = self.chat.lock().unwrap().failed(peer);
        if failed.is_empty() {
            return;
        }
        {
            let mut last = self.chat_retry.lock().unwrap();
            if last
                .get(peer)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(25))
            {
                return;
            }
            last.insert(peer.to_string(), std::time::Instant::now());
        }
        for m in failed {
            self.chat_retry(peer, &m.id);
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
            let _ = node.chat.lock().unwrap().set_status(&peer, &msg.id, status);
            node.chat_progress
                .lock()
                .unwrap()
                .remove(&progress_key(&peer, &msg.id));
            node.notify();
        });
    }

    /// Delivers one message; returns its new status (`Sent`, or `Awaiting`
    /// for an attachment the receiver has to accept first).
    async fn deliver(self: &Arc<Self>, peer: &str, msg: &chat::Message) -> Result<chat::Status> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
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
                        Msg::Accepted => Ok(chat::Status::Sent),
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
            Msg::Done => return Ok(chat::Status::Sent), // they already have it
            // A contact: their user accepts it first, then fetches it.
            Msg::Pending => return Ok(chat::Status::Awaiting),
            Msg::Accepted => {}
            other => bail!("unexpected reply {other:?}"),
        }
        let peer_name = self.device_name(peer).unwrap_or_default();
        let t = self.new_transfer(Direction::Outgoing, &peer_name, name.to_string());
        *t.place.lock().unwrap() = Some(path.clone());
        *t.transport.lock().unwrap() = Some(s.kind());
        t.set(TransferState::Running);
        let prog = t.progress.clone();
        self.chat_progress
            .lock()
            .unwrap()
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
        res.map(|_| chat::Status::Sent)
    }
}

/// Only ever a bare file name, kept inside this device's media folder.
fn safe_attachment_name(name: &str) -> String {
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
async fn send_blob(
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
async fn receive_blob(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_failures_are_classified() {
        let refused =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .context("QUIC: QUIC handshake timed out; TCP");
        assert_eq!(ConnectFailure::of(&refused), ConnectFailure::Refused);
        let timeout =
            anyhow!("TCP connect timed out").context("QUIC: QUIC handshake timed out; TCP");
        assert_eq!(ConnectFailure::of(&timeout), ConnectFailure::Timeout);
        assert_eq!(
            ConnectFailure::of(&anyhow!("tls alert")),
            ConnectFailure::Other
        );
        // One refusal among several addresses wins: the machine is up.
        assert_eq!(
            ConnectFailure::Timeout.max(ConnectFailure::Refused),
            ConnectFailure::Refused
        );
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    fn node() -> (tempfile::TempDir, tokio::runtime::Runtime, Arc<Node>) {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let node = Node::new(dir.path().to_path_buf(), rt.handle().clone()).unwrap();
        (dir, rt, node)
    }

    /// The desktop app signs in from its main thread, which isn't in a
    /// runtime (this used to panic: "there is no reactor running").
    #[test]
    fn sign_in_from_a_thread_outside_the_runtime() {
        let (_dir, _rt, node) = node();
        node.sign_in("https://127.0.0.1:9").unwrap();
        node.sign_out();
    }

    fn peer(id: &str, relation: Relation, ms: i64) -> Peer {
        Peer {
            id: id.into(),
            name: id.into(),
            relation,
            manual_addr: None,
            last_addrs: Vec::new(),
            updated_ms: ms,
            ..Default::default()
        }
    }

    fn card(id: &str, person: Option<&str>, ms: i64) -> ContactCard {
        ContactCard {
            id: id.into(),
            name: id.into(),
            addrs: Vec::new(),
            manual_addr: None,
            person: person.map(Into::into),
            updated_ms: ms,
        }
    }

    #[test]
    fn contact_book_from_own_device() {
        let (_d, _rt, n) = node();
        {
            let mut cfg = n.config.lock().unwrap();
            cfg.peers.push(peer("laptop", Relation::Device, 0));
            cfg.peers.push(peer("mine2", Relation::Device, 0));
            cfg.peers.push(peer("kept", Relation::Contact, 500));
        }
        n.apply_sync(
            "laptop",
            SyncState {
                contacts: vec![
                    card("maya", Some("Maya"), 100),
                    card("mine2", None, 999), // one of ours: never touched
                    card("kept", Some("Old"), 400), // older than ours
                ],
                ..Default::default()
            },
        );
        {
            let cfg = n.config.lock().unwrap();
            assert_eq!(cfg.relation("maya"), Some(Relation::Contact));
            assert_eq!(cfg.person_of("maya").unwrap().name, "Maya");
            assert_eq!(cfg.relation("mine2"), Some(Relation::Device));
            assert!(cfg.person_of("kept").is_none(), "older change ignored");
        }
        // A newer change wins; removals spread, unless changed here since.
        n.apply_sync(
            "laptop",
            SyncState {
                contacts: vec![card("kept", Some("Kim"), 600)],
                removed: vec![("maya".into(), 200), ("kept".into(), 550)],
                ..Default::default()
            },
        );
        let cfg = n.config.lock().unwrap();
        assert!(cfg.peer("maya").is_none(), "removed");
        assert_eq!(cfg.removed_at("maya"), Some(200));
        assert_eq!(cfg.person_of("kept").unwrap().name, "Kim");
        drop(cfg);
        // The removal stays: an older card can't bring it back.
        n.apply_sync(
            "laptop",
            SyncState {
                contacts: vec![card("maya", None, 150)],
                ..Default::default()
            },
        );
        assert!(n.config.lock().unwrap().peer("maya").is_none());
    }

    #[test]
    fn contacts_introduce_their_devices() {
        let (_d, _rt, n) = node();
        {
            let mut cfg = n.config.lock().unwrap();
            cfg.peers.push(peer("maya-laptop", Relation::Contact, 1));
            cfg.peers.push(peer("mine", Relation::Device, 1));
            cfg.remember_removed("old-phone", 5);
        }
        let dev = |id: &str| DeviceCard {
            id: id.into(),
            name: id.into(),
            addrs: Vec::new(),
        };
        n.apply_sync(
            "maya-laptop",
            SyncState {
                devices: vec![
                    dev("maya-phone"),
                    dev("old-phone"),
                    dev("mine"),
                    dev(n.id()),
                ],
                ..Default::default()
            },
        );
        let cfg = n.config.lock().unwrap();
        assert_eq!(cfg.relation("maya-phone"), Some(Relation::Contact));
        assert_eq!(
            cfg.person_of("maya-phone").unwrap().devices,
            ["maya-laptop", "maya-phone"],
            "grouped with the device that introduced it"
        );
        assert!(
            cfg.peer("old-phone").is_none(),
            "removed contacts stay removed"
        );
        assert_eq!(
            cfg.relation("mine"),
            Some(Relation::Device),
            "own devices untouched"
        );
        assert!(cfg.peer(n.id()).is_none());
        drop(cfg);
        // Only paired devices are listened to.
        n.apply_sync(
            "stranger",
            SyncState {
                devices: vec![dev("x")],
                ..Default::default()
            },
        );
        assert!(n.config.lock().unwrap().peer("x").is_none());
    }
}
