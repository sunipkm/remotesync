//! The Linux login-screen helper (`remotesync login-screen helper`, root,
//! the system unit `remotesync-login-screen.service`): serves the console
//! agent's protocol ([`super::serve`]) on a login-screen desktop
//! (`remotesync_input::login`) to the setting's owner's node only, and only
//! while the login screen is on the display. See
//! `remotesync_core::loginscreen` and docs/SERVICE.md ("Login Screen (Linux)").
//!
//! A connection that asks for the screen (`Call::Screen`) becomes a remote
//! desktop session, in a process of its own ([`SCREEN_COMMAND`]) with
//! access to the login screen's X display.

use std::io::Read as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use remotesync_core::Locked;
use remotesync_core::loginscreen::{self, Owner};

use super::{Call, Msg, read_frame, write_frame};

/// The helper's command for a remote desktop session at the login screen,
/// on its standard input and output (see `remote::host_at_login_screen`).
pub const SCREEN_COMMAND: [&str; 2] = ["login-screen", "screen"];

/// The helper's command that shows a notification in the session on the
/// display, run as that session's user (see [`announce`]).
pub const NOTIFY_COMMAND: [&str; 2] = ["login-screen", "notify"];

/// A session's command that captures the sound of the session on the
/// display, run as that session's user (see `remote::host::sound_user`).
pub const SOUND_COMMAND: [&str; 2] = ["login-screen", "sound"];

/// A session's command that shares the clipboard of the session on the
/// display, run as that session's user (see `remote::host::clipboard`).
pub const CLIPBOARD_COMMAND: [&str; 2] = ["login-screen", "clipboard"];

/// How often a connection checks that the login screen is still there.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// The helper's command that has `$DISPLAY`'s X server look at its outputs
/// (see [`look`]).
pub const LOOK_COMMAND: [&str; 2] = ["login-screen", "look"];

/// How long a connection may take to say what it is for.
const FIRST_CALL: Duration = Duration::from_secs(5);
/// How often a stand-in display is looked after.
const TEND_EVERY: Duration = Duration::from_secs(2);
/// How often the helper checks that its owner still exists.
const OWNER_EVERY: Duration = Duration::from_secs(30);

/// The process at the other end of `s`: its process ID and user ID.
fn peer(s: &UnixStream) -> Result<(i32, u32)> {
    // libc: rustix's `socket_peercred` holds the process ID as a non-zero
    // `Pid`, while the kernel reports 0 for a peer in another PID namespace.
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid socket; the kernel writes a ucred of the given size.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        bail!(
            "cannot tell who connected: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok((cred.pid, cred.uid))
}

/// Why `s` isn't served, if it isn't: not the owner's node, or not now.
fn refusal(s: &UnixStream, owner: &Owner) -> Option<String> {
    let (pid, uid) = match peer(s) {
        Ok(p) => p,
        Err(e) => return Some(format!("{e:#}")),
    };
    if uid != owner.uid {
        return Some(format!("user {uid} did not enable the setting"));
    }
    if !loginscreen::in_unit_of(pid, owner) {
        return Some(format!(
            "process {pid} is not {}'s RemoteSync running from boot ({})",
            owner.user,
            owner.unit()
        ));
    }
    // (The owner's own X11 session, which their node shows by itself, may
    // only ask for a display: see `serve_owner`.)
    if !on_display(owner) && loginscreen::active_user() != Some(owner.uid) {
        return Some("the session on the display belongs to another user".into());
    }
    None
}

/// What the helper serves is on the display: the login screen, the
/// owner's own Wayland session (which X11 can't capture: through KMS), or,
/// for a host device, anyone's session.
fn on_display(owner: &Owner) -> bool {
    loginscreen::shows(owner)
}

/// Serves the owner's node on a login-screen desktop until it goes away or
/// the login screen does; the virtual devices go with it. A request for the
/// screen hands the connection to a session of its own. `failed`: why the
/// desktop last failed to open, said once until that changes (the node
/// tries again and again while no display is lit).
fn serve_owner(s: UnixStream, owner: &Owner, failed: &Mutex<Option<String>>) -> Result<()> {
    // The first call says what the connection is for.
    s.set_read_timeout(Some(FIRST_CALL))?;
    let first: Call = read_frame(&mut &s)?;
    s.set_read_timeout(None)?;
    if matches!(first, Call::Display) {
        return light(&s, owner);
    }
    if !on_display(owner) {
        log::info!("login screen: refused a connection: nothing it may show is on the display");
        return Ok(());
    }
    let desktop = match open_desktop(owner) {
        Ok(d) => d,
        Err(e) => {
            let why = format!("{e:#}");
            let mut last = failed.locked();
            if last.as_ref() != Some(&why) {
                log::warn!("login screen: {why}");
                *last = Some(why);
            }
            return Ok(());
        }
    };
    *failed.locked() = None;
    log::info!("login screen: {}'s RemoteSync connected", owner.user);
    let r = serve_desktop(desktop, first, s, owner);
    log::info!("login screen: done");
    r
}

/// Has the X server on the display, if one is, look at its outputs: as a
/// process of its own, which has that server's display and access file.
fn look() {
    let Ok((display, auth)) = loginscreen::session_x11() else {
        return;
    };
    let done = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .args(LOOK_COMMAND)
            .env_clear()
            .env("DISPLAY", display)
            .env("XAUTHORITY", auth)
            .stdin(std::process::Stdio::null())
            .status()
    });
    if let Err(e) = done {
        log::info!("login screen: looking at the outputs: {e}");
    }
}

