//! Command-line entry point: GUI/daemon start-up (with single-instance
//! forwarding) and the one-shot commands (`pair`, `push`, `pull`, `msg`, ...).

use crate::Locked;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};

use crate::node::{self, Answer, Node, Target};
use crate::term::{errln, errp, outln};
use crate::{autostart, chat, config, discovery, fsutil, identity, integration, ipc};

/// The desktop UI, supplied by the app binary: runs on the main thread
/// until the app quits. On a node: its own, or (with a remote) a window onto
/// the user's daemon, with an unstarted node for local things.
pub type GuiRunner = Box<dyn FnOnce(Arc<Node>, Option<crate::api::client::Remote>) -> Result<()>>;

#[derive(Parser)]
#[command(
    name = "remotesync",
    version,
    about = "File transfer and folder synchronization between your devices",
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
    /// Show the account this device is signed in to, and the account's devices (the default).
    Status,
    /// Approve a device that requests to join your account.
    /// Such a device signed in with a GitHub code or token.
    /// Approve it only if it is yours.
    Approve {
        device: String,
    },
    /// Remove a device from your account.
    /// The device loses all access.
    Remove {
        device: String,
    },
    /// Rename one of your account's devices.
    Rename {
        device: String,
        name: String,
    },
    /// Add a collaborator by GitHub login.
    /// The collaborator must accept.
    #[command(alias = "invite")]
    Add {
        login: String,
    },
    /// Accept a request to collaborate, or decline it with --decline.
    Answer {
        login: String,
        #[arg(long)]
        decline: bool,
    },
    /// Stop collaborating with someone.
    #[command(alias = "uncontact")]
    Drop {
        login: String,
    },
    /// Stop collaborating with someone, and ignore their further requests.
    /// The person is not notified.
    Block {
        login: String,
    },
    Unblock {
        login: String,
    },
    /// Show a device's capabilities as JSON, or set them from JSON (`-` reads standard input).
    /// Setting them is permitted to the device's sponsor, an Owner, or its manager.
    Caps {
        device: String,
        json: Option<String>,
    },
    /// Manage enrollment keys, which enroll managed devices.
    /// On a manager, the keys are for its fleet.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Show your GitHub organizations on the server, their members and settings.
    #[command(alias = "orgs")]
    Org {
        #[command(subcommand)]
        cmd: Option<OrgCmd>,
    },
}

