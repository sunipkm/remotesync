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
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("remotesync_server=info,iroh_relay=warn"),
    )
    .init();
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    let db = Db::open(&cfg.database)?;
    match cli.cmd {
        Cmd::Serve => serve(cfg, db),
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
