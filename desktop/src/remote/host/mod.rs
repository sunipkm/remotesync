//! The host's side of a session, on Linux with X11, Windows and macOS: a
//! monitor, captured ([`super::capture`]), encoded ([`super::encode`]) and sent;
//! the viewer's input injected where allowed.
//!
//! Latency on a reliable stream: encoded frames wait in a short queue for
//! the connection ([`pipeline`]). When it's full, frames are dropped until
//! the next keyframe (asked for once there is room again), so the viewer
//! never decodes a frame whose reference it didn't get, and a slow link
//! shows a lower frame rate instead of a growing delay.
//!
//! That queue only notices a connection that pushes back, and many don't:
//! a session through the login-screen helper or the console agent writes
//! to a local line, and a QUIC connection takes megabytes before a write
//! waits. A viewer that says so acknowledges each frame it took
//! ([`wire::ToHost::Received`]), and [`super::pace::Acks`] measures from
//! those how far behind it is: frames are dropped while it is
//! ([`super::pace::CatchUp`]), whatever the cause (a slow path, a viewer
//! napped by macOS).

mod agent;
mod clipboard;
mod input;
mod pipeline;
mod relay_clock;
mod session;
mod sound;
#[cfg(target_os = "linux")]
mod sound_user;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::time::Duration;

use anyhow::Result;
use remotesync_core::Locked;
use remotesync_core::node::Node;
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncWriteExt;

use super::lock::LockOnEnd;
use super::wire::{self, ToViewer};

#[cfg(windows)]
pub use agent::AGENT;
#[cfg(target_os = "linux")]
use agent::ask_display;
#[cfg(any(windows, target_os = "linux"))]
pub use agent::serve_on_stdio;
#[cfg(any(windows, target_os = "linux"))]
use agent::{ask_agent, through_agent};
#[cfg(target_os = "linux")]
pub use clipboard::run as share_user_clipboard;
#[cfg(feature = "viewer")]
pub(crate) use input::apply;
use session::session;
#[cfg(target_os = "linux")]
pub use sound_user::{run as capture_user_sound, tend as tend_sound};

/// What a session needs to know of this device's settings.
#[derive(Clone)]
struct Policy {
    /// Whether remote desktop is on (a session ends when it's switched off).
    allowed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Why a session isn't allowed, or ends, when `allowed` says no.
    off: &'static str,
    /// When `allowed` turns false during a session, it ends without saying
    /// so: the viewer connects again (the login screen's, when someone
    /// logs in: their session follows, once RemoteSync started for it).
    quietly: bool,
    /// The computer's sound, which goes along, and its clipboard.
    sound: SoundOf,
    /// None in the console agent: its node locks.
    lock: Option<Arc<LockOnEnd>>,
    /// The viewer may control this computer, if it asks: not where a host
    /// device's Remote Desktop gives it View only.
    control: bool,
    /// Tells the person at the computer that a session started (with
    /// whether the viewer controls it) and ended: a host device's.
    announce: Option<Announce>,
}

/// Whose sound and clipboard go along with a session.
#[derive(Clone, Copy)]
enum SoundOf {
    /// This process's user's.
    Mine,
    /// That of the user this names, whose session is on the display; none
    /// at the login screen.
    #[cfg(target_os = "linux")]
    Display(fn() -> Option<u32>),
}

/// Told the viewer's name and `Some(controls)` as a session starts, `None`
/// as it ends.
type Announce = Arc<dyn Fn(&str, Option<bool>) + Send + Sync>;

/// Announces a session's end when it goes, however it ends.
struct Announced(Announce, String);

impl Drop for Announced {
    fn drop(&mut self) {
        (self.0)(&self.1, None);
    }
}

const OFF: &str = "Remote Desktop is disabled on the remote computer";

/// Locks this computer's screen, on a thread of its own.
fn lock_screen() {
    let run = || match lock_now() {
        Ok(()) => log::info!("desktop: locked the screen: the last session ended"),
        Err(e) => log::warn!("desktop: the screen was not locked: {e:#}"),
    };
    let thread = std::thread::Builder::new().name("desktop-lock".into());
    if let Err(e) = thread.spawn(run) {
        log::warn!("desktop: the screen was not locked: {e}");
    }
}

fn lock_now() -> Result<()> {
    // Session 0 isn't the one on the screen: the console agent is.
    #[cfg(windows)]
    if remotesync_core::winservice::in_session_zero() {
        return ask_agent(crate::console::Call::Lock).map(|_| ());
    }
    // A host device's node has no session: the login-screen helper locks
    // the one on the display.
    #[cfg(target_os = "linux")]
    if remotesync_core::desktop::part().is_some_and(|p| p.host()) {
        return ask_agent(crate::console::Call::Lock).map(|_| ());
    }
    remotesync_input::lock::lock()
}

