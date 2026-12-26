//! The graphical session a daemon works with. A daemon started at boot (the
//! systemd unit, see `enroll.rs`) has no desktop: keyboard and mouse
//! sharing and the clipboard need the user's display, which only exists
//! once they sign in. The app, which runs in that session, hands its
//! session's variables over as it attaches ([`adopt`]); the daemon then
//! starts itself again with them (a fresh process environment, rather than
//! changing a running one's).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::node::Node;

/// What the desktop crate (`remotesync-desktop`) adds: keyboard and mouse
/// sharing, idle time, Windows' console agent. The app installs it before
/// it starts ([`install`]); the headless client has none.
pub trait Part: Send + Sync + 'static {
    /// Keyboard and mouse sharing for a new node (none on a host device),
    /// and the part's services for it.
    fn sharing(&self, node: &Arc<Node>) -> Option<Arc<dyn crate::kvm::Sharing>>;
    /// A host device's build (`remotesync-host`): the node says so to the
    /// account server.
    fn host(&self) -> bool {
        false
    }
    /// Whether no one has used this computer for `threshold` (None:
    /// unknown).
    fn idle_for(&self, threshold: Duration) -> Option<bool>;
    /// `remotesync agent`: Windows' console agent (see `winservice.rs`).
    fn run_agent(&self) -> anyhow::Result<()>;
    /// `remotesync login-screen helper`: input at the Linux login screen
    /// (see `loginscreen.rs`).
    fn run_login_helper(&self) -> anyhow::Result<()> {
        anyhow::bail!("no login-screen helper in this build")
    }
    /// Whether the system lets this app share the screen for remote desktop
    /// (None: it doesn't ask; macOS does).
    fn remote_desktop_permitted(&self) -> Option<bool> {
        None
    }
    /// Asks the user for that permission.
    fn request_remote_desktop_permission(&self) {}
    /// Windows' service: a virtual display of this size, or none (see
    /// `winservice.rs`, `Call::VirtualDisplay`).
    fn virtual_display(&self, _size: Option<(u32, u32)>) -> anyhow::Result<()> {
        anyhow::bail!("no virtual display in this build")
    }
}

static PART: OnceLock<Box<dyn Part>> = OnceLock::new();

/// Adds the desktop crate's part, before any node starts.
pub fn install(part: impl Part) {
    let _ = PART.set(Box::new(part));
}

/// The desktop crate's part, in builds that have it.
pub fn part() -> Option<&'static dyn Part> {
    PART.get().map(|p| &**p)
}

/// What locates the user's desktop: the X or Wayland display, its
/// credentials, and the session bus (portals).
pub const VARS: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Set when this process is a daemon (the only kind that adopts a session).
static DAEMON: AtomicBool = AtomicBool::new(false);

/// Whether this process is a daemon (RemoteSync running from boot, or
/// without its app).
pub fn is_daemon() -> bool {
    DAEMON.load(Ordering::Relaxed)
}

pub(crate) fn set_daemon() {
    DAEMON.store(true, Ordering::Relaxed);
}

/// This session's variables, to hand to the daemon.
pub fn current() -> BTreeMap<String, String> {
    VARS.iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
        .collect()
}

/// Takes on the session `env` describes, if it isn't this daemon's
/// already: starts again with it, shortly (after answering). Whether it
/// will. Only on Linux, and only in a daemon.
pub fn adopt(node: &Arc<Node>, env: BTreeMap<String, String>) -> bool {
    if !cfg!(target_os = "linux") || !DAEMON.load(Ordering::Relaxed) {
        return false;
    }
    let env: BTreeMap<String, String> = env
        .into_iter()
        .filter(|(k, _)| VARS.contains(&k.as_str()))
        .collect();
    if env == current() && node.desktop_working() {
        return false;
    }
    node.log("The desktop session started: restarting to share its keyboard and mouse");
    restart_soon(node, env)
}

/// The desktop session this daemon was started with ended (the user
/// logged out, or the compositor restarted): starts again, to work with
/// the next one at the same place. Whether it will.
pub fn session_ended(node: &Arc<Node>) -> bool {
    if !cfg!(target_os = "linux") || !DAEMON.load(Ordering::Relaxed) {
        return false;
    }
    node.log("The desktop session ended: restarting for the next one");
    restart_soon(node, current())
}

fn restart_soon(node: &Arc<Node>, env: BTreeMap<String, String>) -> bool {
    let node = node.clone();
    let started = std::thread::Builder::new()
        .name("adopt-session".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            crate::discovery::shutdown(&node);
            restart(&env);
        });
    started.is_ok()
}

/// Replaces this process with a fresh run of the same program and arguments,
/// with `env` as the session's variables.
#[cfg(unix)]
fn restart(env: &BTreeMap<String, String>) {
    use std::os::unix::process::CommandExt;
    // A package upgrade replaced the binary: run the new one.
    let exe = match crate::fsutil::current_exe() {
        Ok(p) => p,
        Err(e) => {
            log::error!("cannot restart for the desktop session: {e}");
            return;
        }
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(std::env::args_os().skip(1));
    for k in VARS {
        match env.get(*k) {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let e = cmd.exec();
    log::error!(
        "cannot restart {} for the desktop session: {e}",
        exe.display()
    );
}

#[cfg(not(unix))]
fn restart(_env: &BTreeMap<String, String>) {}