/// Answers [`Call::Display`]: has a display on for the owner's session.
fn light(mut s: &UnixStream, owner: &Owner) -> Result<()> {
    // A host device's X11 session is shown through X, which has its display
    // where DRM shows none (NVIDIA's driver).
    let through_x = owner.host && loginscreen::session_x11().is_ok();
    let answer = if through_x {
        Msg::Done
    } else {
        match remotesync_input::login::light_display(&look) {
            Ok(_) => Msg::Done,
            Err(e) => {
                log::warn!("login screen: no display: {e:#}");
                // Shown to the viewer.
                Msg::Failed(format!(
                    "The remote computer has no active display, and none could be activated ({e:#})."
                ))
            }
        }
    };
    write_frame(&mut s, &answer)
}

/// The login screen's input, for the owner's node.
fn open_desktop(owner: &Owner) -> Result<remotesync_input::login::LoginScreen> {
    // A host device asks only for the screen, whose session finds its own
    // input: its virtual devices may go without a lit display (an X11
    // session on NVIDIA's driver shows none to DRM).
    if owner.host && loginscreen::session_x11().is_ok() {
        // Shown through X: nothing to wake or place over.
        remotesync_input::login::LoginScreen::open_or_unplaced()
    } else {
        match remotesync_input::login::LoginScreen::open() {
            Err(e) if owner.host => {
                log::info!("login screen: {e:#}; the virtual devices are not placed");
                remotesync_input::login::LoginScreen::open_unplaced()
            }
            d => d,
        }
    }
}

