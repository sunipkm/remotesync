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
    let db = Db::open(&cfg.database)?;
    match cli.cmd {
        Cmd::Serve => serve(cfg, db),
        Cmd::Tui { .. } | Cmd::Setup => unreachable!(),
        Cmd::Accounts => {
            for (a, n) in db.accounts()? {
                println!("@{:<24} {:>12}  {n} device(s)", a.login, a.id);
            }
            Ok(())
        }
        Cmd::Devices { login } => {
            let a = find(&db, &login)?;
            for d in db.devices(a.id)? {
                println!(
                    "{}  {:<24} {:?}  {}",
                    &d.key[..16],
                    d.name,
                    d.status,
                    d.platform
                );
            }
            Ok(())
        }
        // These act on the database directly. A running server notices the
        // change within a second and cuts the devices off the API and the
        // relay (`App::reconcile`).
        Cmd::Revoke { login } => {
            let a = find(&db, &login)?;
            db.delete_sessions_of_account(a.id)?;
            println!(
                "Ended all sessions of @{}; a running server disconnects its devices now.",
                a.login
            );
            Ok(())
        }
        Cmd::DeleteAccount { login } => {
            let a = find(&db, &login)?;
            db.delete_account(a.id)?;
            println!(
                "Deleted @{}; a running server disconnects its devices now.",
                a.login
            );
            Ok(())
        }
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
