//! `remotesync-server`: the coordination server and relay.

mod cli;

use std::sync::Arc;

use anyhow::{Result, bail};
use clap::Parser;
use remotesync_server::{App, auth, config::Config, db::Db};

use cli::{Cli, Cmd, gen_docs, through_server};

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
    cli::stopped::run(&cfg, &db, cli.cmd)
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
