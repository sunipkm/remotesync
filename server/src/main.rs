//! `remotesync-server`: the coordination server and relay.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use remotesync_server::{App, auth, config::Config, db::Db};

#[derive(Parser)]
#[command(version, about = "RemoteSync coordination server and relay")]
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
    /// Configure this server (after installing the .deb), then open the screen.
    Setup,
    /// Screen on the running server: accounts, devices, connections, log.
    Tui {
        /// The admin socket (default: the config's `admin_socket`).
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List accounts and their device counts.
    Accounts,
    /// List an account's devices.
    Devices { login: String },
    /// End every session of an account (its devices must sign in again).
    Revoke { login: String },
    /// Delete an account, its devices and contacts.
    DeleteAccount { login: String },
    /// Install the latest release (as root: sudo remotesync-server update).
    Update {
        /// Only say whether there's one.
        #[arg(long)]
        check: bool,
        /// Don't ask.
        #[arg(long)]
        yes: bool,
    },
    /// Traffic, connections and load: hourly totals (no names).
    Stats {
        /// As JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy the database, as it is now, into backups/ beside it (the
    /// server keeps running).
    Backup {
        /// Keep only the newest N backups.
        #[arg(long)]
        keep: Option<usize>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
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
        Cmd::Serve | Cmd::Tui { .. } | Cmd::Setup | Cmd::Update { .. } => {
            bail!("handled before opening the database")
        }
        Cmd::Accounts => {
            for (a, n) in db.accounts()? {
                println!("@{:<24} {:>12}  {n} device(s)", a.login, a.id);
            }
        }
        Cmd::Devices { login } => {
            let a = find(&db, &login)?;
            for d in db.devices(a.id)? {
                println!("{}  {:<24} {}", &d.key[..16], d.name, d.platform);
            }
        }
        Cmd::Revoke { login } => {
            let a = find(&db, &login)?;
            db.delete_sessions_of_account(a.id)?;
            db.delete_keys_of_account(a.id)?;
            println!("Signed out @{} (the server isn't running).", a.login);
        }
        Cmd::DeleteAccount { login } => {
            let a = find(&db, &login)?;
            db.delete_account(a.id)?;
            println!("Deleted @{} (the server isn't running).", a.login);
        }
        Cmd::Stats { json } => {
            let stats = remotesync_server::stats::Stats::new(db.stats_hours()?);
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
        snap.accounts
            .iter()
            .find(|a| a.login.eq_ignore_ascii_case(login))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no account @{login}"))
    };
    let req = match cmd {
        Cmd::Accounts => {
            for a in &snap.accounts {
                let online = a.devices.iter().filter(|d| d.connections > 0).count();
                println!(
                    "@{:<24} {:>12}  {} device(s), {online} online",
                    a.login,
                    a.id,
                    a.devices.len()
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
                    "{}  {:<24} {:<8} {}",
                    &d.key[..16],
                    d.name,
                    state,
                    d.platform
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
        Cmd::Serve | Cmd::Tui { .. } | Cmd::Setup | Cmd::Update { .. } => return Ok(None),
    };
    if let Some((_, Some(message))) = rt.block_on(ask(sock, Some(req)))? {
        println!("{message}; its devices are disconnected.");
    }
    Ok(Some(()))
}

#[cfg(not(unix))]
fn through_server(_: &Config, _: &Cmd) -> Result<Option<()>> {
    Ok(None)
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
    bail!("the admin screen needs a Unix system")
}

#[cfg(unix)]
fn setup(config: &std::path::Path) -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::runtime::Runtime::new()?.block_on(remotesync_server::setup::run(config))
}

#[cfg(not(unix))]
fn setup(_: &std::path::Path) -> Result<()> {
    bail!("setup needs a Linux server")
}