/// Registers the service: the account's own devices may view this screen
/// and control it (grants for collaborators come later).
pub fn serve(node: &Arc<Node>) {
    super::mute::restore_after_crash(&node.home);
    let home = node.home.clone();
    // Weak: the node holds this handler.
    let (me, us) = (Arc::downgrade(node), Arc::downgrade(node));
    let policy = Policy {
        allowed: Arc::new(move || {
            me.upgrade()
                .is_some_and(|n| n.config.locked().remote_desktop.allow)
        }),
        off: OFF,
        quietly: false,
        sound: SoundOf::Mine,
        lock: Some(LockOnEnd::new(
            node.rt.clone(),
            move || {
                us.upgrade()
                    .is_some_and(|n| n.config.locked().remote_desktop.lock_on_disconnect)
            },
            lock_screen,
        )),
        control: true,
        announce: None,
    };
    // A host device's node has no desktop of its own: the login-screen
    // helper shows the console, whoever's session is on it.
    #[cfg(target_os = "linux")]
    let host = node.host.load(Ordering::Relaxed);
    let levels = Arc::downgrade(node);
    node.register_service(super::SERVICE, Flow::Any, Who::Own, move |conn| {
        let (home, mut policy) = (home.clone(), policy.clone());
        // A host device's: what its Remote Desktop gives this viewer (the
        // node admitted it only with View or Control).
        let level = levels
            .upgrade()
            .and_then(|n| n.config.locked().desktop(&conn.peer_id));
        if let Some(level) = level {
            policy.control = level == remotesync_core::service::Desktop::Control;
        }
        async move {
            let peer = conn.peer_name.clone();
            // A node in Windows' session 0 (the service's) has no desktop:
            // the console agent hosts the session, through this node. At
            // Linux's login screen, the login-screen helper does.
            #[cfg(windows)]
            let done = if remotesync_core::winservice::in_session_zero() {
                through_agent(conn, policy).await
            } else {
                direct(conn, home, policy).await
            };
            #[cfg(target_os = "linux")]
            let done = if host {
                through_agent(conn, policy).await
            } else if crate::console::at_login_screen()
                && !remotesync_core::loginscreen::greeter_active()
            {
                // Someone logged in, and this daemon hasn't their session
                // yet (it starts again with it): not refused, which would
                // end the viewer's window; it connects again.
                log::info!("desktop: {peer}: waiting for the desktop session");
                Ok(())
            } else if crate::console::at_login_screen() {
                // Nothing to lock there.
                through_agent(
                    conn,
                    Policy {
                        lock: None,
                        ..policy
                    },
                )
                .await
            } else if wayland_session() && remotesync_core::loginscreen::mine() {
                // X11 can't capture a Wayland desktop: the login-screen
                // helper (root) shows it through KMS.
                through_agent(conn, policy).await
            } else {
                direct(conn, home, policy).await
            };
            #[cfg(not(any(windows, target_os = "linux")))]
            let done = direct(conn, home, policy).await;
            match done {
                Ok(()) => log::info!("desktop: {peer} stopped viewing this screen"),
                Err(e) => log::info!("desktop: the session with {peer} ended: {e:#}"),
            }
        }
    });
}

/// A session on this node's own connection.
async fn direct(conn: ServiceConn, home: std::path::PathBuf, policy: Policy) -> Result<()> {
    let peer = conn.peer_name.clone();
    // The monitor left its port as it went to sleep: X has none, and the
    // desktop draws nothing. Without the helper, the session goes on with
    // what there is.
    #[cfg(target_os = "linux")]
    if (policy.allowed)() && !wayland_session() {
        tokio::task::spawn_blocking(|| {
            if super::capture::has_monitor(Duration::ZERO) {
                return;
            }
            match ask_display() {
                Ok(()) => {
                    super::capture::has_monitor(Duration::from_secs(5));
                }
                Err(e) => log::info!("desktop: X shows no monitor: {e:#}"),
            }
        })
        .await?;
    }
    let route = Route::Path(conn.stream.path());
    let report = conn.stream.path_report();
    let report = move || report.as_ref().map(|r| r());
    let (rd, wr) = tokio::io::split(conn.stream);
    session(rd, wr, peer, route, home, policy, report).await
}

/// How a session knows whether it runs through the relay.
enum Route {
    /// From its connection's path.
    Path(remotesync_core::transport::PathWatch),
    /// As the node tells it (the console agent: see `through_agent`).
    // Made by Windows' console agent and Linux's login-screen helper only.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    Told(Arc<AtomicBool>),
}

impl Route {
    fn relayed(&self) -> bool {
        match self {
            Route::Path(p) => p.kind() == remotesync_core::transport::Kind::Relay,
            Route::Told(t) => t.load(Ordering::Relaxed),
        }
    }
}

/// Sends a message to the viewer, at once (a pipe's writer may buffer).
async fn put(wr: &mut (impl tokio::io::AsyncWrite + Unpin), msg: &ToViewer) -> Result<()> {
    wr.write_all(&wire::frame(msg)?).await?;
    wr.flush().await?;
    Ok(())
}

/// This node runs in a Wayland session (whose screen X11 can't capture).
fn wayland_session() -> bool {
    cfg!(target_os = "linux") && std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}
