//! `remotesync-server`: the coordination server and relay.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use remotesync_coord::proto::Role;
use remotesync_server::{App, auth, config::Config, db::Db};

/// `--version`: release, commit and protocol.
static VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(remotesync_server::version_text);

#[derive(Parser)]
#[command(version = VERSION.as_str(), about = "RemoteSync coordination server and relay")]
struct Cli {
    /// Configuration file.
    #[arg(short, long, default_value = "/etc/remotesync/server.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
enum OrgCmd {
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
fn org_role(s: &str) -> Option<remotesync_coord::proto::OrgRole> {
    match s {
        "admin" => Some(remotesync_coord::proto::OrgRole::Admin),
        "inviter" => Some(remotesync_coord::proto::OrgRole::Inviter),
        _ => None,
    }
}

/// The token `org token` reads from the standard input.
#[cfg(unix)]
fn read_token() -> Result<String> {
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
enum DeviceCmd {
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
    fn parts(&self) -> (&str, bool) {
        match self {
            DeviceCmd::Managed { device } => (device, true),
            DeviceCmd::User { device } => (device, false),
        }
    }
}

/// The one device whose ID begins with `id` (at least 8 hex digits).
fn device_key<'a>(keys: impl Iterator<Item = &'a str>, id: &str) -> Result<String> {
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
enum KeyCmd {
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
    fn account(&self) -> &str {
        match self {
            KeyCmd::Create { account, .. }
            | KeyCmd::List { account }
            | KeyCmd::Revoke { account, .. } => account,
        }
    }

    // Through the running server's admin socket (Unix only).
    #[cfg(unix)]
    fn request(&self, account: u64) -> remotesync_server::admin::Request {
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match &cli.cmd {
        Cmd::Completions { shell } => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            let mut buf = Vec::new();
            clap_complete::generate(*shell, &mut cmd, "remotesync-server", &mut buf);
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &buf);
            return Ok(());
        }
        Cmd::GenDocs { dir } => return gen_docs(dir),
        _ => {}
    }
    if let Cmd::Tui { socket } = &cli.cmd {
        // The config is only needed for the socket's path.
        let socket = match socket {
            Some(s) => s.clone(),
            None => Config::load(&cli.config)
                .ok()
                .and_then(|c| c.admin_socket)
                .unwrap_or_else(|| remotesync_server::admin::DEFAULT_SOCKET.into()),
        };
        return tui(&socket);
    }
    if let Cmd::Setup = cli.cmd {
        return setup(&cli.config);
    }
    remotesync_server::logbuf::init("remotesync_server=info,iroh_relay=warn");
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = Config::load(&cli.config)?;
    if let Cmd::GithubToken { remove } = cli.cmd {
        let gh = cfg
            .github
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("this server has no [github] section"))?;
        #[cfg(unix)]
        return remotesync_server::setup::github_token(gh, remove);
        #[cfg(not(unix))]
        {
            let _ = (gh, remove);
            anyhow::bail!("storing a GitHub token requires a Unix server");
        }
    }
    if let Cmd::Update { check, yes } = cli.cmd {
        return tokio::runtime::Runtime::new()?.block_on(remotesync_server::update::run(
            &cfg.releases,
            check,
            yes,
        ));
    }
    if let Cmd::Serve = cli.cmd {
        let db = Db::open(&cfg.database)?;
        return serve(cfg, db);
    }
    // The database is the running server's alone: ask it, through its
    // admin socket; open the database only when it isn't running.
    if let Some(done) = through_server(&cfg, &cli.cmd)? {
        return Ok(done);
    }
    let db = Db::open(&cfg.database)?;
    match cli.cmd {
        Cmd::Serve
        | Cmd::Tui { .. }
        | Cmd::Setup
        | Cmd::Update { .. }
        | Cmd::GithubToken { .. }
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. } => {
            bail!("handled before opening the database")
        }
        Cmd::Accounts => {
            for (a, n) in db.accounts()? {
                let tag = if a.owner { "  owner" } else { "" };
                println!("@{:<24} {:>16}  {n} device(s){tag}", a.login, a.id);
            }
        }
        Cmd::Devices { login } => {
            let a = find(&db, &login)?;
            for d in db.devices(a.id)? {
                println!(
                    "{}  {:<24} {:<16} {}",
                    remotesync_server::short(&d.key, 16),
                    d.name,
                    d.platform,
                    db.device_kind(&d.key).unwrap_or_default()
                );
            }
        }
        Cmd::Device { cmd } => {
            let (id, managed) = cmd.parts();
            let mut keys = Vec::new();
            for (a, _) in db.accounts()? {
                keys.extend(db.devices(a.id)?.into_iter().map(|d| d.key));
            }
            let key = device_key(keys.iter().map(String::as_str), id)?;
            let (_, name) = db.set_device_user(&key, !managed)?;
            let kind = if managed { "managed" } else { "user" };
            println!("{name} is recorded as a {kind} device (the server is not running).");
        }
        Cmd::Revoke { login } => {
            let a = find(&db, &login)?;
            db.delete_sessions_of_account(a.id)?;
            db.delete_keys_of_account(a.id)?;
            println!("Signed out @{} (the server is not running).", a.login);
        }
        Cmd::DeleteAccount { login } => {
            let a = find(&db, &login)?;
            db.delete_account(a.id)?;
            println!("Deleted @{} (the server is not running).", a.login);
        }
        Cmd::Stats { json } => {
            let stats =
                remotesync_server::stats::Stats::new(db.stats_hours()?, db.stats_earlier()?);
            let view = stats.view(0, remotesync_server::stats::system(&cfg.database));
            if json {
                println!("{}", serde_json::to_string_pretty(&view)?);
            } else {
                print!("{}", remotesync_server::stats::report(&view, false));
            }
        }
        Cmd::Backup { keep } => {
            let b = db.backup_into(&remotesync_server::db::backups_dir(&cfg.database), keep)?;
            println!("{}", remotesync_server::app::backup_message(&b));
        }
        Cmd::Ban { login } => {
            let a = find(&db, &login)?;
            db.delete_account(a.id)?;
            db.ban(a.id, &a.login)?;
            println!("Banned @{} (the server is not running).", a.login);
        }
        Cmd::Unban { login } => {
            let id = banned_id(&db.bans()?, &login)?;
            db.unban(id)?;
            println!("Lifted the ban on account {id}.");
        }
        Cmd::Bans => print_bans(&db.bans()?),
        Cmd::RotateCapsKey => {
            let key = db.rotate_caps_key()?;
            println!(
                "New Capability Signing Key: {}…, vouched for by the previous key (the server is not running).",
                remotesync_server::short(&key, 16)
            );
        }
        Cmd::Owner { login, remove } => {
            let a = db.set_owner(find(&db, &login)?.id, !remove)?;
            println!(
                "@{} is {} (the server is not running).",
                a.login,
                if remove {
                    "no longer an Owner"
                } else {
                    "one of the server's Owners"
                }
            );
        }
        Cmd::Service { name } => {
            let a = db.create_service_account(&name)?;
            println!("Created service account @{} (ID {})", a.login, a.id);
        }
        Cmd::Org { cmd } => match cmd {
            OrgCmd::List => {
                let orgs = db.orgs()?;
                let members = db.org_members()?;
                if orgs.is_empty() {
                    println!("No organization recorded (the server is not running).");
                }
                for o in orgs {
                    let n = members.get(&o.id).copied().unwrap_or(0);
                    println!("{:<24} {:>20}  {n} member(s)", o.login, o.id);
                }
            }
            OrgCmd::Add { .. } => {
                bail!("adding an organization requires a GitHub lookup: start the server first")
            }
            OrgCmd::Token { .. } => {
                bail!("a token is checked with GitHub: start the server first")
            }
            OrgCmd::Check { .. } => {
                bail!("memberships are checked with GitHub: start the server first")
            }
            OrgCmd::Role { org, login, role } => {
                let o = db
                    .orgs()?
                    .into_iter()
                    .find(|o| o.login.eq_ignore_ascii_case(&org))
                    .ok_or_else(|| anyhow::anyhow!("no organization {org} recorded"))?;
                db.set_role(o.id, find(&db, &login)?.id, org_role(&role), 0)?;
                println!(
                    "@{login}: {role} of {} (the server is not running).",
                    o.login
                );
            }
            OrgCmd::Remove { login, yes } => {
                if !yes {
                    bail!(
                        "removing {login} signs out its members who have no other organization \
                         on this server: add --yes to confirm"
                    );
                }
                let org = db
                    .orgs()?
                    .into_iter()
                    .find(|o| o.login.eq_ignore_ascii_case(&login))
                    .ok_or_else(|| anyhow::anyhow!("no organization {login} recorded"))?;
                let members = db.remove_org(org.id)?;
                let mut ended = 0;
                if !db.orgs()?.is_empty() {
                    for account in members {
                        if db.memberships(account)?.is_empty() {
                            db.delete_sessions_of_account(account)?;
                            ended += 1;
                        }
                    }
                }
                println!(
                    "Removed {}; signed out {ended} account(s) without another organization \
                     (the server is not running).",
                    org.login
                );
            }
        },
        Cmd::Key { cmd } => {
            use remotesync_server::app;
            let id = find(&db, cmd.account())?.id;
            let out = match cmd {
                KeyCmd::Create {
                    name,
                    hours,
                    role,
                    manage,
                    ..
                } => app::issue_key(&db, &cfg.public_url, id, &name, hours, role, manage)?.message,
                KeyCmd::List { .. } => app::list_keys(&db, id)?,
                KeyCmd::Revoke { key, .. } => app::revoke_key(&db, id, &key)?,
            };
            println!("{out}");
        }
    }
    Ok(())
}

