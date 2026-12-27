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

mod chat_devices;
mod connect;
mod endpoint;
mod messaging;
mod serve;
mod transfer;

pub use messaging::progress_key;
use {connect::*, messaging::*};

use crate::Locked;
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::oneshot;

use crate::chat;
use crate::config::{Config, Relation};
use crate::identity::{self, Identity};
use crate::protocol::{Msg, Summary, write_msg};
use crate::sync::{self, Progress};
use crate::transport::{self, Transports};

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
    pub path: Mutex<Option<transport::PathWatch>>,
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
    /// A member asks to invite someone to an organization this account
    /// vets for (organization, the member's login, the invitee).
    InviteRequest {
        org: String,
        from: String,
        invitee: String,
    },
    /// An invitation this account asked for was decided: what came of it,
    /// in words.
    InviteDecided(String),
    /// A call rings (its ID, for `remotesync call answer`, and who calls).
    IncomingCall {
        id: u64,
        from: String,
    },
    /// A call that rang no longer does (answered here or on another device,
    /// given up by the caller, or not answered in time).
    CallGone {
        id: u64,
    },
    /// The other device of a call shares its screen or a window: `id` is
    /// the share's parked stream, for the viewer to take (`remotesync view
    /// --share <id>`).
    IncomingShare {
        id: u64,
        from: String,
    },
    /// The other device of a call sends its camera's video: `id` is the
    /// video's parked stream, for the program that holds the call to take.
    IncomingVideo {
        id: u64,
        from: String,
    },
    /// A transfer ended; shown as a notification if the window isn't in
    /// front (the Transfers tab already shows it otherwise).
    TransferFinished {
        title: String,
        body: String,
        /// What was received here, to show when the notification is
        /// clicked.
        #[serde(default)]
        place: Option<PathBuf>,
    },
    /// A received item's notification was clicked: show it in its folder.
    Reveal(PathBuf),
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
    /// Keyboard and mouse sharing, from the desktop crate (see `kvm/`).
    pub(crate) sharing: std::sync::OnceLock<Arc<dyn crate::kvm::Sharing>>,
    pub(crate) tunnel: crate::tunnel::State,
    /// A headless device (`remotesync-cli`), not the app: it says so
    /// to the account server (see `tunnel.rs` for what follows).
    pub cli: std::sync::atomic::AtomicBool,
    /// A host device (`remotesync-host`): a managed device that hosts
    /// remote desktop with no app; it says so to the account server. Set
    /// before it signs in.
    pub host: std::sync::atomic::AtomicBool,
    /// Asleep (see `sleep/`); shared with the account client, which says
    /// so again if it reconnects during a dark wake.
    pub(crate) asleep: Arc<std::sync::atomic::AtomicBool>,
    /// Away (see `away.rs`); shared with the account client, which says so
    /// again as it reconnects.
    pub(crate) away: Arc<std::sync::atomic::AtomicBool>,
    /// The iroh endpoint every connection to another device goes through,
    /// once bound (see `endpoint.rs`).
    pub(crate) endpoint: Mutex<Option<remotesync_net::remote::Remote>>,
    /// One binding at a time.
    pub(crate) binding: tokio::sync::Mutex<()>,
    /// No local path on the endpoint, for comparison and tests (as
    /// `REMOTESYNC_NO_LOCAL_PATH`, for this node only).
    pub(crate) no_local_path: std::sync::atomic::AtomicBool,
    /// Keys of the devices that may connect to this one over iroh: the
    /// account's devices and collaborators' (see `account.rs`).
    pub(crate) allow: Arc<Mutex<std::collections::HashSet<[u8; 32]>>>,
}

/// The identity RemoteSync's Windows service handed this process (see
/// `daemon --identity-stdin`), used in place of the one in the home.
pub static PROVIDED_IDENTITY: std::sync::OnceLock<Identity> = std::sync::OnceLock::new();

/// This process is the app as the window of RemoteSync running elsewhere
/// (a daemon or the Windows service's node): its own node never connects
/// to the account server, as that is the running RemoteSync's (and its
/// identity may be a stand-in, see `cli.rs`).
pub static WINDOW_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Node {
    pub fn new(home: PathBuf, rt: tokio::runtime::Handle) -> Result<Arc<Node>> {
        let identity = match PROVIDED_IDENTITY.get() {
            Some(i) => i.clone(),
            None => Identity::load_or_create(&home)?,
        };
        let config = Config::load(&home)?;
        let alpns = crate::protocol::alpns();
        let transports = Transports::new(
            identity.server_config(&alpns)?,
            identity.client_config(&alpns)?,
        )?;
        let node = Arc::new_cyclic(|me| Node {
            me: me.clone(),
            chat_swept: Mutex::new(None),
            sharing: Default::default(),
            tunnel: Default::default(),
            endpoint: Default::default(),
            binding: Default::default(),
            allow: Default::default(),
            no_local_path: Default::default(),
            asleep: Default::default(),
            away: Default::default(),
            cli: std::sync::atomic::AtomicBool::new(crate::cli::is_terminal_build()),
            host: Default::default(),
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
        });
        if let Some(part) = crate::desktop::part() {
            node.host
                .store(part.host(), std::sync::atomic::Ordering::Relaxed);
            if let Some(sharing) = part.sharing(&node) {
                let _ = node.sharing.set(sharing);
            }
        }
        Ok(node)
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
            // A collaborator's device the server leaves unnamed: its person.
            (Some(Relation::Contact), Some(p)) if name.is_empty() => format!("@{}", p.name),
            (Some(Relation::Contact), Some(p)) => format!("{name} (@{})", p.name),
            _ => name,
        }
    }

    /// A display name for a device ID: its name on the account, else mDNS.
    /// A collaborator's device that the server leaves unnamed (it lets
    /// this one in nowhere) is shown as its person.
    pub fn device_name(&self, id: &str) -> Option<String> {
        let cfg = self.config.locked();
        if let Some(p) = cfg.peer(id) {
            if p.name.is_empty()
                && let Some(person) = cfg.person_of(id)
            {
                return Some(format!("@{}", person.name));
            }
            return Some(p.name.clone());
        }
        drop(cfg);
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
        if remotesync_net::transport::is_connection_lost(cause) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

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
