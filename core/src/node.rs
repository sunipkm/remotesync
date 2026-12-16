//! The running device: listener, outbound operations, prompts, and
//! transfer bookkeeping. Shared by the GUI, the headless daemon and the
//! one-shot CLI commands.
//!
//! Which devices it knows, and how far it trusts them, comes from the
//! account server (`account.rs`): the account's own devices, and
//! collaborators'. Prompts (file offers from collaborators) are kept in a
//! list that whichever front end is running answers: the GUI shows
//! dialogs, the CLI asks on stdin, and the daemon waits for
//! `remotesync accept <id>`.

use crate::Locked;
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
use crate::config::{Config, Relation};
use crate::fsutil;
use crate::identity::{self, Identity};
use crate::protocol::{
    DirEntry, Msg, PROTOCOL, PushOffer, Request, Summary, SyncState, expect_msg, write_msg,
};
use crate::sync::{self, Progress, ReceiveOptions};
use crate::transport::{self, Stream, Transports};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LOG: usize = 200;

/// Where to send: a known device by ID, or a person (account ID): every
/// online device of theirs is offered it, and the first to accept takes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Device(String),
    Person(String),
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
    /// A collaborator offers files; the user decides where they go. The
    /// same offer may be shown on all of this account's devices: the first
    /// to accept takes it, and the sender withdraws it from the others.
    IncomingOffer {
        peer_name: String,
        peer_id: String,
        items: Vec<String>,
        total_files: u64,
        total_bytes: u64,
        default_dest: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub enum Answer {
    /// Accept, optionally into a chosen folder.
    Accept(Option<PathBuf>),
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
    /// When it started (ms since 1970).
    pub started_ms: i64,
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
    /// The other device's ID, once connected.
    pub peer_id: Mutex<Option<String>>,
}

/// What a program embedding this engine learns when a transfer ends (see
/// [`Node::set_transfer_hook`]): enough to index what arrived.
#[derive(Debug, Clone)]
pub struct TransferEnded {
    pub id: u64,
    pub direction: Direction,
    /// The other device's ID (its certificate fingerprint), if it connected.
    pub peer_id: Option<String>,
    /// The other device's name, as shown.
    pub peer: String,
    pub label: String,
    /// When it started and ended (ms since 1970, this device's clock).
    pub started_ms: i64,
    pub ended_ms: i64,
    /// Every file written here, new or replaced, complete, in the order
    /// they arrived (incoming transfers). Also after a failure: what
    /// arrived before it stays, unless the user discards the transfer.
    pub received: Vec<PathBuf>,
    /// The totals, or why it failed.
    pub outcome: std::result::Result<Summary, String>,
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
        *self.transport.locked() = Some(s.kind());
        *self.path.locked() = Some(s.probe());
        self.set_peer(s);
    }

    fn set_peer(&self, s: &Stream) {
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
    fn set(&self, s: TransferState) {
        *self.state.locked() = s;
    }
}

/// Requests from outside the GUI's own event loop (second instance
/// launches, context-menu "Send with RemoteSync", tray menu). A daemon
/// hands them to its front ends (see `api::events`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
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
    /// Another device signed in to this account (its key, its name): the
    /// user may remove it if it isn't theirs.
    NewDevice {
        key: String,
        name: String,
    },
    /// A device signed in with a GitHub code or token and waits for
    /// approval (its key, its name).
    DeviceWaiting {
        key: String,
        name: String,
    },
    /// Someone (by GitHub login) asked to collaborate.
    CollaboratorRequest(String),
    /// A transfer ended; shown as a notification if the window isn't in
    /// front (the Transfers tab already shows it otherwise).
    TransferFinished {
        title: String,
        body: String,
    },
    /// The user's service started while this app runs RemoteSync itself:
    /// restart as the service's window.
    HandOver,
}

type Hook<T> = Mutex<Option<Arc<dyn Fn(T) + Send + Sync>>>;

