//! The Linux login-screen helper (`remotesync login-screen helper`, root,
//! the system unit `remotesync-login-screen.service`): serves the console
//! agent's protocol ([`super::serve`]) on a login-screen desktop
//! (`remotesync_input::login`) to the setting's owner's node only, and only
//! while the login screen is on the display. See
//! `remotesync_core::loginscreen` and docs/SERVICE.md ("Login Screen (Linux)").

use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use remotesync_core::loginscreen::{self, Owner};

/// How often a connection checks that the login screen is still there.
const WATCH_EVERY: Duration = Duration::from_secs(1);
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
            "can't tell who connected: {}",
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
        return Some(format!("user {uid} isn't the setting's owner"));
    }
    if !loginscreen::in_unit_of(pid, &owner.user) {
        return Some(format!(
            "process {pid} isn't {}'s RemoteSync running from boot",
            owner.user
        ));
    }
    if !loginscreen::greeter_active() {
        return Some("the login screen isn't on the display".into());
    }
    None
}

/// Serves the owner's node on a login-screen desktop until it goes away or
/// the login screen does; the virtual devices go with it.
fn serve_owner(s: UnixStream) -> Result<()> {
    let desktop = remotesync_input::login::LoginScreen::open()?;
    let done = Arc::new(AtomicBool::new(false));
    let watched = s.try_clone()?;
    let watching = done.clone();
    let watcher = std::thread::spawn(move || {
        while !watching.load(Ordering::Relaxed) {
            std::thread::sleep(WATCH_EVERY);
            if !loginscreen::greeter_active() {
                log::info!("login screen: someone logged in; letting go");
                let _ = watched.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    });
    // No remote desktop at the login screen yet: a screen request ends it.
    let r = super::serve(&desktop, s.try_clone()?, s).map(|_| ());
    done.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    r
}

/// The helper: listens on the socket and serves the setting's owner's node
/// at the login screen, one connection at a time; exits, removing the
/// setting, once its owner no longer exists or no longer runs RemoteSync
/// from boot.
pub fn run_login_helper() -> Result<()> {
    let owner = loginscreen::owner().context("the login screen setting is off")?;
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
        log::info!("login screen: {}'s RemoteSync connected", owner.user);
        if let Err(e) = serve_owner(s) {
            log::warn!("login screen: {e:#}");
        }
        log::info!("login screen: done");
    }
    Ok(())
}
