//! Command-line entry point: GUI/daemon start-up (with single-instance
//! forwarding) and the one-shot commands (`pair`, `push`, `pull`, `msg`, ...).

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};

use crate::config::Relation;
use crate::node::{self, Answer, Node, PromptKind, Target};
use crate::{autostart, chat, config, discovery, fsutil, identity, integration, ipc, profile};

/// The desktop UI, supplied by the app binary: runs on the main thread
/// until the app quits.
pub type GuiRunner = Box<dyn FnOnce(Arc<Node>) -> Result<()>>;

#[derive(Parser)]
#[command(
    name = "remotesync",
    version,
    about = "AirDrop-style file sending and rsync-style folder sync between your machines",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Files or folders to send (opens the send dialog).
    paths: Vec<PathBuf>,
    /// Start in the tray without showing the window (used when starting
    /// at login).
    #[arg(long)]
    background: bool,
}

/// Set when started with `--background`: the GUI keeps its window hidden.
static BACKGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run was started with `--background` (e.g. at login).
pub fn started_in_background() -> bool {
    BACKGROUND.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Subcommand)]
pub(crate) enum AccountCmd {
    /// Who this device is signed in as, and the account's devices (default).
    Status,
    /// Approve a new device of your account (compare the code on both).
    Approve { device: String },
    /// Remove a device from your account (it loses access everywhere).
    Remove { device: String },
    /// Rename one of your account's devices.
    Rename { device: String, name: String },
    /// Invite a GitHub user (who has signed in to this server) as a contact.
    Invite { login: String },
    /// Answer a contact invitation.
    Answer {
        login: String,
        #[arg(long)]
        decline: bool,
    },
    /// Stop being contacts with a GitHub user.
    Uncontact { login: String },
    /// Enrollment keys, for signing in terminal-only devices.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
}