/// Serves the node's calls on `desktop` (see [`serve_owner`]).
fn serve_desktop(
    desktop: remotesync_input::login::LoginScreen,
    first: Call,
    s: UnixStream,
    owner: &Owner,
) -> Result<()> {
    let done = Arc::new(AtomicBool::new(false));
    let watched = s.try_clone()?;
    let watching = done.clone();
    let watched_owner = owner.clone();
    let watcher = std::thread::spawn(move || {
        while !watching.load(Ordering::Relaxed) {
            std::thread::sleep(WATCH_EVERY);
            if !on_display(&watched_owner) {
                log::info!("login screen: someone logged in; letting go");
                let _ = watched.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    });
    let session = s.try_clone()?;
    // The first call again, then the rest.
    let mut read = Vec::new();
    write_frame(&mut read, &first)?;
    let calls = std::io::Cursor::new(read).chain(s.try_clone()?);
    let r = super::serve(&desktop, calls, s);
    done.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    drop(desktop);
    match r? {
        Some(peer) => screen(session, &peer, owner),
        None => Ok(()),
    }
}

/// A remote desktop session at the login screen, or of the owner's Wayland
/// session, for the viewer `peer`, on `s`: in a process of its own (its own
/// environment, and nothing of this helper's left behind if it fails). An
/// X11 login screen is captured through its X display; anything else (a
/// Wayland login screen or desktop) through KMS, as is everything for a
/// host device, so that its session goes on as the display changes hands.
fn screen(s: UnixStream, peer: &str, owner: &Owner) -> Result<()> {
    // A host device's: whichever session is on the display, through its X
    // display when it has one (NVIDIA's X driver leaves DRM showing no
    // lit display), else through KMS.
    let x11 = if owner.host {
        loginscreen::session_x11().ok()
    } else {
        loginscreen::greeter_x11().ok()
    };
    match &x11 {
        Some((display, _)) => log::info!("login screen: showing {display} to {peer}"),
        None => log::info!("login screen: showing the display (KMS) to {peer}"),
    }
    let exe = std::env::current_exe()?;
    let input = std::process::Stdio::from(std::os::fd::OwnedFd::from(s.try_clone()?));
    let output = std::process::Stdio::from(std::os::fd::OwnedFd::from(s));
    let mut command = std::process::Command::new(exe);
    command.args(SCREEN_COMMAND).arg(peer).env_clear();
    if let Some((display, auth)) = &x11 {
        command.env("DISPLAY", display).env("XAUTHORITY", auth);
    }
    let mut child = command
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        // The unit's runtime directory: the one place it may write.
        .env("HOME", RUNTIME)
        .env("GST_REGISTRY", format!("{RUNTIME}/gstreamer-registry.bin"))
        .stdin(input)
        .stdout(output)
        .spawn()
        .context("starting the login screen's session")?;
    // Waited for on a thread: the helper serves other connections meanwhile.
    std::thread::Builder::new()
        .name("login-screen-session".into())
        .spawn(move || match child.wait() {
            Ok(status) => log::info!("login screen: the session ended ({status})"),
            Err(e) => log::warn!("login screen: the session: {e}"),
        })?;
    Ok(())
}

/// The helper's runtime directory (`RuntimeDirectory=` in its unit).
const RUNTIME: &str = "/run/remotesync";

/// The helper: listens on the socket and serves the setting's owner's node
/// at the login screen, each connection on a thread of its own (keyboard
/// and mouse sharing holds one, a remote desktop session another); exits, removing the
/// setting, once its owner no longer exists or no longer runs RemoteSync
/// from boot.
pub fn run_login_helper() -> Result<()> {
    let owner = loginscreen::owner().context("Type at the login screen is disabled")?;
    if !loginscreen::owner_valid(&owner) {
        log::warn!(
            "login screen: {} no longer runs RemoteSync from boot; turning the setting off",
            owner.user
        );
        loginscreen::remove()?;
        return Ok(());
    }
    let path = std::path::Path::new(loginscreen::SOCKET);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // GStreamer's cache of its plugins, as the sessions found them: kept
    // between sessions, but read again as the helper starts, so that a
    // plugin that found no device before (NVENC without its driver, or
    // without access to it) is asked again.
    let _ = std::fs::remove_file(format!("{RUNTIME}/gstreamer-registry.bin"));
    let _ = std::fs::remove_file(path);
    let listener =
        UnixListener::bind(path).with_context(|| format!("listening on {}", path.display()))?;
    // Anyone may connect; who is served is checked per connection.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    log::info!(
        "login screen: serving {}'s RemoteSync at the login screen",
        owner.user
    );

    // The owner, checked now and then, also while no one connects.
    {
        let owner = owner.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(OWNER_EVERY);
                if !loginscreen::owner_valid(&owner) {
                    log::warn!(
                        "login screen: {} no longer runs RemoteSync from boot; turning the setting off",
                        owner.user
                    );
                    let _ = loginscreen::remove();
                    std::process::exit(0);
                }
            }
        });
    }
    // A stand-in display goes once a real monitor is seen, also one that an
    // earlier run of this helper made; speakers that a session left muted are
    // unmuted.
    std::thread::spawn(|| {
        for n in (1..=10).cycle() {
            std::thread::sleep(TEND_EVERY);
            remotesync_input::standin::tend();
            // (It may start a process.)
            if n == 10 {
                crate::remote::tend_sound();
            }
        }
    });
    let failed: Arc<Mutex<Option<String>>> = Arc::default();
    for conn in listener.incoming() {
        let s = match conn {
            Ok(s) => s,
            Err(e) => {
                log::warn!("login screen: {e}");
                continue;
            }
        };
        if let Some(why) = refusal(&s, &owner) {
            log::info!("login screen: refused a connection: {why}");
            continue;
        }
        let (served, failed) = (owner.clone(), failed.clone());
        let spawned = std::thread::Builder::new()
            .name("login-screen".into())
            .spawn(move || {
                if let Err(e) = serve_owner(s, &served, &failed) {
                    log::warn!("login screen: {e:#}");
                }
            });
        if let Err(e) = spawned {
            log::warn!("login screen: {e}");
        }
    }
    Ok(())
}

