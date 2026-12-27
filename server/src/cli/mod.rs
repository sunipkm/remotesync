//! The command line: its commands, and what running them on the running
//! server and on its database share.

#[cfg(unix)]
mod running;
pub mod stopped;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use remotesync_coord::proto::Role;

#[cfg(unix)]
pub use running::through_server;

/// `--version`: release, commit and protocol.
pub static VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(remotesync_server::version_text);

#[derive(Parser)]
#[command(version = VERSION.as_str(), about = "RemoteSync coordination server and relay")]
pub struct Cli {
    /// Configuration file.
    #[arg(short, long, default_value = "/etc/remotesync/server.toml")]
    pub config: PathBuf,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Run the server.
    Serve,
    /// Print completions for a shell.
    /// For bash or zsh, run `source <(remotesync-server completions zsh)`.
    /// For fish, run `remotesync-server completions fish | source`.
    /// The .deb package installs them.
    Completions { shell: clap_complete::Shell },
    /// Write man pages and completion scripts into DIR (used by the .deb
    /// package).
    #[command(hide = true)]
    GenDocs { dir: PathBuf },
    /// Configure this server after installing the .deb package, then open
    /// the administration TUI.
    Setup,
    /// Open the administration TUI of the running server: accounts,
    /// devices, connections and the log.
    Tui {
        /// The administration socket (default: `admin_socket` in the
        /// configuration file).
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List accounts and their device counts.
    Accounts,
    /// List an account's devices: ID, name, state, platform, and how each
    /// device signed in (user or managed).
    /// "(assumed)" marks a device for which this was not recorded.
    Devices { login: String },
    /// Record how a device signed in, for a device registered before this
    /// was recorded.
    /// `devices` shows such a device as assumed.
    Device {
        #[command(subcommand)]
        cmd: DeviceCmd,
    },
    /// End every session of an account.
    /// The account's devices must sign in again.
    Revoke { login: String },
    /// Delete an account, its devices and contacts.
    DeleteAccount { login: String },
    /// Delete an account and reject it from then on.
    /// The ban applies to the GitHub ID, so renaming the GitHub account does
    /// not lift it.
    Ban { login: String },
    /// Lift a ban, by login or ID as `bans` lists them.
    Unban { login: String },
    /// List banned accounts.
    Bans,
    /// Make an account one of the server's Owners.
    /// An Owner is an Admin of every organization, is shown with the Admin
    /// badge as the person to contact, and cannot be blocked.
    /// `--remove` revokes the Owner status.
    #[command(alias = "tag-admin")]
    Owner {
        login: String,
        #[arg(long)]
        remove: bool,
    },
    /// Install the latest release.
    /// Requires root: `sudo remotesync-server update`.
    Update {
        /// Only report whether a newer release exists.
        #[arg(long)]
        check: bool,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Show traffic, connections and load as hourly totals, without account
    /// or device names.
    Stats {
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a service account.
    /// A service account is intended for machines, such as instruments or a
    /// NAS, that sign in only with enrollment keys and never through GitHub.
    Service { name: String },
    /// Replace the Capability Signing Key (CSK).
    /// The previous key vouches for the new one, so devices accept it.
    /// The new key takes effect at the next restart.
    RotateCapsKey,
    /// Manage enrollment keys.
    /// Each key signs in one device of an account, with a role.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Manage the GitHub organizations whose members may sign in.
    /// Without any organization, any GitHub user may sign in.
    Org {
        #[command(subcommand)]
        cmd: OrgCmd,
    },
    /// Store a GitHub token, read from standard input, for looking up invited
    /// people who have not signed in.
    /// The server uses it when the inviter's token cannot be used.
    /// `--remove` deletes it.
    GithubToken {
        #[arg(long)]
        remove: bool,
    },
    /// Copy the current database into backups/ in the database's directory.
    /// The server continues running.
    Backup {
        /// Keep only the newest N backups.
        #[arg(long)]
        keep: Option<usize>,
    },
}

#[derive(Subcommand)]
pub enum OrgCmd {
    /// List the organizations, with the accounts recorded as their members.
    List,
    /// Add an organization by its GitHub login.
    /// Its members may then sign in.
    Add { login: String },
    /// Remove an organization.
    /// Accounts left without any membership are signed out.
    Remove {
        login: String,
        /// Confirm the removal.
        #[arg(long)]
        yes: bool,
    },
    /// Check every account's membership of an organization now.
    /// Use it after the organization's owners approve the app, or after
    /// people join or leave the organization on GitHub.
    /// The organization's token, roles and settings are kept.
    Check { login: String },
    /// Store the token used to invite members to an organization from the
    /// app, read from standard input.
    /// It must be a fine-grained token of one of the organization's owners,
    /// with the organization's Members permission (write).
    /// `--remove` deletes it.
    Token {
        login: String,
        #[arg(long)]
        remove: bool,
    },
    /// Give a member a role in an organization: admin (settings, roles and
    /// invitations), inviter (invitations without vetting), or none.
    Role {
        org: String,
        login: String,
        #[arg(value_parser = ["admin", "inviter", "none"])]
        role: String,
    },
}

/// `admin`, `inviter` or `none`, as `org role` takes it.
pub fn org_role(s: &str) -> Option<remotesync_coord::proto::OrgRole> {
    match s {
        "admin" => Some(remotesync_coord::proto::OrgRole::Admin),
        "inviter" => Some(remotesync_coord::proto::OrgRole::Inviter),
        _ => None,
    }
}

/// The token `org token` reads from the standard input.
#[cfg(unix)]
pub fn read_token() -> Result<String> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        println!("Paste the token, then press Enter:");
    }
    let mut token = String::new();
    std::io::stdin().read_line(&mut token)?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("no token given");
    }
    Ok(token)
}