/// Runs an admin command through the running server (acting at once).
/// `None` when the server isn't running.
#[cfg(unix)]
fn through_server(cfg: &Config, cmd: &Cmd) -> Result<Option<()>> {
    use remotesync_server::admin::{Request, ask};
    let Some(sock) = &cfg.admin_socket else {
        return Ok(None);
    };
    let rt = tokio::runtime::Runtime::new()?;
    let Some((snap, _)) = rt.block_on(ask(sock, None))? else {
        return Ok(None);
    };
    let find = |login: &str| {
        let login = login.trim_start_matches('@');
        if let Some(a) = snap.accounts.iter().find(|a| a.id.to_string() == login) {
            return Ok(a.clone());
        }
        let mut named = snap
            .accounts
            .iter()
            .filter(|a| a.login.eq_ignore_ascii_case(login));
        match (named.next(), named.next()) {
            (Some(a), None) => Ok(a.clone()),
            (Some(_), Some(_)) => Err(anyhow::anyhow!(
                "more than one account is named @{login}; give its ID instead"
            )),
            (None, _) => Err(anyhow::anyhow!("no account @{login}")),
        }
    };
    // Replies printed as they are.
    let plain = match cmd {
        Cmd::Service { name } => Some(Request::CreateService { name: name.clone() }),
        Cmd::RotateCapsKey => Some(Request::RotateCapsKey),
        Cmd::Ban { login } => Some(Request::Ban {
            account: find(login)?.id,
        }),
        Cmd::Unban { login } => Some(Request::Unban {
            account: banned_id(&snap.bans, login)?,
        }),
        Cmd::Bans => {
            print_bans(&snap.bans);
            return Ok(Some(()));
        }
        Cmd::Owner { login, remove } => Some(Request::SetOwner {
            account: find(login)?.id,
            owner: !remove,
        }),
        Cmd::Device { cmd } => {
            let (id, managed) = cmd.parts();
            let keys = snap
                .accounts
                .iter()
                .flat_map(|a| a.devices.iter().map(|d| d.key.as_str()));
            Some(Request::SetDeviceKind {
                key: device_key(keys, id)?,
                managed,
            })
        }
        Cmd::Key { cmd } => Some(cmd.request(find(cmd.account())?.id)),
        Cmd::Org { cmd } => match cmd {
            OrgCmd::List => {
                if snap.orgs.is_empty() {
                    println!("No organization: any GitHub user may sign in.");
                }
                for o in &snap.orgs {
                    let id = if o.id == 0 {
                        "(not looked up yet)".to_string()
                    } else {
                        o.id.to_string()
                    };
                    println!(
                        "{:<24} {:>20}  {} member(s){}",
                        o.login,
                        id,
                        o.members,
                        if o.token { ", invitations on" } else { "" }
                    );
                    if !o.staff.is_empty() {
                        println!("    {}", o.staff.join(", "));
                    }
                }
                return Ok(Some(()));
            }
            OrgCmd::Check { login } => Some(Request::CheckOrg {
                login: login.clone(),
            }),
            OrgCmd::Token { login, remove } => Some(Request::OrgToken {
                login: login.clone(),
                token: if *remove { None } else { Some(read_token()?) },
            }),
            OrgCmd::Role { org, login, role } => Some(Request::OrgRole {
                login: org.clone(),
                account: find(login)?.id,
                role: org_role(role),
            }),
            OrgCmd::Add { login } => Some(Request::AddOrg {
                login: login.clone(),
            }),
            OrgCmd::Remove { login, yes } => {
                if !yes {
                    bail!(
                        "removing {login} signs out its members who have no other organization \
                         on this server: add --yes to confirm"
                    );
                }
                Some(Request::RemoveOrg {
                    login: login.clone(),
                })
            }
        },
        _ => None,
    };
    if let Some(req) = plain {
        match rt.block_on(ask(sock, Some(req)))? {
            Some((_, Some(message))) => println!("{message}"),
            _ => bail!("the server did not answer"),
        }
        return Ok(Some(()));
    }
    let req = match cmd {
        Cmd::Accounts => {
            for a in &snap.accounts {
                let online = a.devices.iter().filter(|d| d.connections > 0).count();
                println!(
                    "@{:<24} {:>16}  {} device(s), {online} online{}",
                    a.login,
                    a.id,
                    a.devices.len(),
                    if a.owner { "  owner" } else { "" }
                );
            }
            return Ok(Some(()));
        }
        Cmd::Devices { login } => {
            for d in find(login)?.devices {
                let state = if d.connections > 0 {
                    "online"
                } else {
                    "offline"
                };
                println!(
                    "{}  {:<24} {:<8} {:<16} {}",
                    remotesync_server::short(&d.key, 16),
                    d.name,
                    state,
                    d.platform,
                    d.kind
                );
            }
            return Ok(Some(()));
        }
        Cmd::Revoke { login } => Request::RevokeAccount {
            account: find(login)?.id,
        },
        Cmd::DeleteAccount { login } => Request::DeleteAccount {
            account: find(login)?.id,
        },
        Cmd::Stats { json } => {
            if *json {
                println!("{}", serde_json::to_string_pretty(&snap.stats)?);
            } else {
                print!("{}", remotesync_server::stats::report(&snap.stats, true));
            }
            return Ok(Some(()));
        }
        Cmd::Backup { keep } => {
            if let Some((_, Some(message))) =
                rt.block_on(ask(sock, Some(Request::Backup { keep: *keep })))?
            {
                println!("{message}");
            }
            return Ok(Some(()));
        }
        Cmd::Serve
        | Cmd::Tui { .. }
        | Cmd::Setup
        | Cmd::Update { .. }
        | Cmd::GithubToken { .. }
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. } => return Ok(None),
        Cmd::Service { .. }
        | Cmd::Key { .. }
        | Cmd::Ban { .. }
        | Cmd::Unban { .. }
        | Cmd::Bans
        | Cmd::RotateCapsKey
        | Cmd::Owner { .. }
        | Cmd::Org { .. }
        | Cmd::Device { .. } => {
            bail!("answered above")
        }
    };
    if let Some((_, Some(message))) = rt.block_on(ask(sock, Some(req)))? {
        println!("{message}; associated devices are disconnected.");
    }
    Ok(Some(()))
}