#[derive(Subcommand)]
pub(crate) enum KeyCmd {
    /// Create a key. It's shown once.
    Create {
        /// What it's for, e.g. the device's name.
        #[arg(long, default_value = "terminal device")]
        label: String,
        /// How many devices may use it.
        #[arg(long, default_value_t = 1)]
        uses: u32,
        /// Hours until it expires.
        #[arg(long, default_value_t = 24)]
        hours: u32,
    },
    List,
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the app window (the default).
    Gui,
    /// Open the send dialog for these files/folders (used by the context menu).
    Send { paths: Vec<PathBuf> },
    /// Run headless: accept pairings, offers and syncs without a window.
    /// `--port` is saved to the config.
    Daemon {
        #[arg(long)]
        port: Option<u16>,
        /// Don't announce this device over mDNS: it won't appear in other
        /// devices' Nearby lists, but can still be reached by address.
        /// Same as setting REMOTESYNC_NO_ADVERTISE=1 (which works for the app too).
        #[arg(long)]
        no_advertise: bool,
    },
    /// Show this device's name, ID and listening port.
    Id,
    /// Sign in to a RemoteSync account server. Without --key, prints a
    /// link to open in a browser on any device; with an enrollment key
    /// (from `account key create` on one of your devices), no browser is
    /// needed. A new device then waits for approval from one of yours.
    Login {
        /// The server, e.g. https://sync.example.org
        server: String,
        /// Enrollment key (`rsk_…`). Also read from REMOTESYNC_ENROLL_KEY.
        #[arg(long)]
        key: Option<String>,
    },
    /// Sign this device out of its account.
    Logout,
    /// Measure the connection to one of your devices through the account
    /// (not the LAN): time to connect, path (direct or relay), time until
    /// a direct path forms, and throughput second by second. Set
    /// REMOTESYNC_RELAY_ONLY=1 to measure the relay alone.
    Probe {
        device: String,
        /// Megabytes to send.
        #[arg(long, default_value_t = 100)]
        mb: u64,
    },
    /// Your account: its devices, approvals, contacts and enrollment keys.
    Account {
        #[command(subcommand)]
        cmd: Option<AccountCmd>,
    },
    /// List paired and nearby devices.
    Devices {
        /// Seconds to listen for nearby devices.
        #[arg(long, default_value_t = 2.0)]
        wait: f32,
    },
    /// Pair with a device (name/ID from `devices`, or host[:port]).
    Pair {
        target: String,
        /// Add the other device as a contact (another person's device:
        /// chat and file offers they accept) instead of as one of yours.
        #[arg(long)]
        contact: bool,
    },
    /// Forget a paired device.
    Unpair { device: String },
    /// List a directory on a paired device ("" lists its shares).
    Ls {
        device: String,
        #[arg(default_value = "")]
        path: String,
        /// Include hidden files.
        #[arg(short, long)]
        all: bool,
    },
    /// Search a paired device's shared folders by name.
    Find {
        device: String,
        query: String,
        /// Only below this remote folder, e.g. "Home/Documents".
        #[arg(long = "in", default_value = "")]
        path: String,
        /// Include hidden files and folders.
        #[arg(short, long)]
        all: bool,
    },
    /// Send files/folders to a device. Paired devices take `--to`; unpaired
    /// ones are asked to accept and pick where the files go.
    Push {
        target: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Remote destination directory, e.g. "Home/Documents".
        #[arg(long)]
        to: Option<String>,
        /// Delete files in the destination that the source doesn't have.
        #[arg(long)]
        delete: bool,
        /// Override .gitignore rules: send ignored files too (and let
        /// --delete remove ignored files at the destination).
        #[arg(long)]
        include_ignored: bool,
    },
    /// Fetch files/folders from a paired device, rsync style.
    Pull {
        device: String,
        #[arg(required = true)]
        paths: Vec<String>,
        /// Local destination directory (default: current directory).
        #[arg(long)]
        to: Option<PathBuf>,
        /// Delete local files the remote source doesn't have.
        #[arg(long)]
        delete: bool,
        /// Override .gitignore rules on both devices (see `push`).
        #[arg(long)]
        include_ignored: bool,
    },
    /// Send a chat message and/or attachments to a paired device, or to
    /// every device of a person (see `person`).
    Msg {
        device: String,
        text: Option<String>,
        /// Attach a file (repeatable).
        #[arg(long)]
        file: Vec<PathBuf>,
    },
    /// Show recent chat history with a paired device.
    History {
        device: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show pending pair requests and incoming offers (daemon mode).
    Prompts,
    /// Accept a pending request.
    Accept {
        id: u64,
        /// For incoming offers: save here instead of the download folder.
        #[arg(long)]
        to: Option<PathBuf>,
        /// For a request to pair as one of your devices: add it as a
        /// contact instead (no access to your files).
        #[arg(long)]
        as_contact: bool,
    },
    /// Check every paired device now (works where mDNS doesn't), and sync
    /// contacts with your other devices. The app does this every minute.
    Sync,
    /// Group a contact under a person (created if new), so messages to
    /// the person reach all their devices; without a name, ungroup it.
    Person {
        device: String,
        name: Option<String>,
    },
    /// Download a file a contact offered in chat (see `history`).
    AcceptFile { device: String, message: String },
    /// Turn down a file a contact offered in chat.
    DeclineFile { device: String, message: String },
    /// Decline a pending request.
    Reject { id: u64 },
    /// Manage the folders paired devices can browse and write to.
    Share {
        #[command(subcommand)]
        cmd: ShareCmd,
    },
    /// Install or remove "Send with RemoteSync" in the file manager's context menu.
    Integrate {
        #[command(subcommand)]
        cmd: IntegrateCmd,
    },
    /// Start RemoteSync (in the tray, without its window) when you log in.
    Autostart {
        #[command(subcommand)]
        cmd: AutostartCmd,
    },
    /// Move this device's identity to another install (e.g. the other OS
    /// of a dual-boot PC) so both are the same device to paired machines.
    Identity {
        #[command(subcommand)]
        cmd: IdentityCmd,
    },
}

#[derive(Subcommand)]
enum AutostartCmd {
    On,
    Off,
    Status,
}

#[derive(Subcommand)]
enum IdentityCmd {
    /// Write the identity and paired devices to a passphrase-encrypted file.
    /// The passphrase is read from REMOTESYNC_PASSPHRASE, or asked for.
    Export { file: PathBuf },
    /// Replace this install's identity with an exported one. The current
    /// identity is backed up in the app's data folder. RemoteSync must not
    /// be running.
    Import {
        file: PathBuf,
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ShareCmd {
    List,
    Add {
        name: String,
        path: PathBuf,
        #[arg(long)]
        read_only: bool,
    },
    Rm {
        name: String,
    },
}

#[derive(Subcommand)]
enum IntegrateCmd {
    Install,
    Uninstall,
}

/// Program entry point. `gui` runs the desktop UI when RemoteSync starts in
/// GUI mode (no subcommand, `gui`, or `send`).
pub fn main(gui: GuiRunner) {
    main_with(Some(gui))
}

/// The terminal-only client (`remotesync-cli`): every command except the
/// window ones. Without a command it prints help.
pub fn main_terminal() {
    use clap::{CommandFactory, FromArgMatches};
    let cmd = Cli::command()
        .name("remotesync-cli")
        .bin_name("remotesync-cli")
        .about("RemoteSync for the terminal: send, sync and chat with your devices, anywhere")
        .mut_arg("background", |a| a.hide(true))
        .mut_arg("paths", |a| a.hide(true))
        .mut_subcommand("gui", |c| c.hide(true))
        .mut_subcommand("send", |c| c.hide(true))
        .mut_subcommand("integrate", |c| c.hide(true))
        .mut_subcommand("autostart", |c| c.hide(true));
    let matches = cmd.clone().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if cli.cmd.is_none() && cli.paths.is_empty() {
        let _ = cmd.clone().print_help();
        println!();
        return;
    }
    run_main(cli, None)
}

fn main_with(gui: Option<GuiRunner>) {
    let cli = Cli::parse();
    run_main(cli, gui)
}

fn run_main(cli: Cli, gui: Option<GuiRunner>) {
    BACKGROUND.store(cli.background, std::sync::atomic::Ordering::Relaxed);
    let gui_mode = matches!(cli.cmd, None | Some(Cmd::Gui) | Some(Cmd::Send { .. }));
    if !gui_mode {
        attach_console();
    }
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("remotesync_core=info,remotesync=info"),
    );
    logger.format_target(false);
    // The app and daemon also log to a file: a GUI app's stderr goes
    // nowhere, and transfer failures need a record after the fact.
    let daemon = matches!(cli.cmd, Some(Cmd::Daemon { .. }));
    if (gui_mode || daemon)
        && let Some(file) = open_log_file(&config::home_dir())
    {
        logger.target(env_logger::Target::Pipe(Box::new(Tee(file))));
    }
    logger.init();

    if let Err(e) = run(cli, gui) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

pub const LOG_FILE: &str = "remotesync.log";
/// Size at which the log is rotated (to `remotesync.log.1`) at start-up.
const LOG_MAX: u64 = 4 * 1024 * 1024;

fn open_log_file(home: &std::path::Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(home).ok()?;
    let path = home.join(LOG_FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(&path, home.join(format!("{LOG_FILE}.1")));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Writes log lines to both stderr and the log file.
struct Tee(std::fs::File);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        self.0.flush()
    }
}

/// Release Windows builds are GUI-subsystem executables (no console
/// window flashing up when launched from Explorer), so CLI subcommands
/// have to attach to the parent terminal to print anything.
fn attach_console() {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("remotesync-rt")
        .build()?)
}

fn run(cli: Cli, gui: Option<GuiRunner>) -> Result<()> {
    let home = config::home_dir();
    let no_gui = || {
        anyhow!(
            "this is the terminal client: no window. Use `push`/`pull`/`msg`, or \
             `daemon` to stay reachable (see --help)"
        )
    };
    match cli.cmd {
        None | Some(Cmd::Gui) => {
            run_primary(home, cli.paths, Some(gui.ok_or_else(no_gui)?), None, true)
        }
        Some(Cmd::Send { paths }) => {
            run_primary(home, paths, Some(gui.ok_or_else(no_gui)?), None, true)
        }
        Some(Cmd::Daemon { port, no_advertise }) => {
            run_primary(home, Vec::new(), None, port, !no_advertise)
        }
        Some(Cmd::Prompts) => {
            let resp = ipc::request(&home, &ipc::IpcRequest::Prompts)?
                .context("RemoteSync isn't running")?;
            println!("{}", resp.message);
            Ok(())
        }
        Some(Cmd::Accept { id, to, as_contact }) => answer(&home, id, true, to, as_contact),
        Some(Cmd::Reject { id }) => answer(&home, id, false, None, false),
        Some(Cmd::Identity { cmd }) => identity_cmd(&home, cmd),
        Some(Cmd::Autostart { cmd }) => {
            match cmd {
                AutostartCmd::On => println!("{}", autostart::set(true)?),
                AutostartCmd::Off => println!("{}", autostart::set(false)?),
                AutostartCmd::Status => {
                    println!("{}", if autostart::is_enabled() { "on" } else { "off" })
                }
            }
            Ok(())
        }
        Some(Cmd::Integrate { cmd }) => {
            match cmd {
                IntegrateCmd::Install => println!("{}", integration::install()?),
                IntegrateCmd::Uninstall => println!("{}", integration::uninstall()?),
            }
            Ok(())
        }
        Some(cmd) => {
            let rt = runtime()?;
            let node = Node::new(home, rt.handle().clone())?;
            rt.block_on(one_shot(node, cmd))
        }
    }
}

fn passphrase(confirm: bool) -> Result<String> {
    if let Ok(p) = std::env::var("REMOTESYNC_PASSPHRASE") {
        return Ok(p);
    }
    let p = rpassword::prompt_password("Passphrase: ")?;
    if confirm {
        profile::check_passphrase(&p)?;
        if rpassword::prompt_password("Repeat passphrase: ")? != p {
            bail!("The passphrases don't match");
        }
    }
    Ok(p)
}

fn identity_cmd(home: &std::path::Path, cmd: IdentityCmd) -> Result<()> {
    match cmd {
        IdentityCmd::Export { file } => {
            let cfg = config::Config::load(home)?;
            let profile = profile::Profile::current(home, &cfg)?;
            let pass = passphrase(true)?;
            profile::export_to(&file, &profile, &pass)?;
            println!(
                "Exported {} ({}) with {} paired device(s) to {}",
                profile.name,
                identity::short_id(&profile.id()?),
                profile.peers.len(),
                file.display()
            );
            println!("Anyone with this file and its passphrase can act as this device.");
            Ok(())
        }
        IdentityCmd::Import { file, yes } => {
            // Holding the single-instance socket keeps the app from
            // starting (with the old identity) halfway through.
            let _guard = match ipc::claim(home) {
                ipc::Claim::Secondary => {
                    bail!("Quit RemoteSync first, or import from its Settings page")
                }
                ipc::Claim::Primary(l) => Some(l),
                ipc::Claim::Unavailable(_) => None,
            };
            let pass = passphrase(false)?;
            let profile = profile::read_from(&file, &pass)?;
            let id = profile.id()?;
            if !yes {
                print!(
                    "Replace this device's identity with {} ({})? [y/N] ",
                    profile.name,
                    identity::short_id(&id)
                );
                std::io::Write::flush(&mut std::io::stdout())?;
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                if !line.trim().eq_ignore_ascii_case("y") {
                    bail!("Cancelled");
                }
            }
            let mut cfg = config::Config::load(home)?;
            let r = profile::apply(home, &mut cfg, &profile)?;
            println!(
                "This device is now {} ({}). {} paired device(s) added.",
                r.name,
                identity::short_id(&r.id),
                r.peers_added
            );
            if !r.previous_id.is_empty() {
                println!(
                    "The previous identity ({}) was backed up in {}.",
                    identity::short_id(&r.previous_id),
                    home.display()
                );
            }
            Ok(())
        }
    }
}

fn answer(
    home: &std::path::Path,
    id: u64,
    accept: bool,
    dest: Option<PathBuf>,
    as_contact: bool,
) -> Result<()> {
    let dest = dest.map(std::path::absolute).transpose()?;
    let req = ipc::IpcRequest::Answer {
        id,
        accept,
        dest,
        as_contact,
    };
    let resp = ipc::request(home, &req)?.context("RemoteSync isn't running")?;
    println!("{}", resp.message);
    if !resp.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// The long-running instance: GUI or headless daemon. Exactly one runs per
/// app home directory; later launches forward their request to it.
fn run_primary(
    home: PathBuf,
    paths: Vec<PathBuf>,
    gui: Option<GuiRunner>,
    port: Option<u16>,
    advertise: bool,
) -> Result<()> {
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .collect();
    let listener = match claim_primary(&home) {
        ipc::Claim::Primary(l) => Some(l),
        ipc::Claim::Secondary => {
            // Started at login while already running: nothing to do.
            if started_in_background() && paths.is_empty() {
                return Ok(());
            }
            let req = if paths.is_empty() {
                ipc::IpcRequest::Show
            } else {
                ipc::IpcRequest::Send { paths }
            };
            ipc::request(&home, &req)?;
            if gui.is_none() {
                bail!("RemoteSync is already running for {}", home.display());
            }
            return Ok(());
        }
        ipc::Claim::Unavailable(e) => {
            log::warn!("single-instance socket unavailable ({e}); continuing without it");
            None
        }
    };

    let rt = runtime()?;
    let node = Node::new(home, rt.handle().clone())?;
    if let Some(port) = port {
        // Persisted, so CLI commands sharing this home (which announce the
        // port when pairing) and later launches agree on it.
        node.config.lock().unwrap().port = port;
        node.save_config()?;
    }
    if let Some(l) = listener {
        ipc::serve(l, node.clone());
    }
    let port = rt.block_on(node.start_server())?;
    node.start_account();
    if let Err(e) = discovery::start(&node, advertise.then_some(port)) {
        node.log(format!("mDNS discovery unavailable: {e:#}"));
    }
    node.log(format!(
        "{} ({}) listening on port {port}",
        node.name(),
        identity::short_id(node.id())
    ));

    if let Some(gui) = gui {
        // Keep a login item pointing at this copy if the app was moved.
        autostart::refresh();
        if !paths.is_empty() {
            node.push_ui_event(node::UiEvent::Send(paths));
        }
        gui(node.clone())?;
        discovery::shutdown(&node);
        return Ok(());
    }

    // Headless: announce prompts on stderr; answer them with
    // `remotesync prompts` / `accept` / `reject` from another terminal.
    node.set_prompt_hook(|p| {
        eprintln!(
            "\n>>> [{}] {}\n    Answer with: remotesync accept {} [--to DIR]   or   remotesync reject {}\n",
            p.id,
            ipc::describe_prompt(&p.kind),
            p.id,
            p.id
        );
    });
    rt.block_on(async {
        let _ = tokio::signal::ctrl_c().await;
    });
    discovery::shutdown(&node);
    Ok(())
}

/// Set on the process the app starts when it restarts itself (after an
/// identity import): the old instance may still hold the socket briefly.
pub const RESTART_ENV: &str = "REMOTESYNC_RESTARTED";

fn claim_primary(home: &std::path::Path) -> ipc::Claim {
    let mut claim = ipc::claim(home);
    if std::env::var_os(RESTART_ENV).is_some() {
        for _ in 0..50 {
            if !matches!(claim, ipc::Claim::Secondary) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            claim = ipc::claim(home);
        }
    }
    claim
}

/// Answers prompts for one-shot CLI commands on stdin.
fn stdin_prompts(node: &Arc<Node>) {
    let weak = Arc::downgrade(node);
    node.set_prompt_hook(move |p| {
        let weak = weak.clone();
        std::thread::spawn(move || {
            let question = match &p.kind {
                PromptKind::OutgoingPair {
                    peer_name, code, ..
                } => format!(
                    "Pairing with {peer_name}.\nDoes {peer_name} show the code  {code}  ? [y/N] "
                ),
                other @ PromptKind::IncomingPair {
                    relation: Relation::Device,
                    ..
                } => format!(
                    "{}\nAccept as your device [y], as a contact [c], or decline [N]? ",
                    ipc::describe_prompt(other)
                ),
                other => format!("{} — accept? [y/N] ", ipc::describe_prompt(other)),
            };
            eprint!("{question}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            let answer = match line.trim().to_lowercase().as_str() {
                "y" | "yes" => Answer::Accept(None),
                "c" | "contact" => Answer::AcceptAsContact,
                _ => Answer::Reject,
            };
            if let Some(node) = weak.upgrade() {
                node.answer(p.id, answer);
            }
        });
    });
}

/// Turns a CLI device argument into a target: a paired device by name or
/// ID prefix, else a device seen on the LAN (waiting briefly for mDNS),
/// else a literal `host[:port]`.
async fn resolve_target(node: &Arc<Node>, query: &str) -> Target {
    if let Some(id) = node.find_device(query)
        && node.config.lock().unwrap().is_paired(&id)
    {
        // Give mDNS a moment to supply a fresh address if we have none.
        let known = node
            .config
            .lock()
            .unwrap()
            .peer(&id)
            .is_some_and(|p| p.manual_addr.is_some() || !p.last_addrs.is_empty());
        if !known {
            wait_for(node, &id, 3.0).await;
        }
        return Target::Device(id);
    }
    for _ in 0..30 {
        if let Some(id) = node.find_device(query) {
            return Target::Device(id);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Target::Addr(query.to_string())
}

async fn wait_for(node: &Arc<Node>, id: &str, secs: f32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f32(secs);
    while tokio::time::Instant::now() < deadline {
        if node.discovered.lock().unwrap().contains_key(id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A chat message by ID or unambiguous ID prefix (as `history` shows).
fn chat_message(node: &Node, peer: &str, query: &str) -> Result<String> {
    let mut chat = node.chat.lock().unwrap();
    let ids: Vec<String> = chat
        .messages(peer)
        .iter()
        .filter(|m| m.id.starts_with(query))
        .map(|m| m.id.clone())
        .collect();
    match ids.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("no message {query:?}"),
        _ => bail!("{query:?} matches several messages; give more of the ID"),
    }
}

fn paired_id(node: &Node, query: &str) -> Result<String> {
    match node.find_device(query) {
        Some(id) if node.config.lock().unwrap().is_paired(&id) => Ok(id),
        _ => bail!("no paired device matches {query:?} (see `remotesync devices`)"),
    }
}

async fn one_shot(node: Arc<Node>, cmd: Cmd) -> Result<()> {
    stdin_prompts(&node);
    let needs_discovery = matches!(
        cmd,
        Cmd::Devices { .. }
            | Cmd::Pair { .. }
            | Cmd::Ls { .. }
            | Cmd::Push { .. }
            | Cmd::Pull { .. }
            | Cmd::Msg { .. }
            | Cmd::Find { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Sync
    );
    if needs_discovery && let Err(e) = discovery::start(&node, None) {
        log::warn!("mDNS unavailable: {e:#}");
    }
    // Reach the account's devices anywhere, without standing in for the
    // running app (see `account::State::passive`).
    node.account.lock().unwrap().passive = true;
    let needs_account =
        needs_discovery || matches!(cmd, Cmd::Account { .. } | Cmd::Logout | Cmd::Probe { .. });
    if needs_account && node.config.lock().unwrap().account.is_some() {
        node.start_account();
        node.account_ready(Duration::from_secs(10)).await;
    }
    let is_msg = matches!(cmd, Cmd::Msg { .. });
    let changes_config = matches!(
        cmd,
        Cmd::Login { .. }
            | Cmd::Logout
            | Cmd::Account { .. }
            | Cmd::Pair { .. }
            | Cmd::Unpair { .. }
            | Cmd::Share { .. }
            | Cmd::Msg { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Person { .. }
            | Cmd::Sync
    );
    let result = one_shot_inner(&node, cmd).await;
    discovery::shutdown(&node);
    // `msg` writes chat history even when delivery fails, and a running
    // instance must learn about undelivered messages to retry them.
    if changes_config && (result.is_ok() || is_msg) {
        // Let a running GUI/daemon sharing this home pick up the change.
        let _ = ipc::request(&node.home, &ipc::IpcRequest::Reload);
    }
    result
}

async fn one_shot_inner(node: &Arc<Node>, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Login { server, key } => {
            let key = key.or_else(|| std::env::var("REMOTESYNC_ENROLL_KEY").ok());
            node.sign_in_with(&server, key)?;
            crate::account_cli::wait_signed_in(node).await?;
        }
        Cmd::Logout => {
            if node.config.lock().unwrap().account.is_none() {
                println!("Not signed in.");
            } else {
                node.sign_out();
                // Let the sign-out reach the server.
                tokio::time::sleep(Duration::from_millis(500)).await;
                println!("Signed out. Devices paired so far stay paired.");
            }
        }
        Cmd::Account { cmd } => crate::account_cli::run(node, cmd).await?,
        Cmd::Probe { device, mb } => crate::account_cli::probe(node, &device, mb).await?,
        Cmd::Id => {
            let cfg = node.config.lock().unwrap();
            println!("name:  {}", cfg.name);
            println!("id:    {} ({})", node.id(), identity::short_id(node.id()));
            println!("port:  {}", cfg.port);
            println!("home:  {}", node.home.display());
        }
        Cmd::Devices { wait } => {
            tokio::time::sleep(Duration::from_secs_f32(wait)).await;
            let cfg = node.config.lock().unwrap().clone();
            let disc = node.discovered.lock().unwrap().clone();
            println!("Paired:");
            if cfg.peers.is_empty() {
                println!("  (none)");
            }
            for p in &cfg.peers {
                let online = disc.get(&p.id).map(|d| format!("online at {}", d.addrs[0]));
                let who = match cfg.person_of(&p.id) {
                    Some(person) => {
                        format!("{} ({})", node::relation_label(p.relation), person.name)
                    }
                    None => node::relation_label(p.relation).to_string(),
                };
                println!(
                    "  {:<24} {}  {:<18}  {}",
                    p.name,
                    identity::short_id(&p.id),
                    who,
                    online.unwrap_or_else(|| match &p.manual_addr {
                        Some(a) => format!("manual address {a}"),
                        None => "not seen".into(),
                    })
                );
            }
            println!("Nearby:");
            let nearby: Vec<_> = disc.values().filter(|d| !cfg.is_paired(&d.id)).collect();
            if nearby.is_empty() {
                println!("  (none)");
            }
            for d in nearby {
                println!(
                    "  {:<24} {}  {}",
                    d.name,
                    identity::short_id(&d.id),
                    d.addrs[0]
                );
            }
        }
        Cmd::Pair { target, contact } => {
            let t = resolve_target(node, &target).await;
            let relation = if contact {
                Relation::Contact
            } else {
                Relation::Device
            };
            let name = node.pair(&t, relation).await?;
            let agreed = node
                .find_device(&name)
                .and_then(|id| node.config.lock().unwrap().relation(&id))
                .unwrap_or(relation);
            println!("Paired with {name} ({}).", node::relation_label(agreed));
        }
        Cmd::Sync => {
            let peers: Vec<(String, String)> = node
                .config
                .lock()
                .unwrap()
                .peers
                .iter()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect();
            let before = node.config.lock().unwrap().peers.len();
            for (id, name) in peers {
                match node.sync_with(&id).await {
                    Ok(()) => println!("  {name:<24} {}  reachable", identity::short_id(&id)),
                    Err(e) => println!(
                        "  {name:<24} {}  {}",
                        identity::short_id(&id),
                        node::describe_failure(&e, &name)
                    ),
                }
            }
            let after = node.config.lock().unwrap().peers.len();
            if after != before {
                println!("Contacts: {before} → {after} paired devices after syncing.");
            }
        }
        Cmd::Person { device, name } => {
            let id = paired_id(node, &device)?;
            let mut cfg = node.config.lock().unwrap();
            if name.is_some() && cfg.relation(&id) != Some(Relation::Contact) {
                bail!("only contacts can be grouped under a person");
            }
            cfg.set_person(&id, name.as_deref());
            cfg.touch(&id);
            cfg.save(&node.home)?;
            match cfg.person_of(&id) {
                Some(p) => println!("{} is now one of {}'s devices.", device, p.name),
                None => println!("{device} isn't grouped under anyone."),
            }
        }
        Cmd::AcceptFile { device, message } => {
            let id = paired_id(node, &device)?;
            let msg = chat_message(node, &id, &message)?;
            wait_for(node, &id, 1.0).await;
            node.chat_accept(&id, &msg).await?;
            println!("Downloaded.");
        }
        Cmd::DeclineFile { device, message } => {
            let id = paired_id(node, &device)?;
            let msg = chat_message(node, &id, &message)?;
            wait_for(node, &id, 1.0).await;
            node.chat_decline(&id, &msg).await?;
            println!("Declined.");
        }
        Cmd::Unpair { device } => {
            let id = paired_id(node, &device)?;
            node.unpair(&id)?;
        }
        Cmd::Find {
            device,
            query,
            path,
            all,
        } => {
            let id = paired_id(node, &device)?;
            wait_for(node, &id, 1.0).await;
            let (hits, truncated) = node.search(&id, &path, &query, all).await?;
            for h in &hits {
                let size = if h.entry.is_dir {
                    String::new()
                } else {
                    fsutil::human_bytes(h.entry.size)
                };
                let slash = if h.entry.is_dir { "/" } else { "" };
                println!("{size:>10}  {}{slash}", h.path);
            }
            if truncated {
                eprintln!("(stopped after {} matches)", hits.len());
            }
        }
        Cmd::Ls { device, path, all } => {
            let id = paired_id(node, &device)?;
            if !node
                .config
                .lock()
                .unwrap()
                .peer(&id)
                .is_some_and(|p| p.manual_addr.is_some() || !p.last_addrs.is_empty())
            {
                wait_for(node, &id, 3.0).await;
            }
            for e in node
                .list(&id, &path)
                .await?
                .into_iter()
                .filter(|e| all || !e.hidden)
            {
                if e.is_dir {
                    println!("{:>10}  {}/", "", e.name);
                } else {
                    println!("{:>10}  {}", fsutil::human_bytes(e.size), e.name);
                }
            }
        }
        Cmd::Push {
            target,
            paths,
            to,
            delete,
            include_ignored,
        } => {
            let t = resolve_target(node, &target).await;
            let paths = paths
                .into_iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            let opts = node::SyncOpts {
                delete,
                include_ignored,
            };
            let transfer = node.start_push(t, paths, to, opts);
            report(&transfer).await?;
        }
        Cmd::Pull {
            device,
            paths,
            to,
            delete,
            include_ignored,
        } => {
            let id = paired_id(node, &device)?;
            wait_for(node, &id, 1.0).await;
            let dest = std::path::absolute(to.unwrap_or_else(|| PathBuf::from(".")))?;
            let opts = node::SyncOpts {
                delete,
                include_ignored,
            };
            let transfer = node.start_pull(id, paths, dest, opts);
            report(&transfer).await?;
        }
        Cmd::Msg { device, text, file } => {
            // A person (all their devices) or one device.
            let person = node
                .config
                .lock()
                .unwrap()
                .people
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(&device))
                .map(|p| p.devices.clone());
            let ids = match person {
                Some(ids) => ids,
                None => vec![paired_id(node, &device)?],
            };
            for id in &ids {
                wait_for(node, id, 1.0).await;
            }
            if text.is_none() && file.is_empty() {
                bail!("nothing to send: give a message and/or --file");
            }
            if let Some(text) = text {
                node.chat_send_text(&ids, text);
            }
            let files = file
                .into_iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            if node.chat_send_files(&ids, files) > 0 {
                eprintln!("Skipped folders/missing files (attachments must be files).");
            }
            // Wait for every queued message to be delivered or fail.
            let sending = |id: &String| {
                node.chat
                    .lock()
                    .unwrap()
                    .messages(id)
                    .iter()
                    .filter(|m| m.status == chat::Status::Sending)
                    .count()
            };
            while ids.iter().map(sending).sum::<usize>() > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let mut failed = 0;
            for id in &ids {
                let name = node.device_name(id).unwrap_or_default();
                for m in node.chat.lock().unwrap().messages(id).iter().rev().take(16) {
                    if let chat::Status::Failed(e) = &m.status {
                        eprintln!("Not delivered to {name}: {} ({e})", m.preview());
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                bail!("{failed} message(s) not delivered");
            }
            println!("Delivered.");
        }
        Cmd::History { device, limit } => {
            let id = paired_id(node, &device)?;
            let name = node.device_name(&id).unwrap_or_default();
            let msgs = node.chat.lock().unwrap().messages(&id).clone();
            for m in msgs.iter().rev().take(limit).rev() {
                let when = chrono::DateTime::from_timestamp_millis(m.ts)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_default();
                let who = if m.outgoing { "You" } else { name.as_str() };
                let status = match &m.status {
                    chat::Status::Failed(e) => format!("  [not delivered: {e}]"),
                    chat::Status::Awaiting => "  [waiting for them to accept]".into(),
                    chat::Status::Declined => "  [declined]".into(),
                    chat::Status::Offered => format!(
                        "  [offered: remotesync accept-file {device} {}]",
                        &m.id[..8.min(m.id.len())]
                    ),
                    _ => String::new(),
                };
                let path = m
                    .path
                    .as_ref()
                    .filter(|_| !m.outgoing)
                    .map(|p| format!("  ({})", p.display()))
                    .unwrap_or_default();
                println!("{when}  {who}: {}{path}{status}", m.preview());
            }
        }
        Cmd::Share { cmd } => {
            {
                let mut cfg = node.config.lock().unwrap();
                match cmd {
                    ShareCmd::List => {}
                    ShareCmd::Add {
                        name,
                        path,
                        read_only,
                    } => {
                        if name.contains('/') || name.is_empty() {
                            bail!("share names can't be empty or contain '/'");
                        }
                        let path = std::path::absolute(path)?;
                        cfg.shares.retain(|s| s.name != name);
                        cfg.shares.push(config::Share {
                            name,
                            path,
                            writable: !read_only,
                        });
                    }
                    ShareCmd::Rm { name } => cfg.shares.retain(|s| s.name != name),
                }
                for s in &cfg.shares {
                    println!(
                        "{:<16} {} {}",
                        s.name,
                        s.path.display(),
                        if s.writable { "" } else { "(read-only)" }
                    );
                }
            }
            node.save_config()?;
        }
        Cmd::Gui
        | Cmd::Send { .. }
        | Cmd::Daemon { .. }
        | Cmd::Prompts
        | Cmd::Accept { .. }
        | Cmd::Reject { .. }
        | Cmd::Integrate { .. }
        | Cmd::Identity { .. }
        | Cmd::Autostart { .. } => unreachable!(),
    }
    Ok(())
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Prints transfer progress on one updating line until it finishes.
async fn report(t: &node::Transfer) -> Result<()> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut last_waiting = String::new();
    // Ctrl-C cancels gracefully (the other side is told) instead of
    // killing the process mid-stream.
    let cancel = t.progress.clone();
    let ctrl_c = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nCancelling…");
            cancel
                .cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let _abort_on_return = AbortOnDrop(ctrl_c);
    loop {
        match t.state() {
            node::TransferState::Waiting(msg) => {
                if msg != last_waiting {
                    eprintln!("{msg}");
                    last_waiting = msg;
                }
            }
            node::TransferState::Running => {
                let p = &t.progress;
                let rate = p
                    .rate()
                    .map(fsutil::human_rate)
                    .unwrap_or_else(|| "—".into());
                let eta = p
                    .eta()
                    .map(fsutil::human_duration)
                    .unwrap_or_else(|| "—".into());
                eprint!(
                    "\r{:>5.1}%  {} / {}  {:>11}  ETA {:>7}  {}/{} files  {:<32.32}",
                    p.fraction() * 100.0,
                    fsutil::human_bytes(p.done_bytes.load(Relaxed)),
                    fsutil::human_bytes(p.total_bytes.load(Relaxed)),
                    rate,
                    eta,
                    p.done_files.load(Relaxed),
                    p.total_files.load(Relaxed),
                    p.current.lock().unwrap()
                );
            }
            node::TransferState::Done(s) => {
                let avg = t
                    .progress
                    .average_rate()
                    .map(|r| format!(" at {}", fsutil::human_rate(r)))
                    .unwrap_or_default();
                eprintln!(
                    "\rDone: {} of {} files updated, {} sent{avg}{}{}.{:60}",
                    s.files_transferred,
                    s.files_total,
                    fsutil::human_bytes(s.bytes_sent),
                    if s.deleted > 0 {
                        format!(", {} deleted", s.deleted)
                    } else {
                        String::new()
                    },
                    if s.files_failed > 0 {
                        format!(", {} failed", s.files_failed)
                    } else {
                        String::new()
                    },
                    ""
                );
                if s.files_failed > 0 {
                    bail!("{} files failed", s.files_failed);
                }
                return Ok(());
            }
            node::TransferState::Failed(e) => {
                eprintln!();
                bail!("{e}");
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