#[derive(Subcommand)]
pub(crate) enum OrgCmd {
    /// List your organizations, your role in each, and its settings (the default).
    List,
    /// List the members of an organization who have signed in to the server.
    /// With QUERY, only members whose login or name contains QUERY are listed.
    Members { org: String, query: Option<String> },
    /// Begin a conversation with a member without an invitation.
    /// Requires an organization that permits members to message each other directly.
    /// Messages are then sent with `remotesync msg <login> …`.
    Converse { org: String, login: String },
    /// Invite someone to an organization on GitHub, by GitHub username or
    /// email address.
    /// In a vetted organization, a member's invitation requires the approval of an Admin or Inviter.
    Invite { org: String, invitee: String },
    /// List invitation requests: those awaiting your decision, and those you made.
    Requests,
    /// Approve an invitation request, by the number `requests` lists.
    /// GitHub then sends the invitation.
    Approve { request: u64 },
    /// Decline an invitation request.
    Decline { request: u64 },
    /// Give a member a role (admin, inviter or none).
    /// Requires the Admin role.
    Role {
        org: String,
        login: String,
        #[arg(value_parser = ["admin", "inviter", "none"])]
        role: String,
    },
    /// Change an organization's settings.
    /// Requires the Admin role.
    Set {
        org: String,
        /// Who sees the directory: members or admins.
        #[arg(long, value_parser = ["members", "admins"])]
        directory: Option<String>,
        /// Whether members may message each other without an invitation.
        #[arg(long, value_parser = ["on", "invitation"])]
        direct: Option<String>,
        /// Whether members' invitations are sent immediately, or vetted by an
        /// Admin or Inviter.
        #[arg(long, value_parser = ["open", "vetted"])]
        invitations: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum KeyCmd {
    /// Create a key for one device.
    /// The key is shown only once, in this output.
    Create {
        /// The key's name, such as the device's name (at least 6 characters,
        /// unique among your keys).
        name: String,
        /// Hours until the key expires, at most 720.
        /// 0 keeps the key valid until it is used or revoked.
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// What the device may do with files: sender (only sends, such as an
        /// instrument), receiver (only receives, such as a data store) or both.
        #[arg(long, default_value = "both")]
        role: remotesync_coord::proto::Role,
    },
    List,
    Revoke {
        /// The key's fingerprint, as listed (for example, 1F2E-3D4C).
        fingerprint: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum StreamCmd {
    /// Outgoing and incoming streams, and their state.
    Status,
    /// Keep incoming streams in this folder (`--off` rejects them).
    Repository {
        folder: Option<PathBuf>,
        #[arg(long)]
        off: bool,
    },
    /// Write open files here first (default: `.staging` in the repository).
    Staging { folder: Option<PathBuf> },
    /// Hand incoming streams over to the program connected as their
    /// consumer, such as NASd (`on`), or write them into the repository
    /// (`off`, the default).
    Handover {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Make room for new data.
    /// When free space where the stream `name` keeps its backlog falls below `mib`, its oldest undelivered files or records are deleted.
    /// `--off` disables this (the default).
    Room {
        name: String,
        mib: Option<u64>,
        /// Streams of lower priority are reduced first.
        #[arg(long, default_value_t = 0)]
        priority: u8,
        #[arg(long)]
        off: bool,
    },
    /// Limit the bandwidth the stream `name` uses, in KiB/s.
    /// `--off` removes the limit (the default).
    Rate {
        name: String,
        kib: Option<u64>,
        #[arg(long)]
        off: bool,
    },
    /// Set the most memory a program's stream may keep, in MiB.
    /// Without a value, the default of 512 MiB applies.
    /// Items beyond this limit are written to disk.
    Memory { mib: Option<u64> },
    /// Send the complete files appearing in `folder` to `device` as the
    /// stream `name`.
    /// Each file is deleted, or moved to `--sent`, once the device has received it.
    Watch {
        device: String,
        name: String,
        folder: PathBuf,
        /// Folders the device groups files in: day, hour or none.
        #[arg(long, default_value = "none")]
        every: crate::stream::Every,
        /// Move sent files here instead of deleting them.
        #[arg(long)]
        sent: Option<PathBuf>,
        /// This device's clock was set from GPS.
        #[arg(long)]
        gps_clock: bool,
        /// A file is complete once unchanged for this many seconds.
        #[arg(long, default_value_t = 5)]
        settle: u64,
    },
    /// Send the files of `folder` to `device` once, as the stream `name`,
    /// and keep them.
    /// The command returns when the device has received every file.
    Upload {
        device: String,
        name: String,
        folder: PathBuf,
    },
    /// Stop sending the stream `name`.
    /// Its files are kept.
    Unwatch { name: String },
    /// Send each line of standard input as a record of the stream `name`
    /// to `device` (through the running RemoteSync).
    Send {
        device: String,
        name: String,
        /// How the device writes them: jsonl (each line one JSON value),
        /// raw (the lines as they are), or binary (each line a frame).
        #[arg(long, default_value = "jsonl")]
        format: String,
        /// Where the device ends a file: hour, day, records:N, bytes:N or
        /// each.
        #[arg(long, default_value = "hour")]
        every: String,
        /// Pack finished days into YYYYMMDD.tar.gz.
        #[arg(long)]
        pack: bool,
        /// This device's clock was set from GPS.
        #[arg(long)]
        gps_clock: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the app window (the default).
    Gui,
    /// Open the send dialog for these files/folders (used by the context menu).
    Send { paths: Vec<PathBuf> },
    /// Run headless, without a window.
    /// The daemon serves your other devices and receives offers.
    /// `--port` is saved to the configuration.
    Daemon {
        #[arg(long)]
        port: Option<u16>,
        /// Do not announce this device over mDNS.
        /// Your other devices then reach it through the account, not directly on the LAN.
        /// Equivalent to REMOTESYNC_NO_ADVERTISE=1, which also applies to the app.
        #[arg(long)]
        no_advertise: bool,
        /// Run as this user's service (see enroll.rs): wait for the app to
        /// hand over rather than fail while it runs RemoteSync.
        #[arg(long, hide = true)]
        service: bool,
        /// Read the device's certificate and key (PEM) from standard input:
        /// RemoteSync's Windows service holds the key and hands it over
        /// this way (see `winservice.rs`).
        #[arg(long, hide = true)]
        identity_stdin: bool,
    },
    /// RemoteSync's Windows service ("Keep running when logged out"): the
    /// app runs these (elevated).
    #[command(hide = true)]
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// The console agent: the Windows service starts it in the console
    /// session.
    #[command(hide = true)]
    Agent,
    /// Permit your other devices to type at the login screen before anyone
    /// logs in (Linux and Windows).
    /// The input passes through an administrator's RemoteSync, which runs from boot.
    /// On Windows, this requires RemoteSync installed for everyone on the computer.
    /// Only the administrator who enabled it may disable it.
    LoginScreen {
        #[command(subcommand)]
        cmd: LoginScreenCmd,
    },
    /// Run the RemoteSync Shell where no `rss` link exists: `remotesync rss
    /// laptop`, `remotesync rss cp …` (see `rss --help`).
    Rss {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Open the terminal interface: devices (browse, get, send), transfers,
    /// offers and chats.
    /// Starts RemoteSync in the background if it is not running.
    Tui,
    /// Print completions for a shell.
    /// For bash or zsh, run `source <(remotesync completions zsh)`.
    /// For fish, run `remotesync completions fish | source`.
    /// The packages install them.
    Completions { shell: clap_complete::Shell },
    /// Man pages and completion scripts, into DIR (`--app`: the app's
    /// commands, as `remotesync`). The packages and install.sh run it.
    #[command(hide = true)]
    GenDocs {
        dir: PathBuf,
        #[arg(long)]
        app: bool,
    },
    /// Show this device's name, ID and listening port.
    Id,
    /// Sign in to a RemoteSync coordination server.
    /// Without --key, the command prints a link to open in a browser on any device.
    /// With an enrollment key (from `account key create` on one of your devices), no browser is required.
    /// Signing in adds this device to the account.
    Login {
        /// The server, for example https://sync.example.org.
        server: String,
        /// Enrollment key (`rsk_…`). Also read from REMOTESYNC_ENROLL_KEY.
        #[arg(long)]
        key: Option<String>,
        /// Sign in with a code entered on GitHub, on any device.
        /// Requires server 1.2 or later.
        /// Older servers provide a link instead.
        #[arg(long, conflicts_with = "key")]
        code: bool,
        /// A GitHub token, passed by `rss auth login`.
        /// The token is not logged.
        #[arg(long, hide = true, conflicts_with_all = ["key", "code"])]
        github_token: Option<String>,
    },
    /// Sign this device out of its account.
    Logout,
    /// Test the speed to one of your devices.
    /// Measures the idle latency, then the upload and download speed and the latency during each, over the path transfers use.
    Speedtest {
        device: String,
        /// Megabytes each way.
        #[arg(long, default_value_t = crate::speed::DEFAULT_MB)]
        mb: u64,
    },
    /// Measure the connection to one of your devices through the account,
    /// not the LAN.
    /// Reports the time to connect, the path (direct or relay), the time until a direct path forms, and the throughput per second.
    /// Set REMOTESYNC_RELAY_ONLY=1 to measure the relay alone.
    Probe {
        device: String,
        /// Megabytes to send.
        #[arg(long, default_value_t = 100)]
        mb: u64,
    },
    /// Manage your account: its devices, collaborators and enrollment keys.
    Account {
        #[command(subcommand)]
        cmd: Option<AccountCmd>,
    },
    /// Connect standard input and output to a TCP port on one of your devices.
    /// SSH's ProxyCommand runs this command (see `ssh-config`).
    /// `tunnel allow`, `deny` and `status` set what your other devices may reach on this device.
    #[command(args_conflicts_with_subcommands = true)]
    Tunnel {
        #[command(subcommand)]
        cmd: Option<TunnelCmd>,
        /// The device (name or ID).
        device: Option<String>,
        /// The port there.
        port: Option<u16>,
    },
    /// Expose a service on one device as a port on another, until stopped.
    /// `dragonfly:5432 to here:5432` makes a remote service available on this device.
    /// `here:3000 to dragonfly:3000` makes a local service available on the other device.
    /// A bare port refers to this device.
    /// `udp/53` selects UDP.
    /// Several rules may be given at once: `a:1 to 1 b:2 to 2`.
    Forward {
        /// The listening device listens on its network, not only on localhost.
        #[arg(long)]
        lan: bool,
        #[arg(required = true, num_args = 1..)]
        rule: Vec<String>,
    },
    /// Make `ssh <device>.rs.internal` (and scp, sftp, rsync, git, VS Code) reach your devices
    /// through RemoteSync.
    /// Writes ~/.ssh/remotesync.conf and includes it from ~/.ssh/config.
    SshConfig {
        /// Only print the entries.
        #[arg(long)]
        print: bool,
    },
    /// List your devices and your collaborators' devices.
    Devices {
        /// Seconds to listen for devices on the LAN first.
        #[arg(long, default_value_t = 2.0)]
        wait: f32,
        /// Only the devices reachable over SSH or tunnels: yours, and
        /// collaborators' devices that permit you access (as `rss list` shows).
        #[arg(long)]
        ssh: bool,
    },
    /// List a directory on one of your devices ("" lists its shares).
    Ls {
        device: String,
        #[arg(default_value = "")]
        path: String,
        /// Include hidden files.
        #[arg(short, long)]
        all: bool,
    },
    /// Search one of your devices' shared folders by name.
    Find {
        device: String,
        query: String,
        /// Only below this remote folder, for example "Home/Documents".
        #[arg(long = "in", default_value = "")]
        path: String,
        /// Include hidden files and folders.
        #[arg(short, long)]
        all: bool,
    },
    /// Send files or folders to a device by name, or to a collaborator as @login.
    /// For a collaborator, all their devices receive the offer, and the first to accept receives the files.
    /// `--to` applies only to your devices.
    Push {
        target: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Remote destination directory, for example "Home/Documents".
        #[arg(long)]
        to: Option<String>,
        /// Delete files in the destination that the source does not have.
        #[arg(long)]
        delete: bool,
        /// Override .gitignore rules.
        /// Ignored files are sent, and --delete also removes ignored files at the destination.
        #[arg(long)]
        include_ignored: bool,
    },
    /// Fetch files or folders from one of your devices.
    Pull {
        device: String,
        #[arg(required = true)]
        paths: Vec<String>,
        /// Local destination directory (default: current directory).
        #[arg(long)]
        to: Option<PathBuf>,
        /// Delete local files that the remote source does not have.
        #[arg(long)]
        delete: bool,
        /// Override .gitignore rules on both devices (see `push`).
        #[arg(long)]
        include_ignored: bool,
    },
    /// Send a chat message and/or attachments to a device, or to a person
    /// (@login, or "me" for all your devices).
    Msg {
        device: String,
        text: Option<String>,
        /// Attach a file (repeatable).
        #[arg(long)]
        file: Vec<PathBuf>,
    },
    /// Show recent chat history with a device.
    History {
        device: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show incoming offers waiting for an answer (daemon mode).
    Prompts,
    /// Accept a pending request.
    Accept {
        id: u64,
        /// Save here instead of the download folder.
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Check which of your devices and collaborators' devices are reachable.
    /// The app performs this check every minute.
    Sync,
    /// Download a file a collaborator offered in chat (see `history`).
    AcceptFile { device: String, message: String },
    /// Decline a file a collaborator offered in chat.
    DeclineFile { device: String, message: String },
    /// Decline a pending request.
    Reject { id: u64 },
    /// Manage the folders your other devices may browse and write to.
    Share {
        #[command(subcommand)]
        cmd: ShareCmd,
    },
    /// Manage streams: send a folder's files to a device as they appear, or
    /// keep the streams other devices send to this device.
    /// Shows the status by default.
    Stream {
        #[command(subcommand)]
        cmd: Option<StreamCmd>,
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
}

#[derive(Subcommand)]
enum TunnelCmd {
    /// Permit your other devices to tunnel to this device.
    /// Takes `on`, listening ports they connect to (`5432`, `udp/53`, `8000-8100`, `any`), then `incoming` and the ports they attach theirs to.
    Allow { what: Vec<String> },
    /// Revoke what `allow` permits.
    /// Takes `off`, ports, `incoming` and ports.
    Deny { what: Vec<String> },
    /// Show what is permitted on this device.
    Status,
    /// Manage the collaborators permitted on one of your user devices (`here` for this device).
    /// Without a command, lists who has access.
    Collaborators {
        device: String,
        #[command(subcommand)]
        cmd: Option<CollaboratorsCmd>,
    },
}

#[derive(Subcommand)]
enum CollaboratorsCmd {
    /// Permit a collaborator SSH access and access to the given ports,
    /// replacing any previous access.
    Add {
        /// Their GitHub login.
        login: String,
        /// Ports and ranges besides SSH: `5432,8000-8100,udp/53`.
        #[arg(long, default_value = "")]
        ports: String,
        /// Grant the ports only, without SSH.
        #[arg(long, requires = "ports")]
        no_ssh: bool,
    },
    /// Revoke a collaborator's access.
    Remove {
        /// Their GitHub login.
        login: String,
    },
}

#[derive(Subcommand)]
pub enum LoginScreenCmd {
    /// Enable it.
    /// Requires an administrator.
    On,
    /// Disable it.
    /// Requires the administrator who enabled it.
    Off,
    /// Show whether it is enabled, and for whom.
    Status,
    /// What the system unit runs (root).
    #[command(hide = true)]
    Helper,
}

#[derive(Subcommand)]
pub enum ServiceCmd {
    /// Run RemoteSync from boot, so that the device is always reachable.
    /// On Linux, this is a systemd service for the user.
    On,
    /// Stop running it from boot.
    Off,
    /// Show whether RemoteSync runs from boot, and whether it is running now.
    Status,
    /// What the service manager starts.
    #[command(hide = true)]
    Run,
    /// Windows, as an administrator (the installer, for everyone on the
    /// computer): installs or updates the service and starts it.
    #[command(hide = true)]
    Install,
    /// Windows, as an administrator (the uninstaller): gives every enrolled
    /// user's key back and removes the service.
    #[command(hide = true)]
    Uninstall,
    /// Windows, as an administrator, before installing over this copy: the
    /// service stops, and every node with it (the program file is in use
    /// while they run); installing starts it again.
    #[command(hide = true)]
    Stop,
    /// Windows: the service starts this user's RemoteSync now.
    #[command(hide = true)]
    Start,
}

#[derive(Subcommand)]
enum AutostartCmd {
    On,
    Off,
    Status,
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
    /// Install the `remotesync` command in Terminal, with completions and
    /// man pages (macOS only).
    /// Requires an administrator.
    /// `--remove` uninstalls it.
    Cli {
        #[arg(long)]
        remove: bool,
    },
}

/// A client's version line: the build (`build`: the binary's, see
/// build-support/commit.rs) and both protocols, e.g. `0.1.1 (4ba08bb) ·
/// device protocol 1.0 · server protocol 1.1`, or for a test build
/// `0.1.2-dev.3+g4a29770.dirty · …`.
pub fn version_text(build: &str) -> String {
    format!(
        "{build} · device protocol {} · server protocol {}",
        crate::protocol::PROTOCOL.current,
        remotesync_coord::proto::PROTOCOL.current
    )
}

/// Program entry point. `gui` runs the desktop UI when RemoteSync starts in
/// GUI mode (no subcommand, `gui`, or `send`). `build`: the build's version, for
/// `--version`.
pub fn main(gui: GuiRunner, build: &str) {
    main_with(Some(gui), build)
}

static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// This build's version, as `--version` shows it first.
pub fn build() -> &'static str {
    BUILD
        .get()
        .map_or(env!("CARGO_PKG_VERSION"), |b| b.as_str())
}

/// The headless client (`remotesync-cli`): every command except the
/// window ones. Without a command it prints help.
pub fn main_terminal(build: &str) {
    use clap::FromArgMatches;
    let _ = BUILD.set(build.to_string());
    if as_rss() {
        let _ = TERMINAL.set("remotesync".into());
        crate::rss::main(std::env::args_os().skip(1).collect());
    }
    // Named as it was run: `install.sh --cli` installs it as `remotesync`.
    let name = std::env::args_os()
        .next()
        .and_then(|a| {
            std::path::Path::new(&a)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .filter(|s| s.starts_with("remotesync"))
        .unwrap_or_else(|| "remotesync-cli".into());
    let _ = TERMINAL.set(name.clone());
    let cmd = terminal_command(&name);
    let matches = cmd.clone().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if cli.cmd.is_none() && cli.paths.is_empty() {
        let _ = cmd.clone().print_help();
        println!();
        return;
    }
    run_main(cli, None)
}

/// The headless client's name, when this is it (see [`main_terminal`]).
static TERMINAL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Whether this program is the headless client (`remotesync-cli`).
pub fn is_terminal_build() -> bool {
    TERMINAL.get().is_some()
}

fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| version_text(build()))
}

/// The app's commands (`remotesync`).
pub(crate) fn app_command() -> clap::Command {
    use clap::CommandFactory;
    Cli::command().version(version())
}

/// The headless client's commands, as `name`: the app's, less the
/// window ones.
fn terminal_command(name: &str) -> clap::Command {
    app_command()
        .name(name.to_string())
        .bin_name(name.to_string())
        .about("RemoteSync for the terminal: file transfer, folder synchronization and chat between your devices")
        .mut_arg("background", |a| a.hide(true))
        .mut_arg("paths", |a| a.hide(true))
        .mut_subcommand("gui", |c| c.hide(true))
        .mut_subcommand("send", |c| c.hide(true))
        .mut_subcommand("integrate", |c| c.hide(true))
        .mut_subcommand("autostart", |c| c.hide(true))
        .mut_subcommand("service", |c| {
            c.hide(false)
                .about("Run RemoteSync from boot, so that this device is always reachable")
        })
}

/// This program's commands, as it parses them.
fn own_command() -> clap::Command {
    match TERMINAL.get() {
        Some(name) => terminal_command(name),
        None => app_command(),
    }
}

fn main_with(gui: Option<GuiRunner>, build: &str) {
    use clap::FromArgMatches;
    let _ = BUILD.set(build.to_string());
    if as_rss() {
        crate::rss::main(std::env::args_os().skip(1).collect());
    }
    let matches = app_command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    run_main(cli, gui)
}

fn run_main(cli: Cli, gui: Option<GuiRunner>) {
    // Started through LaunchServices (`open --args …`), a command would
    // have RemoteSync's macOS privacy permissions rather than its caller's
    // (see `proof.rs`): only the app and the background agent start so.
    if crate::proof::launched_by_launchd()
        && !matches!(
            cli.cmd,
            None | Some(Cmd::Gui) | Some(Cmd::Send { .. }) | Some(Cmd::Daemon { .. })
        )
    {
        eprintln!("remotesync: commands must be run from a terminal");
        std::process::exit(2);
    }
    BACKGROUND.store(cli.background, std::sync::atomic::Ordering::Relaxed);
    let gui_mode = matches!(cli.cmd, None | Some(Cmd::Gui) | Some(Cmd::Send { .. }));
    // The service's parts: no terminal, and their log where SYSTEM keeps it.
    let system = matches!(cli.cmd, Some(Cmd::Service { .. }) | Some(Cmd::Agent))
        || matches!(
            cli.cmd,
            Some(Cmd::LoginScreen {
                cmd: LoginScreenCmd::Helper
            })
        );
    if !gui_mode && !system {
        attach_console();
    }
    // ssh shows a ProxyCommand's stderr: only what matters there. And
    // rss (which runs its commands through `run_args`) is a plain tool.
    let quiet = matches!(
        cli.cmd,
        Some(Cmd::Tunnel {
            device: Some(_),
            ..
        }) | Some(Cmd::Rss { .. })
    ) || crate::term::ARGS.get().is_some();
    let mut logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(if quiet {
            "warn"
        } else {
            "remotesync_core=info,remotesync=info"
        }));
    logger.format_target(false);
    // The app and daemon also log to a file: a GUI app's stderr goes
    // nowhere, and transfer failures need a record after the fact.
    let daemon = matches!(cli.cmd, Some(Cmd::Daemon { .. }));
    if (gui_mode || daemon)
        && let Some(file) = open_log_file(&config::home_dir())
    {
        logger.target(env_logger::Target::Pipe(Box::new(Tee(file))));
    }
    #[cfg(windows)]
    if system
        // Not a user's own `service` command: the folder is the service's.
        && crate::signin::elevated()
        && let Ok(dir) = crate::winservice::make_data_dir()
        && let Some(file) = open_log_file(&dir)
    {
        logger.target(env_logger::Target::Pipe(Box::new(file)));
    }
    // Already set when `remotesync rss …` runs a command through here.
    let _ = logger.try_init();

    if let Err(e) = run(cli, gui) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Logs to `file` in `home`, besides stderr: for a program of the app's own
/// that runs beside it (remote desktop's viewer).
pub fn log_to(home: &std::path::Path, file: &str) {
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("remotesync_core=info,remotesync=info"),
    );
    logger.format_target(false);
    if let Some(file) = open_log(home, file) {
        logger.target(env_logger::Target::Pipe(Box::new(Tee(file))));
    }
    let _ = logger.try_init();
}

pub const LOG_FILE: &str = "remotesync.log";
/// Size at which the log is rotated (to `remotesync.log.1`) at start-up.
const LOG_MAX: u64 = 4 * 1024 * 1024;

fn open_log_file(home: &std::path::Path) -> Option<std::fs::File> {
    open_log(home, LOG_FILE)
}

fn open_log(home: &std::path::Path, name: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(home).ok()?;
    let path = home.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(&path, home.join(format!("{name}.1")));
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
/// have to attach to the parent terminal to print anything (the desktop
/// crate's commands too).
pub fn attach_console() {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
}

/// The account's devices, as (name, short ID, platform): from the running
/// RemoteSync, or else from the account server (a second).
pub(crate) fn account_devices() -> Result<Vec<(String, String, String)>> {
    let home = config::home_dir();
    let from_list = |devices: &serde_json::Value| -> Vec<(String, String, String)> {
        devices
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| {
                let s = |k: &str| d[k].as_str().unwrap_or_default().to_string();
                (s("name"), s("shortId"), s("platform"))
            })
            .collect()
    };
    if let Ok(state) =
        crate::api::client::Remote::new(&home).call("get_state", serde_json::json!({}))
    {
        return Ok(from_list(&state["account"]["devices"]));
    }
    let rt = runtime()?;
    let node = Node::new(home, rt.handle().clone())?;
    if node.config.locked().account.is_none() {
        bail!("not signed in (rss auth login)");
    }
    node.account.locked().passive = true;
    rt.block_on(async {
        node.start_account();
        node.account_ready(Duration::from_secs(10)).await;
        let devices = crate::api::dto::account(&node).devices;
        node.close_account().await;
        Ok(devices
            .into_iter()
            .map(|d| (d.name, d.short_id, d.platform))
            .collect())
    })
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
        Some(Cmd::Daemon {
            port,
            no_advertise,
            service,
            identity_stdin,
        }) => {
            AS_SERVICE.store(service, std::sync::atomic::Ordering::Relaxed);
            if identity_stdin {
                let identity = read_identity(std::io::stdin().lock())?;
                let _ = crate::node::PROVIDED_IDENTITY.set(identity);
            }
            run_primary(home, Vec::new(), None, port, !no_advertise)
        }
        Some(Cmd::Service {
            cmd: c @ (ServiceCmd::On | ServiceCmd::Off | ServiceCmd::Status),
        }) => {
            println!(
                "{}",
                match c {
                    ServiceCmd::On => crate::cliservice::on()?,
                    ServiceCmd::Off => crate::cliservice::off()?,
                    _ => crate::cliservice::status()?,
                }
            );
            Ok(())
        }
        #[cfg(windows)]
        Some(Cmd::Service { cmd }) => crate::winservice::command(cmd),
        #[cfg(windows)]
        Some(Cmd::Agent) => match crate::desktop::part() {
            Some(p) => p.run_agent(),
            None => Err(anyhow::anyhow!("no console agent in this build")),
        },
        #[cfg(target_os = "linux")]
        Some(Cmd::LoginScreen { cmd }) => {
            match cmd {
                LoginScreenCmd::On => println!("{}", crate::loginscreen::on()?),
                LoginScreenCmd::Off => println!("{}", crate::loginscreen::off()?),
                LoginScreenCmd::Status => println!("{}", crate::loginscreen::status()),
                LoginScreenCmd::Helper => match crate::desktop::part() {
                    Some(p) => p.run_login_helper()?,
                    None => bail!("no login-screen helper in this build"),
                },
            }
            Ok(())
        }
        #[cfg(windows)]
        Some(Cmd::LoginScreen { cmd }) => {
            match cmd {
                LoginScreenCmd::On => println!("{}", crate::signin::on()?),
                LoginScreenCmd::Off => println!("{}", crate::signin::off()?),
                LoginScreenCmd::Status => println!("{}", crate::signin::status()),
                LoginScreenCmd::Helper => bail!("supported only on Linux"),
            }
            Ok(())
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Some(Cmd::LoginScreen { .. }) => bail!("supported only on Linux and Windows"),
        Some(Cmd::Rss { args }) => crate::rss::main(args),
        Some(Cmd::Completions { shell }) => {
            crate::docs::completions(own_command(), shell, &mut std::io::stdout());
            Ok(())
        }
        Some(Cmd::GenDocs { dir, app }) => {
            let cmd = if app { app_command() } else { own_command() };
            crate::docs::write_all(cmd, &dir)?;
            crate::docs::write_all(crate::rss::command(), &dir)
        }
        #[cfg(feature = "tui")]
        Some(Cmd::Tui) => crate::tui::run(&home),
        #[cfg(not(feature = "tui"))]
        Some(Cmd::Tui) => bail!("this build has no TUI"),
        #[cfg(not(windows))]
        Some(Cmd::Service { .. } | Cmd::Agent) => bail!("supported only on Windows"),
        Some(Cmd::Prompts) => {
            let resp = ipc::request(&home, &ipc::IpcRequest::Prompts)?
                .context("RemoteSync is not running")?;
            println!("{}", resp.message);
            Ok(())
        }
        Some(Cmd::Accept { id, to }) => answer(&home, id, true, to),
        Some(Cmd::Reject { id }) => answer(&home, id, false, None),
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
                IntegrateCmd::Install => {
                    println!("{}", integration::install()?);
                    // The installer runs this: rss in terminals too.
                    #[cfg(windows)]
                    match crate::wincli::install(&crate::fsutil::current_exe()?) {
                        Ok(s) if s.is_empty() => {}
                        Ok(s) => println!("{s}"),
                        Err(e) => eprintln!("rss: {e:#}"),
                    }
                }
                IntegrateCmd::Uninstall => {
                    println!("{}", integration::uninstall()?);
                    #[cfg(windows)]
                    match crate::wincli::uninstall(&crate::fsutil::current_exe()?) {
                        Ok(s) => println!("{s}"),
                        Err(e) => eprintln!("rss: {e:#}"),
                    }
                }
                IntegrateCmd::Cli { remove: false } => println!("{}", crate::cli_tool::install()?),
                IntegrateCmd::Cli { remove: true } => println!("{}", crate::cli_tool::remove()?),
            }
            Ok(())
        }
        // Through the running app or daemon when there is one (its live
        // connections); else this process reaches the device itself.
        Some(Cmd::Tunnel {
            cmd: None,
            device: Some(ref d),
            port: Some(p),
        }) if crate::tunnel::client::tunnel(&home, d, p)? => Ok(()),
        Some(Cmd::Forward { lan, ref rule })
            if crate::tunnel::client::forward(
                &home,
                crate::tunnel::parse_rules(rule, lan, |d| Ok(d.to_string()))?,
            )? =>
        {
            Ok(())
        }
        Some(mut cmd) => {
            // `account caps <device> -`: the standard input is this
            // process's, so it is read here, wherever the command runs.
            let mut stdin_text = None;
            if let Cmd::Account {
                cmd:
                    Some(AccountCmd::Caps {
                        json: Some(json), ..
                    }),
            } = &mut cmd
                && json.as_str() == "-"
            {
                let text = std::io::read_to_string(std::io::stdin())?;
                json.clone_from(&text);
                stdin_text = Some(text);
            }
            // Through the running app or daemon when there is one: its live
            // connections, and no second instance of this device.
            if in_session(&cmd)
                && let Some(code) = crate::term::run_in_session(&home, stdin_text)
            {
                std::process::exit(code);
            }
            let rt = runtime()?;
            let node = Node::new(home, rt.handle().clone())?;
            rt.block_on(async {
                let r = one_shot(node.clone(), cmd).await;
                node.close_account().await;
                r
            })
        }
    }
}

fn answer(home: &std::path::Path, id: u64, accept: bool, dest: Option<PathBuf>) -> Result<()> {
    let dest = dest.map(std::path::absolute).transpose()?;
    let proofs = crate::proof::make(&dest.iter().cloned().collect::<Vec<_>>());
    let req = ipc::IpcRequest::Answer {
        id,
        accept,
        dest,
        proofs,
    };
    let resp = ipc::request(home, &req)?.context("RemoteSync is not running")?;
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
    if gui.is_some() {
        await_service(&home);
    } else {
        crate::desktop::set_daemon();
    }
    let mut claim = claim_primary(&home);
    // The service (see `enroll.rs`) starting while the user's app still
    // runs RemoteSync itself: the app hands over (restarting as the
    // service's window), so wait for it rather than fail.
    if gui.is_none()
        && (std::env::var_os("INVOCATION_ID").is_some()
            || AS_SERVICE.load(std::sync::atomic::Ordering::Relaxed))
    {
        let mut said = false;
        let mut asked = std::time::Instant::now() - Duration::from_secs(60);
        while matches!(claim, ipc::Claim::Secondary)
            && crate::api::client::running(&home).as_deref() == Some("app")
        {
            if !std::mem::replace(&mut said, true) {
                log::info!("the app is running RemoteSync: waiting for it to hand over");
            }
            // Ask it to (now and then, in case it was busy starting).
            if asked.elapsed() >= Duration::from_secs(30) {
                asked = std::time::Instant::now();
                let _ = ipc::request(&home, &ipc::IpcRequest::HandOver);
            }
            std::thread::sleep(Duration::from_secs(2));
            claim = ipc::claim(&home);
        }
    }
    let listener = match claim {
        ipc::Claim::Primary(l) => Some(l),
        ipc::Claim::Secondary
            if gui.is_some() && crate::api::client::running(&home).as_deref() == Some("daemon") =>
        {
            // The user's daemon runs the engine: the app is its window.
            return match gui {
                Some(gui) => run_remote_gui(home, paths, gui),
                None => Ok(()),
            };
        }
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
        // Taken, but by something this can't talk to (another logon of this
        // user's, say): running a second RemoteSync for this device would
        // fight the first (keyboard and mouse, the port, chat history).
        ipc::Claim::Unavailable(e)
            if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            bail!("RemoteSync is already running for this user, but is not reachable ({e})");
        }
        ipc::Claim::Unavailable(e) => {
            log::warn!("single-instance socket unavailable ({e}); continuing without it");
            None
        }
    };

    crate::fsutil::raise_open_files();
    let rt = runtime()?;
    let node = Node::new(home, rt.handle().clone())?;
    if let Some(port) = port {
        // Persisted, so CLI commands sharing this home (which announce the
        // port when pairing) and later launches agree on it.
        node.config.locked().port = port;
        node.save_config()?;
    }
    // Headless: front ends (the app, later a TUI) follow along through
    // the control socket.
    let hub = gui
        .is_none()
        .then(|| crate::api::events::Hub::start(node.clone()));
    if let Some(l) = listener {
        ipc::serve(l, node.clone(), hub);
    }
    let port = rt.block_on(node.start_server())?;
    node.start_account();
    node.start_keyboard_mouse();
    node.start_tunnels();
    node.watch_power();
    node.watch_away();
    std::thread::spawn(crate::integration::ensure_switched_on);
    node.start_renames();
    node.start_guests();
    node.start_streams();
    node.keep_ssh_entries();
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
        gui(node.clone(), None)?;
        discovery::shutdown(&node);
        return Ok(());
    }

    // Headless: announce prompts on stderr; answer them with
    // `remotesync prompts` / `accept` / `reject` from another terminal.
    node.set_prompt_hook(|p| {
        eprintln!(
            "\n>>> [{}] {}\n    To answer, run: remotesync accept {} [--to DIR]   or   remotesync reject {}\n",
            p.id,
            ipc::describe_prompt(&p.kind),
            p.id,
            p.id
        );
    });
    rt.block_on(async {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        anyhow::Ok(())
    })?;
    // Streams' items in memory are kept on disk until they're sent.
    node.persist_streams();
    discovery::shutdown(&node);
    Ok(())
}

/// `rss`'s version line (the same program's).
pub(crate) fn version_line() -> &'static str {
    version()
}

/// Runs `remotesync ARGS…` (as `argv`, the program's name first) as if it
/// had been typed: for `rss`.
pub(crate) fn run_args(argv: Vec<String>) {
    use clap::FromArgMatches;
    let _ = crate::term::ARGS.set(argv.clone());
    let matches = own_command()
        .try_get_matches_from(argv)
        .unwrap_or_else(|e| e.exit());
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    run_main(cli, None)
}

/// Whether this program was run as `rss` (a link to it): then it's the
/// RemoteSync Shell (see `rss.rs`).
fn as_rss() -> bool {
    std::env::args_os().next().is_some_and(|a| {
        std::path::Path::new(&a)
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("rss"))
    })
}

/// `daemon --service`: see [`Cmd::Daemon`].
static AS_SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The certificate and key, in PEM one after the other, until the end of
/// `r` (see `daemon --identity-stdin`).
fn read_identity(mut r: impl std::io::Read) -> Result<remotesync_net::identity::Identity> {
    let mut text = String::new();
    r.read_to_string(&mut text)?;
    let at = text
        .find("-----BEGIN PRIVATE KEY-----")
        .context("no key on standard input")?;
    let (cert, key) = text.split_at(at);
    remotesync_net::identity::Identity::from_pem(cert, key)
}

/// When this user's RemoteSync runs as a service (see `enroll.rs`) that
/// hasn't come up yet (just enrolled, or starting at boot), the app waits
/// for it a little rather than run RemoteSync itself.
fn await_service(home: &std::path::Path) {
    // macOS: an agent from before (managed, or for another path) set up
    // for this copy first.
    #[cfg(target_os = "macos")]
    crate::enroll::migrate();
    let running = crate::api::client::running(home);
    // A daemon is there already; or another app is (a second launch, which
    // shows it). But not the app this one restarts from, still on its way
    // out as the service waits for it (turning the setting on).
    let restarting = std::env::var_os(RESTART_ENV).is_some();
    #[cfg(target_os = "macos")]
    if running.as_deref() == Some("daemon") {
        restart_older_agent(home);
    }
    if running.as_deref() == Some("daemon")
        || (running.is_some() && !restarting)
        || !crate::enroll::state().enabled
    {
        return;
    }
    log::info!("waiting for RemoteSync's service");
    // Windows: the service starts it now (it may have quit for an update).
    #[cfg(windows)]
    if let Err(e) = crate::winservice::ask_service(false) {
        log::warn!("starting RemoteSync's service: {e:#}");
    }
    for i in 0..40 {
        if crate::api::client::running(home).as_deref() == Some("daemon") {
            return;
        }
        // macOS: launchd may have lost the app (replaced by an update):
        // registered afresh, it starts the agent from this copy.
        #[cfg(target_os = "macos")]
        if i == 8 {
            log::info!("RemoteSync's service is not starting: registering it again");
            if let Err(e) = crate::enroll::repair() {
                log::warn!("registering RemoteSync's service again: {e:#}");
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = i;
        std::thread::sleep(Duration::from_millis(500));
    }
    log::warn!("RemoteSync's service did not start: running it here");
}

/// macOS: the background agent keeps running the program it started with
/// when the app is updated (the bundle is replaced). An older build is
/// asked to quit; launchd starts it again from the new bundle.
#[cfg(target_os = "macos")]
fn restart_older_agent(home: &std::path::Path) {
    let ours = version_line();
    let theirs = crate::api::client::build(home);
    if matches!(&theirs, Some(Ok(b)) if *b == ours) || theirs.is_none() {
        return;
    }
    log::info!("RemoteSync's background agent runs an older build: registering it again");
    // Not just asked to quit: launchd would start it again under the old
    // build's code requirement, and macOS kills it ("crashed"). Registered
    // again, it comes back from this build. Asked to quit as well, should
    // registering fail.
    if let Err(e) = crate::enroll::repair() {
        log::warn!("registering RemoteSync's service again: {e:#}");
        let _ = ipc::request(home, &ipc::IpcRequest::Quit);
    }
    // launchd may wait up to 10 s (its throttle) before starting it again.
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(500));
        if matches!(crate::api::client::build(home), Some(Ok(b)) if b == ours) {
            return;
        }
    }
    log::warn!("RemoteSync's background agent did not restart on this build");
}

/// The app as a window onto the user's daemon: engine commands and state
/// go through the control socket. Its own node isn't started (no network):
/// it's there for notifications and the window's own settings. One app per
/// home here too, with its own socket (`<home>/app`): another launch shows
/// it.
fn run_remote_gui(home: PathBuf, paths: Vec<PathBuf>, gui: GuiRunner) -> Result<()> {
    let app_home = home.join("app");
    let listener = match ipc::claim(&app_home) {
        ipc::Claim::Primary(l) => Some(l),
        ipc::Claim::Secondary => {
            if started_in_background() && paths.is_empty() {
                return Ok(());
            }
            let req = if paths.is_empty() {
                ipc::IpcRequest::Show
            } else {
                ipc::IpcRequest::Send { paths }
            };
            ipc::request(&app_home, &req)?;
            return Ok(());
        }
        ipc::Claim::Unavailable(e) => {
            log::warn!("app socket unavailable ({e}); continuing without it");
            None
        }
    };
    log::info!("RemoteSync runs as a daemon here: the app shows it");
    let rt = runtime()?;
    // The window's own node never connects as this device: where the
    // Windows service holds the device's key, it gets a stand-in.
    crate::node::WINDOW_ONLY.store(true, std::sync::atomic::Ordering::Relaxed);
    if remotesync_net::identity::Identity::held(&home) {
        let _ =
            crate::node::PROVIDED_IDENTITY.set(remotesync_net::identity::Identity::ephemeral()?);
    }
    let node = Node::new(home.clone(), rt.handle().clone())?;
    if let Some(l) = listener {
        ipc::serve_app(l, node.clone());
    }
    autostart::refresh();
    if !paths.is_empty() {
        node.push_ui_event(node::UiEvent::Send(paths));
    }
    gui(node, Some(crate::api::client::Remote::new(&home)))
}

/// Set on the process the app starts when it restarts itself (after an
/// identity import): the old instance may still hold the socket briefly.
pub const RESTART_ENV: &str = "REMOTESYNC_RESTARTED";

fn claim_primary(home: &std::path::Path) -> ipc::Claim {
    let mut claim = ipc::claim(home);
    if std::env::var_os(RESTART_ENV).is_some() {
        for _ in 0..50 {
            // Free now, or the service has it (the app is its window then).
            if !matches!(claim, ipc::Claim::Secondary)
                || crate::api::client::running(home).as_deref() == Some("daemon")
            {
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
            let question = format!("{} — accept? [y/N] ", ipc::describe_prompt(&p.kind));
            eprint!("{question}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            let answer = match line.trim().to_lowercase().as_str() {
                "y" | "yes" => Answer::Accept(None),
                _ => Answer::Reject,
            };
            if let Some(node) = weak.upgrade() {
                node.answer(p.id, answer);
            }
        });
    });
}

/// Turns a CLI argument into a target: a person ("@login", or "me"), or a
/// device by name or ID prefix (giving mDNS a moment to find it).
async fn resolve_target(node: &Arc<Node>, query: &str) -> Result<Target> {
    if (query.starts_with('@') || query.eq_ignore_ascii_case("me"))
        && let Some(p) = node.find_person(query)
    {
        return Ok(Target::Person(p));
    }
    let id = paired_id(node, query)?;
    wait_for(node, &id, 1.0).await;
    Ok(Target::Device(id))
}

async fn wait_for(node: &Arc<Node>, id: &str, secs: f32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f32(secs);
    while tokio::time::Instant::now() < deadline {
        if node.discovered.locked().contains_key(id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A chat message by ID or unambiguous ID prefix (as `history` shows).
fn chat_message(node: &Node, peer: &str, query: &str) -> Result<String> {
    let mut chat = node.chat.locked();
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
        Some(id) => Ok(id),
        None => bail!("no device matches {query:?} (see `remotesync devices`)"),
    }
}

/// The account of the collaborator `login` (`@` before it or not).
fn collaborator(node: &Node, login: &str) -> Result<u64> {
    let login = login.trim_start_matches('@');
    let cfg = node.config.locked();
    let me = cfg.account.as_ref().and_then(|a| a.id);
    cfg.people
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(login))
        .filter_map(|p| p.id.parse().ok())
        .find(|id| me != Some(*id))
        .ok_or_else(|| anyhow::anyhow!("@{login} is not one of your collaborators"))
}

async fn one_shot(node: Arc<Node>, cmd: Cmd) -> Result<()> {
    stdin_prompts(&node);
    let needs_discovery = matches!(
        cmd,
        Cmd::Devices { .. }
            | Cmd::Speedtest { .. }
            | Cmd::Ls { .. }
            | Cmd::Push { .. }
            | Cmd::Pull { .. }
            | Cmd::Msg { .. }
            | Cmd::Find { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Sync
            | Cmd::Tunnel {
                device: Some(_),
                ..
            }
            | Cmd::Tunnel {
                cmd: Some(TunnelCmd::Collaborators { .. }),
                ..
            }
            | Cmd::Forward { .. }
            | Cmd::Stream {
                cmd: Some(StreamCmd::Upload { .. }),
            }
    );
    if needs_discovery && let Err(e) = discovery::start(&node, None) {
        log::warn!("mDNS unavailable: {e:#}");
    }
    // Reach the account's devices anywhere, without standing in for the
    // running app (see `account::State::passive`). Except a standalone
    // `forward`: it runs only with no app or daemon here (else it goes
    // through them), and forwards to other devices need it reachable.
    node.account.locked().passive = !matches!(cmd, Cmd::Forward { .. });
    let needs_account =
        needs_discovery || matches!(cmd, Cmd::Account { .. } | Cmd::Logout | Cmd::Probe { .. });
    if needs_account && node.config.locked().account.is_some() {
        node.start_account();
        node.account_ready(Duration::from_secs(10)).await;
    }
    let is_msg = matches!(cmd, Cmd::Msg { .. });
    let changes_config = matches!(
        cmd,
        Cmd::Login { .. }
            | Cmd::Logout
            | Cmd::Account { .. }
            | Cmd::Share { .. }
            | Cmd::Stream {
                cmd: Some(
                    StreamCmd::Repository { .. }
                        | StreamCmd::Staging { .. }
                        | StreamCmd::Handover { .. }
                        | StreamCmd::Memory { .. }
                        | StreamCmd::Room { .. }
                        | StreamCmd::Rate { .. }
                        | StreamCmd::Watch { .. }
                        | StreamCmd::Unwatch { .. }
                ),
            }
            | Cmd::Msg { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Tunnel {
                cmd: Some(
                    TunnelCmd::Allow { .. }
                        | TunnelCmd::Deny { .. }
                        | TunnelCmd::Collaborators { .. }
                ),
                ..
            }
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

/// The commands the user's running RemoteSync runs for the CLI.
fn in_session(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Id
            | Cmd::Login { .. }
            | Cmd::Logout
            | Cmd::Probe { .. }
            | Cmd::Speedtest { .. }
            | Cmd::Account { .. }
            | Cmd::SshConfig { .. }
            | Cmd::Devices { .. }
            | Cmd::Ls { .. }
            | Cmd::Find { .. }
            | Cmd::Push { .. }
            | Cmd::Pull { .. }
            | Cmd::Msg { .. }
            | Cmd::History { .. }
            | Cmd::Sync
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Share { .. }
            | Cmd::Stream {
                cmd: None
                    | Some(
                        StreamCmd::Status
                            | StreamCmd::Repository { .. }
                            | StreamCmd::Staging { .. }
                            | StreamCmd::Handover { .. }
                            | StreamCmd::Memory { .. }
                            | StreamCmd::Room { .. }
                            | StreamCmd::Rate { .. }
                            | StreamCmd::Watch { .. }
                            | StreamCmd::Unwatch { .. }
                            | StreamCmd::Upload { .. }
                    ),
            }
            | Cmd::Tunnel { cmd: Some(_), .. }
    )
}

/// Runs a CLI's command (its arguments, as typed in `cwd`) on this running
/// node, its output streamed back over `conn` (see `term::run_in_session`).
pub(crate) fn serve_cli(
    node: Arc<Node>,
    conn: impl Write + Send + 'static,
    args: Vec<String>,
    cwd: PathBuf,
    proofs: crate::proof::Proofs,
) {
    let conn = std::sync::Mutex::new(conn);
    let send = Arc::new(move |line: &crate::term::CliLine| {
        let mut s = serde_json::to_string(line).unwrap_or_default();
        s.push('\n');
        conn.locked().write_all(s.as_bytes()).is_ok()
    });
    let fail = |msg: String, code: i32| {
        send(&crate::term::CliLine::Err(msg));
        send(&crate::term::CliLine::Exit(code));
    };
    if let Err(e) = crate::proof::check(&crate::proof::from_args(&args, &cwd), &proofs) {
        return fail(format!("error: {e}\n"), 1);
    }
    let cmd = match Cli::try_parse_from(&args) {
        Ok(Cli { cmd: Some(cmd), .. }) if in_session(&cmd) => cmd,
        Ok(_) => {
            return fail(
                "error: not a command RemoteSync runs for the CLI\n".into(),
                2,
            );
        }
        Err(e) => return fail(e.to_string(), 2),
    };
    // The command's name only: its arguments may hold a token.
    log::info!("CLI: {}", args.get(1).map_or("", String::as_str));
    let s = send.clone();
    let caller = Arc::new(crate::term::Caller::new(cwd, move |stream, text| {
        s(&match stream {
            crate::term::Stream::Out => crate::term::CliLine::Out(text.into()),
            crate::term::Stream::Err => crate::term::CliLine::Err(text.into()),
        })
    }));
    let r = node
        .rt
        .block_on(crate::term::scope(caller, one_shot_inner(&node, cmd)));
    match r {
        Ok(()) => {
            send(&crate::term::CliLine::Exit(0));
        }
        Err(e) => fail(format!("error: {e:#}\n"), 1),
    }
}

async fn one_shot_inner(node: &Arc<Node>, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Login {
            server,
            key,
            code,
            github_token,
        } => {
            use crate::account::SignInHow;
            let key = key.or_else(|| std::env::var("REMOTESYNC_ENROLL_KEY").ok());
            if key.is_some() && !is_terminal_build() {
                bail!(
                    "an enrollment key enrolls only a managed device (remotesync-cli); \
                     the app signs in through GitHub: remotesync login {server}"
                );
            }
            let how = match (key, github_token) {
                (Some(k), _) => SignInHow::Key(k),
                (None, Some(t)) => SignInHow::Token(t),
                (None, None) if code => SignInHow::Code,
                (None, None) => SignInHow::Browser,
            };
            node.sign_in_how(&server, how)?;
            crate::account_cli::wait_signed_in(node).await?;
            if is_terminal_build() && cfg!(target_os = "linux") && !crate::cliservice::enabled() {
                outln!("\nTo keep this device reachable from boot, run: remotesync service on");
            }
        }
        Cmd::Logout => {
            if node.config.locked().account.is_none() {
                outln!("Not signed in.");
            } else {
                node.sign_out();
                // Let the sign-out reach the server.
                tokio::time::sleep(Duration::from_millis(500)).await;
                outln!("Signed out.");
            }
        }
        Cmd::Account { cmd } => crate::account_cli::run(node, cmd).await?,
        Cmd::Probe { device, mb } => crate::account_cli::probe(node, &device, mb).await?,
        Cmd::Speedtest { device, mb } => {
            let id = paired_id(node, &device)?;
            wait_for(node, &id, 1.0).await;
            outln!(
                "Testing {}…",
                node.target_label(&Target::Device(id.clone()))
            );
            let shown = {
                let id = id.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        if let Some(p) = crate::speed::progress(&id) {
                            errp!("\r{:60}\r{}", "", crate::speed::progress_line(&p));
                        }
                    }
                })
            };
            let t = node.speed_test(&id, mb.max(1) << 20).await;
            shown.abort();
            errp!("\r{:60}\r", "");
            outln!("{}", crate::speed::report(&t?));
        }
        Cmd::Id => {
            let cfg = node.config.locked();
            outln!("name:  {}", cfg.name);
            outln!("id:    {} ({})", node.id(), identity::short_id(node.id()));
            outln!("port:  {}", cfg.port);
            outln!("home:  {}", node.home.display());
        }
        Cmd::Devices { wait, ssh } => {
            // A running session has found the LAN's devices already.
            if !crate::term::remote() {
                tokio::time::sleep(Duration::from_secs_f32(wait)).await;
            }
            let cfg = node.config.locked().clone();
            let me = cfg
                .account
                .as_ref()
                .and_then(|a| a.id)
                .map(|id| id.to_string());
            if cfg.account.is_none() {
                outln!("Not signed in (see `remotesync login`).");
            }
            let (waiting_here, waiting) = {
                use remotesync_coord::proto::DeviceStatus;
                let st = node.account.locked();
                (
                    st.me
                        .as_ref()
                        .is_some_and(|m| m.status == DeviceStatus::Pending),
                    st.devices
                        .iter()
                        .filter(|d| d.status == DeviceStatus::Pending)
                        .map(|d| d.name.clone())
                        .collect::<Vec<_>>(),
                )
            };
            if waiting_here {
                outln!(
                    "This device is waiting for approval. On one of your devices, approve it \
                     under Devices, or run `remotesync account approve \"{}\"`.",
                    node.name()
                );
                return Ok(());
            }
            for name in &waiting {
                outln!(
                    "{name} requests to join your account. If it is yours, run \
                     `remotesync account approve \"{name}\"`."
                );
            }
            // How a device is now, and how well that reaches its person
            // (the best of their devices stands for them).
            let state = |id: &str| -> (u8, String) {
                let lan = node.discovered.locked().contains_key(id);
                if node.device_asleep(id) {
                    (1, "sleeping".to_string())
                } else if lan || node.online_via_account(id) || node.is_reachable(id) {
                    let (rank, presence) = if node.device_cli(id) {
                        (2, "online")
                    } else if node.device_away(id) {
                        (3, "away")
                    } else {
                        (4, "active")
                    };
                    match if lan { Some("local") } else { node.path_to(id) } {
                        Some(path) => (rank, format!("{presence} · {path}")),
                        None => (rank, presence.to_string()),
                    }
                } else {
                    (0, "offline".to_string())
                }
            };
            let mut hidden = 0;
            for person in &cfg.people {
                let own = me.as_deref() == Some(person.id.as_str());
                if own {
                    outln!("Your devices:");
                    if person.devices.is_empty() {
                        outln!("  (none besides this one)");
                    }
                    for id in &person.devices {
                        let name = node.device_name(id).unwrap_or_default();
                        outln!("  {:<24} {}  {}", name, identity::short_id(id), state(id).1);
                    }
                    continue;
                }
                // A collaborator: their person, and only the devices that
                // let this one in (or, without --ssh, give it anything).
                let shown: Vec<(String, String)> = person
                    .devices
                    .iter()
                    .filter_map(|id| {
                        let name = cfg
                            .peer(id)
                            .map(|p| p.name.clone())
                            .filter(|n| !n.is_empty())?;
                        let access = cfg.collaborator_access(id);
                        if ssh && access.is_none() {
                            return None;
                        }
                        let what = match access {
                            Some(a) if a.ssh && !a.ports.is_empty() => {
                                format!("  SSH, ports {}", a.ports)
                            }
                            Some(a) if a.ssh => "  SSH".to_string(),
                            Some(a) => format!("  ports {}", a.ports),
                            None => String::new(),
                        };
                        Some((
                            id.clone(),
                            format!(
                                "  {:<24} {}  {}{what}",
                                format!("{name}@{}", person.name),
                                identity::short_id(id),
                                state(id).1
                            ),
                        ))
                    })
                    .collect();
                if ssh && shown.is_empty() {
                    hidden += 1;
                    continue;
                }
                let presence = person
                    .devices
                    .iter()
                    .map(|id| state(id))
                    .max_by_key(|(rank, _)| *rank)
                    .map_or("offline".to_string(), |(_, text)| {
                        text.split(" · ").next().unwrap_or_default().to_string()
                    });
                outln!("@{}: {presence}", person.name);
                for (_, line) in shown {
                    outln!("{line}");
                }
            }
            if hidden > 0 {
                outln!(
                    "{}: no device accessible to you (see `remotesync devices`)",
                    if hidden == 1 {
                        "1 collaborator".to_string()
                    } else {
                        format!("{hidden} collaborators")
                    }
                );
            }
        }
        Cmd::Tunnel { cmd: Some(c), .. } => match c {
            TunnelCmd::Allow { what } => outln!("{}", node.tunnel_settings(&what, true)?),
            TunnelCmd::Deny { what } => outln!("{}", node.tunnel_settings(&what, false)?),
            TunnelCmd::Status => outln!("{}", node.tunnel_status()),
            TunnelCmd::Collaborators { device, cmd } => {
                let id = if device == "here" {
                    node.id().to_string()
                } else {
                    paired_id(node, &device)?
                };
                let guests = match cmd {
                    None => node.device_guests(&id).await?,
                    Some(CollaboratorsCmd::Add {
                        login,
                        ports,
                        no_ssh,
                    }) => {
                        let account = collaborator(node, &login)?;
                        node.give_access(&id, account, !no_ssh, &ports).await?
                    }
                    Some(CollaboratorsCmd::Remove { login }) => {
                        node.remove_access(&id, collaborator(node, &login)?).await?
                    }
                };
                outln!("{}", crate::guests::guests_text(&guests));
            }
        },
        Cmd::Tunnel {
            cmd: None,
            device: Some(device),
            port: Some(port),
        } => {
            let id = paired_id(node, &device)?;
            crate::tunnel::client::tunnel_here(node, &id, port).await?;
        }
        Cmd::Tunnel { .. } => {
            bail!("usage: remotesync tunnel <device> <port>, or tunnel allow|deny|status")
        }
        Cmd::Forward { lan, rule } => {
            let rules = crate::tunnel::parse_rules(&rule, lan, |d| paired_id(node, d))?;
            crate::tunnel::client::forward_here(node, rules).await?;
        }
        Cmd::SshConfig { print } => outln!("{}", node.ssh_config(print)?),
        Cmd::Sync => {
            let peers: Vec<(String, String)> = node
                .config
                .locked()
                .peers
                .iter()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect();
            let before = node.config.locked().peers.len();
            for (id, name) in peers {
                match node.sync_with(&id).await {
                    Ok(()) => outln!("  {name:<24} {}  reachable", identity::short_id(&id)),
                    Err(e) => outln!(
                        "  {name:<24} {}  {}",
                        identity::short_id(&id),
                        node::describe_failure(&e, &name)
                    ),
                }
            }
            let after = node.config.locked().peers.len();
            if after != before {
                outln!("Devices: {before} → {after} after syncing.");
            }
        }
        Cmd::AcceptFile { device, message } => {
            let id = paired_id(node, &device)?;
            let msg = chat_message(node, &id, &message)?;
            wait_for(node, &id, 1.0).await;
            node.chat_accept(&id, &msg).await?;
            outln!("Downloaded.");
        }
        Cmd::DeclineFile { device, message } => {
            let id = paired_id(node, &device)?;
            let msg = chat_message(node, &id, &message)?;
            wait_for(node, &id, 1.0).await;
            node.chat_decline(&id, &msg).await?;
            outln!("Declined.");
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
                outln!("{size:>10}  {}{slash}", h.path);
            }
            if truncated {
                errln!("(stopped after {} matches)", hits.len());
            }
        }
        Cmd::Ls { device, path, all } => {
            let id = paired_id(node, &device)?;
            wait_for(node, &id, 1.0).await;
            for e in node
                .list(&id, &path)
                .await?
                .into_iter()
                .filter(|e| all || !e.hidden)
            {
                if e.is_dir {
                    outln!("{:>10}  {}/", "", e.name);
                } else {
                    outln!("{:>10}  {}", fsutil::human_bytes(e.size), e.name);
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
            let t = resolve_target(node, &target).await?;
            let paths = paths
                .into_iter()
                .map(crate::term::absolute)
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
            let dest = crate::term::absolute(to.unwrap_or_else(|| PathBuf::from(".")))?;
            let opts = node::SyncOpts {
                delete,
                include_ignored,
            };
            let transfer = node.start_pull(id, paths, dest, opts);
            report(&transfer).await?;
        }
        Cmd::Msg { device, text, file } => {
            // A person (all their devices) or one device.
            let person = node.find_person(&device).and_then(|id| {
                node.config
                    .locked()
                    .people
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.devices.clone())
            });
            let ids = match person {
                Some(ids) => ids,
                None => vec![paired_id(node, &device)?],
            };
            for id in &ids {
                wait_for(node, id, 1.0).await;
            }
            if text.is_none() && file.is_empty() {
                bail!("nothing to send: give a message, --file, or both");
            }
            if let Some(text) = text {
                node.chat_send_text(&ids, text);
            }
            let files = file
                .into_iter()
                .map(crate::term::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            if node.chat_send_files(&ids, files) > 0 {
                errln!("Skipped folders and missing files. Attachments must be files.");
            }
            // Wait for every queued message to be delivered or fail.
            let sending = |id: &String| {
                node.chat
                    .locked()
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
                for m in node.chat.locked().messages(id).iter().rev().take(16) {
                    if let chat::Status::Failed(e) = &m.status {
                        errln!("Not delivered to {name}: {} ({e})", m.preview());
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                bail!("{failed} message(s) not delivered");
            }
            outln!("Delivered.");
        }
        Cmd::History { device, limit } => {
            let id = paired_id(node, &device)?;
            let name = node.device_name(&id).unwrap_or_default();
            let msgs = node.chat.locked().messages(&id).clone();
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
                    chat::Status::Awaiting => "  [waiting for acceptance]".into(),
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
                outln!("{when}  {who}: {}{path}{status}", m.preview());
            }
        }
        Cmd::Share { cmd } => {
            {
                let mut cfg = node.config.locked();
                match cmd {
                    ShareCmd::List => {}
                    ShareCmd::Add {
                        name,
                        path,
                        read_only,
                    } => {
                        if name.contains('/') || name.is_empty() {
                            bail!("a share name must not be empty or contain '/'");
                        }
                        let path = crate::term::absolute(path)?;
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
                    outln!(
                        "{:<16} {} {}",
                        s.name,
                        s.path.display(),
                        if s.writable { "" } else { "(read-only)" }
                    );
                }
            }
            node.save_config()?;
        }
        Cmd::Stream {
            cmd:
                Some(StreamCmd::Upload {
                    device,
                    name,
                    folder,
                }),
        } => crate::stream::upload(node, &device, &name, folder).await?,
        Cmd::Stream { cmd } => crate::stream::cli(node, cmd.unwrap_or(StreamCmd::Status))?,
        Cmd::Gui
        | Cmd::Send { .. }
        | Cmd::Daemon { .. }
        | Cmd::Service { .. }
        | Cmd::Agent
        | Cmd::LoginScreen { .. }
        | Cmd::Tui
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. }
        | Cmd::Rss { .. }
        | Cmd::Prompts
        | Cmd::Accept { .. }
        | Cmd::Reject { .. }
        | Cmd::Integrate { .. }
        | Cmd::Autostart { .. } => bail!("handled before connecting"),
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
    // In the user's session for a CLI elsewhere: that CLI going away is its
    // Ctrl-C (checked below).
    let cancel = t.progress.clone();
    let local = !crate::term::remote();
    let ctrl_c = tokio::spawn(async move {
        if local && tokio::signal::ctrl_c().await.is_ok() {
            errln!("\nCancelling…");
            cancel
                .cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let _abort_on_return = AbortOnDrop(ctrl_c);
    loop {
        if crate::term::gone() {
            t.progress.cancelled.store(true, Relaxed);
        }
        match t.state() {
            node::TransferState::Waiting(msg) => {
                if msg != last_waiting {
                    errln!("{msg}");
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
                errp!(
                    "\r{:>5.1}%  {} / {}  {:>11}  ETA {:>7}  {}/{} files  {:<32.32}",
                    p.fraction() * 100.0,
                    fsutil::human_bytes(p.done_bytes.load(Relaxed)),
                    fsutil::human_bytes(p.total_bytes.load(Relaxed)),
                    rate,
                    eta,
                    p.done_files.load(Relaxed),
                    p.total_files.load(Relaxed),
                    p.current.locked()
                );
            }
            node::TransferState::Done(s) => {
                let avg = t
                    .progress
                    .average_rate()
                    .map(|r| format!(" at {}", fsutil::human_rate(r)))
                    .unwrap_or_default();
                errln!(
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
                errln!();
                bail!("{e}");
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