#[cfg(not(unix))]
fn through_server(_: &Config, _: &Cmd) -> Result<Option<()>> {
    Ok(None)
}

/// A banned account by its login when banned, or its ID.
fn banned_id(bans: &[remotesync_server::db::Ban], which: &str) -> Result<u64> {
    let which = which.trim().trim_start_matches('@');
    bans.iter()
        .find(|b| b.id.to_string() == which || b.login.eq_ignore_ascii_case(which))
        .map(|b| b.id)
        .ok_or_else(|| anyhow::anyhow!("@{which} is not banned"))
}

fn print_bans(bans: &[remotesync_server::db::Ban]) {
    if bans.is_empty() {
        println!("No banned accounts.");
    }
    for b in bans {
        let days = (remotesync_server::db::now_ms() - b.at_ms).max(0) / 86_400_000;
        println!("@{:<24} {:>16}  banned {days} day(s) ago", b.login, b.id);
    }
}

fn find(db: &Db, login: &str) -> Result<remotesync_coord::proto::Account> {
    match db.account_by_login(login.trim_start_matches('@'))? {
        Some(a) => Ok(a),
        None => bail!("no account @{login}"),
    }
}

fn serve(cfg: Config, db: Db) -> Result<()> {
    let Some(gh) = cfg.github.clone() else {
        bail!("[github] is required to serve");
    };
    let provider = Arc::new(auth::GitHub::new(&gh, cfg.callback_url())?);
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let app = App::new(cfg, db, provider);
        let _running = remotesync_server::start(app).await?;
        tokio::signal::ctrl_c().await?;
        log::info!("shutting down");
        Ok(())
    })
}

#[cfg(unix)]
fn tui(socket: &std::path::Path) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(remotesync_server::tui::run(socket))
}

#[cfg(not(unix))]
fn tui(_: &std::path::Path) -> Result<()> {
    bail!("the administration TUI requires a Unix system")
}

#[cfg(unix)]
fn setup(config: &std::path::Path) -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::runtime::Runtime::new()?.block_on(remotesync_server::setup::run(config))
}

#[cfg(not(unix))]
fn setup(_: &std::path::Path) -> Result<()> {
    bail!("setup requires a Linux server")
}

/// Into `dir`: `man/remotesync-server.1` and one page per visible command,
/// and `completions/` for bash, zsh, fish and PowerShell.
fn gen_docs(dir: &std::path::Path) -> Result<()> {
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
