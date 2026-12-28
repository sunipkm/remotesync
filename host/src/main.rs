//! `remotesync-host`: a host device, a computer that other devices view and
//! control through remote desktop, and that nobody signs in to RemoteSync
//! on. It is the command-line program with the desktop crate's host part
//! (remote desktop of the console, without the viewer, calls, or keyboard
//! and mouse sharing). Its node runs as the system user [`USER`], with the
//! RemoteSync home [`HOME`], from the unit `remotesync-host.service`; the
//! login-screen helper shows it the console.
//!
//! `remotesync host <command>` runs any command as that user, with that
//! home: `sudo remotesync host login <server> --key rsk_…` enrolls the
//! device.
//!
//! On Windows, the RemoteSync service runs the node, and the commands
//! require an administrator (see `windows.rs`).

#[cfg(target_os = "linux")]
mod downloads;
#[cfg(windows)]
mod windows;

/// The system user a host device's node runs as.
#[cfg(target_os = "linux")]
const USER: &str = "remotesync";
/// The host device's RemoteSync home (`StateDirectory=` of its unit).
#[cfg(target_os = "linux")]
const HOME: &str = "/var/lib/remotesync-host";

fn main() {
    // Before anything asks whether this is a host device.
    remotesync_desktop::install_host();
    #[cfg(windows)]
    windows::prepare();
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(code) = as_host() {
        std::process::exit(code);
    }
    // The login-screen helper's session and announcements.
    if let Some(code) = remotesync_desktop::remote::main_if_view() {
        std::process::exit(code);
    }
    remotesync_core::cli::main_terminal(env!("REMOTESYNC_BUILD"));
}

/// `remotesync host <command>`: the command, as the host device's user and
/// with its home (as root). The exit code if this was one, None otherwise.
#[cfg(any(windows, target_os = "linux"))]
fn as_host() -> Option<i32> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).and_then(|a| a.to_str()) != Some("host") {
        return None;
    }
    let rest = args.get(2..).unwrap_or_default();
    if rest.is_empty() {
        let sudo = if cfg!(windows) { "" } else { "sudo " };
        eprintln!(
            "usage: {sudo}remotesync host <command>\n\
             Runs a RemoteSync command as this host device: for example\n\
             `{sudo}remotesync host login <server> --key rsk_…`, or `{sudo}remotesync host status`.\n\
             `{sudo}remotesync host downloads <folder>` sets the folder for received files."
        );
        return Some(2);
    }
    #[cfg(windows)]
    let done = windows::run(rest);
    #[cfg(target_os = "linux")]
    let done = match rest.split_first() {
        Some((first, args)) if first == "downloads" => {
            as_root().and_then(|()| downloads::run(args)).map(|()| 0)
        }
        // The program's, not the node's: root installs it.
        Some((first, _)) if first == "update" => update(rest),
        _ => run_as_host(rest),
    };
    Some(match done {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    })
}

#[cfg(target_os = "linux")]
fn as_root() -> anyhow::Result<()> {
    if !rustix::process::geteuid().is_root() {
        anyhow::bail!("this command requires root: sudo remotesync host …");
    }
    Ok(())
}

/// `remotesync host update` is `remotesync update`.
#[cfg(target_os = "linux")]
fn update(rest: &[std::ffi::OsString]) -> anyhow::Result<i32> {
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(rest)
        .status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(target_os = "linux")]
fn run_as_host(rest: &[std::ffi::OsString]) -> anyhow::Result<i32> {
    use anyhow::Context;
    use std::os::unix::process::CommandExt;
    as_root()?;
    let (uid, gid) = account(USER)
        .with_context(|| format!("no user {USER}: the remotesync-host package creates it"))?;
    // The standard library drops root's supplementary groups with the user
    // ID.
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(rest)
        .env("REMOTESYNC_HOME", HOME)
        .env("HOME", HOME)
        .env("USER", USER)
        .env("LOGNAME", USER)
        .env_remove("SUDO_UID")
        .env_remove("SUDO_GID")
        .env_remove("SUDO_USER")
        .env_remove("SUDO_COMMAND")
        .uid(uid)
        .gid(gid)
        .current_dir(HOME)
        .status()
        .context("running the command as the host device")?;
    Ok(status.code().unwrap_or(1))
}

/// The user ID and primary group of the account `name`.
#[cfg(target_os = "linux")]
fn account(name: &str) -> Option<(u32, u32)> {
    let name = std::ffi::CString::new(name).ok()?;
    // libc: NSS lookup (getpwnam); rustix provides no user database access.
    // SAFETY: getpwnam returns null or a valid entry, read before any other
    // call into the password database.
    let pw = unsafe { libc::getpwnam(name.as_ptr()) };
    if pw.is_null() {
        return None;
    }
    // SAFETY: not null, as checked.
    Some(unsafe { ((*pw).pw_uid, (*pw).pw_gid) })
}
