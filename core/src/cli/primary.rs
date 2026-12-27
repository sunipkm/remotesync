//! The long-running instance: the app or the daemon, the app as a window onto
//! the daemon, and waiting for one another at start-up.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{GuiRunner, runtime, started_in_background};
use crate::Locked;
use crate::node::{self, Node};
use crate::{autostart, discovery, identity, ipc};

/// The long-running instance: GUI or headless daemon. Exactly one runs per
/// app home directory; later launches forward their request to it.
pub(super) fn run_primary(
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
        claim = wait_for_hand_over(&home, claim);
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
            return forward_launch(&home, paths, gui.is_none());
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
    let _waits = node.waits.end_on_drop();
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
    start_parts(&node, port, advertise);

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

    run_headless(&rt, &node)
}

/// Asks the app running RemoteSync to hand over to this service, and waits
/// until it does.
fn wait_for_hand_over(home: &std::path::Path, mut claim: ipc::Claim) -> ipc::Claim {
    let mut said = false;
    let mut asked: Option<std::time::Instant> = None;
    while matches!(claim, ipc::Claim::Secondary)
        && crate::api::client::running(home).as_deref() == Some("app")
    {
        if !std::mem::replace(&mut said, true) {
            log::info!("the app is running RemoteSync: waiting for it to hand over");
        }
        // Ask it to (now and then, in case it was busy starting).
        if asked.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
            asked = Some(std::time::Instant::now());
            let _ = ipc::request(home, &ipc::IpcRequest::HandOver);
        }
        std::thread::sleep(Duration::from_secs(2));
        claim = ipc::claim(home);
    }
    claim
}

/// RemoteSync runs already: this launch's request goes to it.
fn forward_launch(home: &std::path::Path, paths: Vec<PathBuf>, headless: bool) -> Result<()> {
    // Started at login while already running: nothing to do.
    if started_in_background() && paths.is_empty() {
        return Ok(());
    }
    let req = if paths.is_empty() {
        ipc::IpcRequest::Show
    } else {
        ipc::IpcRequest::Send { paths }
    };
    ipc::request(home, &req)?;
    if headless {
        bail!("RemoteSync is already running for {}", home.display());
    }
    Ok(())
}

/// Starts what runs beside the server, which listens on `port`.
fn start_parts(node: &Arc<Node>, port: u16, advertise: bool) {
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
    if let Err(e) = discovery::start(node, advertise.then_some(port)) {
        node.log(format!("mDNS discovery unavailable: {e:#}"));
    }
    node.log(format!(
        "{} ({}) listening on port {port}",
        node.name(),
        identity::short_id(node.id())
    ));
}

/// The daemon, until it is told to stop.
fn run_headless(rt: &tokio::runtime::Runtime, node: &Arc<Node>) -> Result<()> {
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
    discovery::shutdown(node);
    Ok(())
}

/// `daemon --service`: see [`super::args::Cmd::Daemon`].
pub(super) static AS_SERVICE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The certificate and key, in PEM one after the other, until the end of
/// `r` (see `daemon --identity-stdin`).
pub(super) fn read_identity(
    mut r: impl std::io::Read,
) -> Result<remotesync_net::identity::Identity> {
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
    let ours = super::version_line();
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