/// Tells whoever's session is on the display that the viewer `peer`
/// started a remote desktop session (`Some(controls)`) or ended it
/// (`None`): a host device's, which nobody at the computer approves. A
/// notification in their session, sent as them; none at the login screen,
/// which has nowhere to show one.
pub fn announce(peer: &str, controls: Option<bool>) {
    let body = super::announcement(peer, controls);
    match notify_active_user("Remote Desktop", &body) {
        Ok(()) => log::info!("login screen: told the session on the display: {body}"),
        Err(e) => log::info!("login screen: no notification ({e:#}): {body}"),
    }
}

/// Shows `title` and `body` in the session on the display, through its
/// notification service, from a process of that session's user: the
/// session bus admits its own user only.
fn notify_active_user(title: &str, body: &str) -> Result<()> {
    let uid = loginscreen::active_user().context("no user's session is on the display")?;
    let mut child = command_as(uid)?
        .args(NOTIFY_COMMAND)
        .arg(title)
        .arg(body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .context("starting the notification")?;
    std::thread::Builder::new()
        .name("login-screen-notify".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

/// This program as user `uid`, whose session is on the display, with what
/// it needs to reach that session's services and nothing else of this
/// process's environment.
pub fn command_as(uid: u32) -> Result<std::process::Command> {
    use std::os::unix::process::CommandExt;
    let gid = primary_group(uid).context("the session's user has no account")?;
    let runtime = format!("/run/user/{uid}");
    // Root's supplementary groups go with the user ID (the standard
    // library drops them).
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", &runtime)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .uid(uid)
        .gid(gid);
    Ok(command)
}

/// User `uid`'s primary group.
fn primary_group(uid: u32) -> Option<u32> {
    // libc: NSS lookup (getpwuid); rustix provides no user database access.
    // SAFETY: getpwuid returns null or a valid entry, read before any
    // other call into the password database.
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        return None;
    }
    Some(unsafe { (*pw).pw_gid })
}

/// [`NOTIFY_COMMAND`]: shows the notification its arguments give, in this
/// process's session (its user's). The exit code.
pub fn show_notification(args: &[String]) -> i32 {
    let (Some(title), Some(body)) = (args.first(), args.get(1)) else {
        return 2;
    };
    match notify_rust::Notification::new()
        .appname("RemoteSync")
        .summary(title)
        .body(body)
        .show()
    {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("remotesync: the notification was not shown: {e}");
            1
        }
    }
}