#[derive(Subcommand)]
pub enum DeviceCmd {
    /// Record the device as a managed device, signed in with an enrollment
    /// key.
    /// A managed device does not act for the account's person, and does not
    /// manage keys, devices, capabilities or collaborators.
    Managed {
        /// The device's ID, or its beginning, as `devices` lists it.
        device: String,
    },
    /// Record the device as a user device, signed in through GitHub as the
    /// account's person.
    User {
        /// The device's ID, or its beginning, as `devices` lists it.
        device: String,
    },
}

impl DeviceCmd {
    pub fn parts(&self) -> (&str, bool) {
        match self {
            DeviceCmd::Managed { device } => (device, true),
            DeviceCmd::User { device } => (device, false),
        }
    }
}

/// The one device whose ID begins with `id` (at least 8 hex digits).
pub fn device_key<'a>(keys: impl Iterator<Item = &'a str>, id: &str) -> Result<String> {
    let id = id.to_ascii_lowercase();
    if id.len() < 8 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("give at least the first 8 hex digits of the device's ID, as `devices` lists it");
    }
    let mut found = keys.filter(|k| k.starts_with(&id));
    match (found.next(), found.next()) {
        (Some(k), None) => Ok(k.to_string()),
        (Some(_), Some(_)) => bail!("more than one device's ID begins with {id}"),
        (None, _) => bail!("no device's ID begins with {id}"),
    }
}

#[derive(Subcommand)]
pub enum KeyCmd {
    /// Create a key for an account, given by login, service account name or
    /// ID.
    /// The key is shown once.
    Create {
        account: String,
        /// The key's name, unique among the account's keys (at least 6
        /// characters).
        #[arg(long)]
        name: String,
        /// Hours until the key expires; 0 keeps it until it is used or revoked.
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// What the device may do: sender, receiver or both.
        #[arg(long, default_value = "both")]
        role: Role,
        /// The device enrolls and configures a fleet of devices (Manage),
        /// such as a NASd system and its instruments.
        /// Includes Stream In.
        #[arg(long)]
        manage: bool,
    },
    /// List an account's live keys.
    List { account: String },
    /// Revoke a key by fingerprint (1F2E-3D4C) or name.
    Revoke { account: String, key: String },
}

impl KeyCmd {
    pub fn account(&self) -> &str {
        match self {
            KeyCmd::Create { account, .. }
            | KeyCmd::List { account }
            | KeyCmd::Revoke { account, .. } => account,
        }
    }

    // Through the running server's admin socket (Unix only).
    #[cfg(unix)]
    pub fn request(&self, account: u64) -> remotesync_server::admin::Request {
        use remotesync_server::admin::Request;
        match self {
            KeyCmd::Create {
                name,
                hours,
                role,
                manage,
                ..
            } => Request::CreateKey {
                account,
                name: name.clone(),
                hours: *hours,
                role: *role,
                manage: *manage,
            },
            KeyCmd::List { .. } => Request::Keys { account },
            KeyCmd::Revoke { key, .. } => Request::RevokeKey {
                account,
                key: key.clone(),
            },
        }
    }
}

#[cfg(not(unix))]
pub fn through_server(_: &remotesync_server::config::Config, _: &Cmd) -> Result<Option<()>> {
    Ok(None)
}

/// A banned account by its login when banned, or its ID.
pub fn banned_id(bans: &[remotesync_server::db::Ban], which: &str) -> Result<u64> {
    let which = which.trim().trim_start_matches('@');
    bans.iter()
        .find(|b| b.id.to_string() == which || b.login.eq_ignore_ascii_case(which))
        .map(|b| b.id)
        .ok_or_else(|| anyhow::anyhow!("@{which} is not banned"))
}

pub fn print_bans(bans: &[remotesync_server::db::Ban]) {
    if bans.is_empty() {
        println!("No banned accounts.");
    }
    for b in bans {
        let days = (remotesync_server::db::now_ms() - b.at_ms).max(0) / 86_400_000;
        println!("@{:<24} {:>16}  banned {days} day(s) ago", b.login, b.id);
    }
}

/// Into `dir`: `man/remotesync-server.1` and one page per visible command,
/// and `completions/` for bash, zsh, fish and PowerShell.
pub fn gen_docs(dir: &std::path::Path) -> Result<()> {
    use clap_complete::Shell;
    let mut cmd = <Cli as clap::CommandFactory>::command();
    cmd.build();
    let man = dir.join("man");
    std::fs::create_dir_all(&man)?;
    fn pages(cmd: &clap::Command, title: &str, dir: &std::path::Path) -> Result<()> {
        let mut f = std::fs::File::create(dir.join(format!("{title}.1")))?;
        clap_mangen::Man::new(cmd.clone().name(title.to_string())).render(&mut f)?;
        for sub in cmd.get_subcommands() {
            if !sub.is_hide_set() && sub.get_name() != "help" {
                pages(sub, &format!("{title}-{}", sub.get_name()), dir)?;
            }
        }
        Ok(())
    }
    pages(&cmd, "remotesync-server", &man)?;
    let comp = dir.join("completions");
    std::fs::create_dir_all(&comp)?;
    for (shell, file) in [
        (Shell::Bash, "remotesync-server.bash"),
        (Shell::Zsh, "_remotesync-server"),
        (Shell::Fish, "remotesync-server.fish"),
        (Shell::PowerShell, "remotesync-server.ps1"),
    ] {
        let mut f = std::fs::File::create(comp.join(file))?;
        clap_complete::generate(shell, &mut cmd.clone(), "remotesync-server", &mut f);
    }
    Ok(())
}