pub struct Node {
    /// This node itself, for work spawned from `&self` methods.
    pub(crate) me: std::sync::Weak<Node>,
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
    transfer_hook: Hook<TransferEnded>,
    /// Services a host program registered (see `service.rs`), by name.
    pub(crate) services: Mutex<std::collections::HashMap<String, crate::service::Service>>,
    pub(crate) transports: Transports,
    next_id: AtomicU64,
    pub chat: Mutex<chat::Store>,
    /// Live progress of attachment transfers, by `progress_key`.
    pub chat_progress: Mutex<std::collections::HashMap<String, Arc<Progress>>>,
    /// When failed chat messages to a device were last retried.
    chat_retry: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// The account this device is signed in to (see `account.rs`).
    pub account: Mutex<crate::account::State>,
    /// When chat history was last caught up from each of the account's
    /// other devices (ms), see `catch_up_chat`.
    /// When the chat retention limit was last applied.
    chat_swept: Mutex<Option<std::time::Instant>>,
    /// When each device's connection was last tested (see `conntest.rs`).
    pub(crate) conn_tests: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// Keyboard and mouse sharing (see `kvm/`).
    #[cfg(feature = "desktop")]
    pub(crate) kvm: crate::kvm::State,
    pub(crate) tunnel: crate::tunnel::State,
    /// A terminal-only device (`remotesync-cli`), not the app: it says so
    /// to the account server (see `tunnel.rs` for what follows).
    pub cli: std::sync::atomic::AtomicBool,
    /// Asleep (see `sleep/`); shared with the account client, which says
    /// so again if it reconnects during a dark wake.
    pub(crate) asleep: Arc<std::sync::atomic::AtomicBool>,
    /// Away (see `away.rs`); shared with the account client, which says so
    /// again as it reconnects.
    pub(crate) away: Arc<std::sync::atomic::AtomicBool>,
    /// The path of the last connection with each device, either way
    /// (followed live while it's open): how it's reached, for its status.
    paths: Mutex<std::collections::HashMap<String, remotesync_net::transport::PathProbe>>,
    /// Direct paths of our own (see `punched.rs`).
    pub(crate) punched: crate::punched::State,
}

impl Node {
    pub fn new(home: PathBuf, rt: tokio::runtime::Handle) -> Result<Arc<Node>> {
        let identity = Identity::load_or_create(&home)?;
        let config = Config::load(&home)?;
        let alpns = crate::protocol::alpns();
        let transports = Transports::new(
            identity.server_config(&alpns)?,
            identity.client_config(&alpns)?,
        )?;
        Ok(Arc::new_cyclic(|me| Node {
            me: me.clone(),
            chat_swept: Mutex::new(None),
            #[cfg(feature = "desktop")]
            kvm: Default::default(),
            tunnel: Default::default(),
            punched: Default::default(),
            asleep: Default::default(),
            away: Default::default(),
            paths: Default::default(),
            cli: std::sync::atomic::AtomicBool::new(crate::cli::is_terminal_build()),
            conn_tests: Default::default(),
            transports,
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
            transfer_hook: Default::default(),
            services: Default::default(),
            next_id: AtomicU64::new(1),
            account: Default::default(),
        }))
    }

    pub fn id(&self) -> &str {
        &self.identity.id
    }

    pub fn name(&self) -> String {
        self.config.locked().name.clone()
    }

    pub fn set_notifier(&self, f: impl Fn(()) + Send + Sync + 'static) {
        *self.notifier.locked() = Some(Arc::new(f));
    }

    pub fn set_prompt_hook(&self, f: impl Fn(Arc<Prompt>) + Send + Sync + 'static) {
        *self.prompt_hook.locked() = Some(Arc::new(f));
    }

    /// Called as each transfer ends, done or failed, for a program
    /// embedding this engine (e.g. to index what arrived). Runs on the
    /// transfer's task: hand long work off.
    pub fn set_transfer_hook(&self, f: impl Fn(TransferEnded) + Send + Sync + 'static) {
        *self.transfer_hook.locked() = Some(Arc::new(f));
    }

