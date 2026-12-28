//! The command line's commands and options. Their comments are its help text.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "remotesync",
    version,
    about = "File transfer and folder synchronization between your devices",
    args_conflicts_with_subcommands = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) cmd: Option<Cmd>,
    /// Files or folders to send (opens the send dialog).
    pub(super) paths: Vec<PathBuf>,
    /// Start in the tray without showing the window (used when starting
    /// at login).
    #[arg(long)]
    pub(super) background: bool,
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
pub(super) enum Cmd {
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
    /// Update RemoteSync to the latest release.
    /// Applies to the command-line program and to RemoteSync Host.
    /// The app is updated in its Settings.
    Update(Update),
    /// Start RemoteSync (in the tray, without its window) when you log in.
    Autostart {
        #[command(subcommand)]
        cmd: AutostartCmd,
    },
}

#[derive(clap::Args)]
pub(crate) struct Update {
    /// Only show whether an update is available, and its release notes.
    #[arg(long)]
    pub(crate) check: bool,
    /// Install the update without asking for confirmation.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Install updates automatically at night (`on` or `off`, the default), or show the setting (`status`).
    /// An update waits until transfers, remote desktop sessions and SSH connections end.
    /// Requires an administrator.
    #[arg(long, value_name = "SETTING", value_parser = ["on", "off", "status"], conflicts_with_all = ["check", "yes"])]
    pub(crate) automatic: Option<String>,
    /// What the system's schedule runs.
    #[arg(long, hide = true, conflicts_with_all = ["check", "yes", "automatic"])]
    pub(crate) scheduled: bool,
    /// What a restart would interrupt here, for `--scheduled`.
    #[arg(long, hide = true)]
    pub(crate) busy: bool,
}

#[derive(Subcommand)]
pub(super) enum TunnelCmd {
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
pub(super) enum CollaboratorsCmd {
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
pub(super) enum AutostartCmd {
    On,
    Off,
    Status,
}

#[derive(Subcommand)]
pub(super) enum ShareCmd {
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
pub(super) enum IntegrateCmd {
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
