//! Command-line entry point: GUI/daemon start-up (with single-instance
//! forwarding) and the one-shot commands (`pair`, `push`, `pull`, `msg`, ...).
//! forwarding) and the one-shot commands (`pair`, `push`, `pull`, `msg`, ...).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use crate::node::Node;
use crate::{autostart, config, integration, ipc};

mod args;
mod devices;
mod files;
mod logging;
mod messages;
mod one_shot;
mod primary;
mod tunnels;

#[cfg(feature = "update")]
pub(crate) use args::Update;
pub(crate) use args::{AccountCmd, KeyCmd, OrgCmd, StreamCmd};
use args::{AutostartCmd, Cli, Cmd, IntegrateCmd};
pub use args::{LoginScreenCmd, ServiceCmd};
pub use logging::{LOG_FILE, log_to};
use logging::{Tee, open_log_file};
use one_shot::run_one_shot;
pub(crate) use one_shot::{ENDED, account_devices, serve_cli};
pub use primary::RESTART_ENV;
use primary::{AS_SERVICE, read_identity, run_primary};

/// The desktop UI, supplied by the app binary: runs on the main thread
/// until the app quits. On a node: its own, or (with a remote) a window onto
/// the user's daemon, with an unstarted node for local things.
pub type GuiRunner = Box<dyn FnOnce(Arc<Node>, Option<crate::api::client::Remote>) -> Result<()>>;

/// Set when started with `--background`: the GUI keeps its window hidden.
static BACKGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run was started with `--background` (e.g. at login).
pub fn started_in_background() -> bool {
    BACKGROUND.load(std::sync::atomic::Ordering::Relaxed)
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
        || matches!(&cli.cmd, Some(Cmd::Update(u)) if u.scheduled)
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

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime> {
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
        Some(Cmd::LoginScreen { cmd }) => login_screen(cmd),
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
        #[cfg(feature = "update")]
        Some(Cmd::Update(what)) => crate::update::run(what),
        #[cfg(not(feature = "update"))]
        Some(Cmd::Update(_)) => {
            bail!("the app is updated in the app, under Settings → About")
        }
        Some(Cmd::Autostart { cmd }) => autostart_command(cmd),
        Some(Cmd::Integrate { cmd }) => integrate(cmd),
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
        Some(cmd) => run_one_shot(home, cmd),
    }
}

/// `remotesync login-screen …`.
#[cfg(target_os = "linux")]
fn login_screen(cmd: LoginScreenCmd) -> Result<()> {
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

/// `remotesync login-screen …`.
#[cfg(windows)]
fn login_screen(cmd: LoginScreenCmd) -> Result<()> {
    match cmd {
        LoginScreenCmd::On => println!("{}", crate::signin::on()?),
        LoginScreenCmd::Off => println!("{}", crate::signin::off()?),
        LoginScreenCmd::Status => println!("{}", crate::signin::status()),
        LoginScreenCmd::Helper => bail!("supported only on Linux"),
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn login_screen(_cmd: LoginScreenCmd) -> Result<()> {
    bail!("supported only on Linux and Windows")
}

/// `remotesync autostart …`.
fn autostart_command(cmd: AutostartCmd) -> Result<()> {
    match cmd {
        AutostartCmd::On => println!("{}", autostart::set(true)?),
        AutostartCmd::Off => println!("{}", autostart::set(false)?),
        AutostartCmd::Status => {
            println!("{}", if autostart::is_enabled() { "on" } else { "off" })
        }
    }
    Ok(())
}

/// `remotesync integrate …`.
fn integrate(cmd: IntegrateCmd) -> Result<()> {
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