    pub fn notify(&self) {
        let f = self.notifier.locked().clone();
        if let Some(f) = f {
            f(());
        }
    }

    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        log::info!("{msg}");
        let mut log = self.log.locked();
        log.push_back(msg);
        while log.len() > MAX_LOG {
            log.pop_front();
        }
        drop(log);
        self.notify();
    }

    pub fn push_ui_event(&self, ev: UiEvent) {
        self.ui_events.locked().push(ev);
        self.notify();
    }

    /// Re-reads config.toml after another process (a CLI command) changed it.
    pub fn reload_config(&self) -> Result<()> {
        let cfg = Config::load(&self.home)?;
        *self.config.locked() = cfg;
        // Chat history may have been written by another process too.
        {
            let mut chat = self.chat.locked();
            let unread = std::mem::take(&mut chat.unread);
            *chat = chat::Store::new(&self.home);
            chat.unread = unread;
        }
        self.notify();
        Ok(())
    }

    pub fn save_config(&self) -> Result<()> {
        self.config.locked().save(&self.home)
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// "@bob" for a person (account ID), or "your devices" for this account.
    pub fn person_label(&self, id: &str) -> String {
        let cfg = self.config.locked();
        if cfg
            .account
            .as_ref()
            .and_then(|a| a.id)
            .map(|a| a.to_string())
            .as_deref()
            == Some(id)
        {
            return "your devices".into();
        }
        match cfg.people.iter().find(|p| p.id == id) {
            Some(p) => format!("@{}", p.name),
            None => "someone".into(),
        }
    }

    /// "laptop" for this account's devices, "laptop (@bob)" for a
    /// collaborator's.
    pub fn peer_label(&self, id: &str) -> String {
        let cfg = self.config.locked();
        let name = cfg
            .peer(id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| identity::short_id(id));
        match (cfg.relation(id), cfg.person_of(id)) {
            (Some(Relation::Contact), Some(p)) => format!("{name} (@{})", p.name),
            _ => name,
        }
    }

    /// A display name for a device ID: its name on the account, else mDNS.
    pub fn device_name(&self, id: &str) -> Option<String> {
        if let Some(p) = self.config.locked().peer(id) {
            return Some(p.name.clone());
        }
        self.discovered.locked().get(id).map(|d| d.name.clone())
    }

    pub fn target_label(&self, t: &Target) -> String {
        match t {
            Target::Device(id) => self
                .device_name(id)
                .unwrap_or_else(|| identity::short_id(id)),
            Target::Person(id) => self.person_label(id),
        }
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
        self.prompts.locked().push(prompt.clone());
        struct Remove<'a>(&'a Node, u64);
        impl Drop for Remove<'_> {
            fn drop(&mut self) {
                self.0.prompts.locked().retain(|p| p.id != self.1);
                self.0.notify();
            }
        }
        let _guard = Remove(self, prompt.id);
        self.notify();
        let hook = self.prompt_hook.locked().clone();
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
            .locked()
            .iter()
            .find(|p| p.id == prompt_id)
            .cloned();
        match prompt.and_then(|p| p.tx.locked().take()) {
            Some(tx) => tx.send(answer).is_ok(),
            None => false,
        }
    }

    // ───────────────────────────── server ─────────────────────────────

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
        Ok(())
    }

    /// Closes the QUIC server and opens a fresh one on the same port (in
    /// the background, as soon as the port is free): after the system
    /// slept, a Mac's stopped answering new connections.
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
        let req = match first {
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
        let relation = self.config.locked().relation(&peer_id);
        let own = relation == Some(Relation::Device);
        let known = relation.is_some();
        // Roles (from the enrollment keys, as the account server lists
        // them): whether files may go out to it, or come in from it.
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
        const OWNER_ONLY: &str = "Personal device access only";
        const UNKNOWN: &str = "Not associated with this account or a collaborator";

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
            reject(&mut stream, "Only personal devices can perform this action").await?;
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

    // ───────────────────────────── client ─────────────────────────────

    pub(crate) async fn candidates(&self, target: &Target) -> Result<Vec<SocketAddr>> {
        let mut out: Vec<SocketAddr> = Vec::new();
        let Target::Device(id) = target else {
            bail!("connect to one device at a time");
        };
        if let Some(d) = self.discovered.locked().get(id) {
            out.extend(d.addrs.iter().copied());
        }
        if let Some(p) = self.config.locked().peer(id) {
            out.extend(p.last_addrs.iter().copied());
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
        let pref = self.config.locked().transport;
        let label = self.target_label(target);
        let mut failure = ConnectFailure::Other;
        // Seen on the LAN: our own QUIC/TCP first. Otherwise, a device the
        // account server says is online: a punched path of our own (see
        // `punched.rs`), then iroh (direct or relayed), then any
        // remembered LAN address.
        let Target::Device(id) = target else {
            bail!("connect to one device at a time");
        };
        let lan_seen = self.discovered.locked().contains_key(id);
        if self.device_asleep(id) {
            bail!("{label} is asleep");
        }
        let remote_key = self.remote_key(id).filter(|_| self.online_via_account(id));
        let addrs = match self.candidates(target).await {
            Ok(a) => a,
            Err(e) if remote_key.is_none() => return Err(e),
            Err(_) => Vec::new(),
        };
        let punched = async |key: &str| match self.me.upgrade() {
            Some(node) => node.connect_punched(id, key).await,
            None => Err(anyhow!("shutting down")),
        };
        if !lan_seen && let Some(key) = &remote_key {
            match punched(key).await {
                Ok(s) => return self.check_identity(target, s),
                Err(e) => log::debug!("no punched path to {label}: {e:#}"),
            }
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
            match punched(key).await {
                Ok(s) => return self.check_identity(target, s),
                Err(e) => log::debug!("no punched path to {label}: {e:#}"),
            }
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
            ConnectFailure::Version => anyhow!(
                "{label} runs a RemoteSync that can't talk to this one (this one speaks \
                 protocol {}, majors from {}): update the older of the two",
                PROTOCOL.current,
                PROTOCOL.min_major
            ),
        })
    }

    /// The peer must present exactly the certificate the account lists for
    /// it: a different one is refused, like a changed SSH host key.
    pub(crate) fn check_identity(&self, target: &Target, stream: Stream) -> Result<Stream> {
        if let Target::Device(want) = target
            && *want != stream.peer_id
        {
            bail!(
                "WARNING: {} answered with a different identity ({}) than the account lists ({}). \
                 Someone may be impersonating it.",
                self.target_label(target),
                identity::short_id(&stream.peer_id),
                identity::short_id(want)
            );
        }
        self.paths
            .locked()
            .insert(stream.peer_id.clone(), stream.probe());
        Ok(stream)
    }

    /// How device `id` was last reached, either way: `local` (a private
    /// address, a VPN's included), `internet` (a public one) or `relay`.
    /// None if it hasn't been.
    pub fn path_to(&self, id: &str) -> Option<&'static str> {
        use remotesync_net::transport::Reach;
        Some(match self.paths.locked().get(id)?.reach() {
            Reach::Local => "local",
            Reach::Internet => "internet",
            Reach::Relay => "relay",
        })
    }

    fn remember_addr(&self, id: &str, addr: SocketAddr) {
        let changed = {
            let mut cfg = self.config.locked();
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

    fn finish(&self, t: &Transfer, res: Result<Summary>) {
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

    async fn push(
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
    async fn push_to_person(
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

/// How often every paired device is synced with (see `Node::sync_all`).
const SYNC_EVERY: Duration = Duration::from_secs(60);
/// A device that answered a sync this recently counts as online.
const REACHABLE_FOR: Duration = Duration::from_secs(150);

impl Node {
    /// Answered a sync exchange recently (online even without mDNS).
    pub fn is_reachable(&self, id: &str) -> bool {
        self.reachable
            .locked()
            .get(id)
            .is_some_and(|t| t.elapsed() < REACHABLE_FOR)
    }

    fn mark_reachable(&self, id: &str) {
        let was = self.is_reachable(id);
        self.reachable
            .locked()
            .insert(id.to_string(), std::time::Instant::now());
        if !was {
            self.notify();
        }
    }

    /// One sync exchange with a known device (see `Request::Sync`).
    pub async fn sync_with(self: &Arc<Self>, peer: &str) -> Result<()> {
        let mut s = self.connect(&Target::Device(peer.to_string())).await?;
        write_msg(&mut s, &Msg::Request(Request::Sync(SyncState::default()))).await?;
        match expect_msg(&mut s).await? {
            Msg::Sync(_) => {}
            other => bail!("unexpected reply {other:?}"),
        }
        s.finish().await;
        self.mark_reachable(peer);
        if self.config.locked().is_own_device(peer)
            && !self.account.locked().passive
            && let Err(e) = self.catch_up_chat(peer).await
        {
            log::debug!("chat catch-up with {}: {e:#}", identity::short_id(peer));
        }
        Ok(())
    }

    /// Syncs with every paired device at once; returns (reachable, total).
    /// Undelivered chat messages to the ones that answered are retried.
    pub async fn sync_all(self: &Arc<Self>) -> (usize, usize) {
        self.chat_apply_retention();
        let peers: Vec<String> = self
            .config
            .locked()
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
}

pub fn relation_label(r: Relation) -> &'static str {
    match r {
        Relation::Device => "your device",
        Relation::Contact => "collaborator",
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
    /// No protocol version both speak.
    Version,
}

impl ConnectFailure {
    fn of(e: &anyhow::Error) -> ConnectFailure {
        use std::io::ErrorKind::*;
        if transport::is_version_mismatch(e) {
            return ConnectFailure::Version;
        }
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
    async fn serve_chat_fetch(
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
                "that file isn't offered any more"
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
    fn chat_offer_declined(&self, peer: &str, id: &str) {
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
            bail!("that file isn't waiting to be accepted");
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
    fn chat_read_by_peer(&self, peer: &str, ids: &[String]) {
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
}

// ─────────────────── chat across the account's devices ───────────────────

impl Node {
    /// The other devices of the person `device` belongs to.
    fn sibling_devices(&self, device: &str) -> Vec<String> {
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
        write_msg(&mut s, &Msg::Request(req)).await?;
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

    async fn serve_chat_copy(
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
    fn chat_page(&self, since: i64, after: Option<(i64, String)>) -> crate::protocol::ChatPage {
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
            write_msg(&mut s, &Msg::Request(req)).await?;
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

    fn chat_apply_deletions(&self, from: &str, deletions: Vec<chat::Deletion>) {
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
                    write_msg(&mut s, &Msg::Request(Request::ChatDeleted { deletions })).await?;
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
    fn chat_apply_retention(&self) {
        let days = self.config.locked().chat_keep_days;
        if days == 0 {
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

    async fn serve_chat_media(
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
                write_msg(
                    &mut s,
                    &Msg::Request(Request::ChatMedia {
                        peer: peer.to_string(),
                        id: id.to_string(),
                    }),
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
