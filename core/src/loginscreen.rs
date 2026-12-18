//! Input at the Linux login screen (see docs/SERVICE.md, "Login Screen (Linux)"):
//! the setting, its owner, and whether the login screen is on the display.
//!
//! - **The helper** (`remotesync login-screen-helper`, root, the system
//!   unit [`UNIT`]) serves the console agent's protocol on [`SOCKET`] to the
//!   owner's node only, while the login screen is active; see
//!   `remotesync-desktop`'s `console::login`.
//! - **The owner** is the administrator who turned the setting on (their
//!   user ID in [`CONFIG`]); only they turn it off here. It ends with them:
//!   their account gone, or their RemoteSync no longer running from boot.
//! - **The login screen is active** when logind's active session on
//!   `seat0` has the class `greeter`, read from logind's runtime files.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// The setting: the owner's user ID and name.
pub const CONFIG: &str = "/etc/remotesync/login-screen.toml";
/// Where the helper listens.
pub const SOCKET: &str = "/run/remotesync/login-screen.sock";
/// The helper's system unit.
pub const UNIT: &str = "remotesync-login-screen.service";

/// Who turned the setting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub user: String,
}

/// `key = value` lines, values with or without quotes.
fn parse(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect()
}

fn owner_from(text: &str) -> Option<Owner> {
    let kv = parse(text);
    Some(Owner {
        uid: kv.get("owner")?.parse().ok()?,
        user: kv.get("user")?.clone(),
    })
}

/// The setting's owner, when it is on.
pub fn owner() -> Option<Owner> {
    owner_from(&std::fs::read_to_string(CONFIG).ok()?)
}

/// Whether this process's user owns the setting (their node uses the
/// helper at the login screen).
pub fn mine() -> bool {
    let me = rustix::process::getuid().as_raw();
    owner().is_some_and(|o| o.uid == me)
}

/// Whether the login screen is on the display: logind's active session on
/// `seat0` is a greeter's.
pub fn greeter_active() -> bool {
    greeter_active_in(Path::new("/run/systemd"))
}

fn greeter_active_in(run: &Path) -> bool {
    let Ok(seat) = std::fs::read_to_string(run.join("seats/seat0")) else {
        return false;
    };
    let Some(active) = parse(&seat).get("ACTIVE").cloned() else {
        return false;
    };
    std::fs::read_to_string(run.join("sessions").join(&active))
        .is_ok_and(|s| parse(&s).get("CLASS").is_some_and(|c| c == "greeter"))
}

/// Whether the process `pid` runs in `user`'s RemoteSync unit
/// (`remotesync@<user>.service`): only root and systemd move processes
/// between the system's units, so no other program of `user`'s does.
pub fn in_unit_of(pid: i32, user: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|c| cgroup_in_unit(&c, user))
}

fn cgroup_in_unit(cgroup: &str, user: &str) -> bool {
    let unit = format!("/remotesync@{user}.service");
    cgroup.lines().any(|l| {
        // `0::/system.slice/system-remotesync.slice/remotesync@sunip.service`
        let path = l.rsplit(':').next().unwrap_or_default();
        path.starts_with("/system.slice/") && path.ends_with(&unit)
    })
}

/// Whether `user`'s RemoteSync runs from boot (their unit is enabled).
pub fn runs_from_boot(user: &str) -> bool {
    std::process::Command::new("systemctl")
        .args([
            "is-enabled",
            "--quiet",
            &format!("remotesync@{user}.service"),
        ])
        .status()
        .is_ok_and(|s| s.success())
}

/// An account's name, by user ID.
fn user_name(uid: u32) -> Option<String> {
    // libc: NSS lookup (getpwuid); rustix provides no user database access.
    // SAFETY: getpwuid returns null or a valid entry, read before any
    // other call into the password database.
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) };
    Some(name.to_string_lossy().into_owned())
}

/// Whether the owner still exists and still runs RemoteSync from boot.
pub fn owner_valid(o: &Owner) -> bool {
    user_name(o.uid).as_deref() == Some(o.user.as_str()) && runs_from_boot(&o.user)
}

/// Whether `user` administers this computer (a member of `sudo`, `wheel`
/// or `admin`).
fn is_admin(user: &str) -> bool {
    let out = std::process::Command::new("id")
        .args(["-Gn", user])
        .output();
    out.is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .any(|g| matches!(g, "sudo" | "wheel" | "admin"))
    })
}

/// Who asked, when this runs as root on their behalf (pkexec or sudo).
fn caller() -> Result<u32> {
    for var in ["PKEXEC_UID", "SUDO_UID"] {
        if let Some(uid) = std::env::var(var).ok().and_then(|v| v.parse().ok()) {
            return Ok(uid);
        }
    }
    bail!("run this as yourself, not as root: it asks for an administrator itself")
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Runs `remotesync login-screen <verb>` as an administrator (polkit asks).
fn elevated(verb: &str) -> Result<String> {
    let exe = crate::fsutil::current_exe()?;
    let out = std::process::Command::new("pkexec")
        .arg(exe)
        .args(["login-screen", verb])
        .output()
        .context("couldn't ask for an administrator (pkexec)")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Some(126 | 127) => bail!("Not changed: no administrator"),
        _ => bail!("{}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

fn systemctl(args: &[&str]) -> Result<()> {
    let s = std::process::Command::new("systemctl")
        .args(args)
        .status()?;
    if !s.success() {
        bail!("systemctl {} failed", args.join(" "));
    }
    Ok(())
}

/// Turns the setting on for whoever asked: an administrator whose
/// RemoteSync runs from boot, unless another administrator turned it on.
pub fn on() -> Result<String> {
    if !is_root() {
        return elevated("on");
    }
    let uid = caller()?;
    let user = user_name(uid).context("no account for the caller")?;
    if !is_admin(&user) {
        bail!("{user} isn't an administrator of this computer");
    }
    if !runs_from_boot(&user) {
        bail!("turn on Keep running when logged out first: the login screen is reached through it");
    }
    if let Some(o) = owner()
        && o.uid != uid
    {
        bail!("{} turned this on; only they can turn it off", o.user);
    }
    std::fs::create_dir_all("/etc/remotesync")?;
    std::fs::write(
        CONFIG,
        format!(
            "# Input at the login screen (remotesync login-screen): the administrator\n\
             # who turned it on, whose RemoteSync gets the login screen.\n\
             owner = {uid}\nuser = \"{user}\"\n"
        ),
    )?;
    systemctl(&["enable", "--now", UNIT])?;
    systemctl(&["restart", UNIT])?;
    Ok(format!(
        "Your other devices can now type at the login screen, through {user}'s RemoteSync"
    ))
}

/// Turns the setting off, for its owner only.
pub fn off() -> Result<String> {
    if !is_root() {
        return elevated("off");
    }
    let uid = caller()?;
    if let Some(o) = owner()
        && o.uid != uid
    {
        bail!("{} turned this on; only they can turn it off", o.user);
    }
    remove()
}

/// Removes the setting and stops the helper (also when its owner is gone).
pub fn remove() -> Result<String> {
    match std::fs::remove_file(CONFIG) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    systemctl(&["disable", "--now", UNIT])?;
    Ok("Your other devices can no longer type at the login screen".into())
}

/// The app's view of the setting (see [`state`]).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// Offered here: the helper is installed, and this user administers
    /// the computer and runs RemoteSync from boot.
    pub available: bool,
    pub on: bool,
    /// This user turned it on (only they turn it off).
    pub mine: bool,
    /// Who turned it on.
    pub owner: Option<String>,
}

/// Whether the app offers the setting to this user, and its state.
pub fn state() -> State {
    let me = user_name(rustix::process::getuid().as_raw()).unwrap_or_default();
    let installed = [
        "/usr/lib/systemd/system/remotesync-login-screen.service",
        "/lib/systemd/system/remotesync-login-screen.service",
        "/etc/systemd/system/remotesync-login-screen.service",
    ]
    .iter()
    .any(|p| Path::new(p).is_file());
    let o = owner();
    State {
        available: installed && is_admin(&me) && runs_from_boot(&me),
        on: o.is_some(),
        mine: o.as_ref().is_some_and(|o| o.user == me),
        owner: o.map(|o| o.user),
    }
}

/// What `remotesync login-screen status` says.
pub fn status() -> String {
    match owner() {
        Some(o) if owner_valid(&o) => format!(
            "On: {}'s other devices can type at the login screen (turned on by {})",
            o.user, o.user
        ),
        Some(o) => format!(
            "On, but {} no longer runs RemoteSync from boot: it ends when the helper next checks",
            o.user
        ),
        None => "Off".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_is_read_back() {
        let o = owner_from("# comment\nowner = 1000\nuser = \"sunip\"\n").unwrap();
        assert_eq!(
            o,
            Owner {
                uid: 1000,
                user: "sunip".into()
            }
        );
        assert!(owner_from("user = \"x\"\n").is_none());
    }

    #[test]
    fn only_the_owners_unit_counts() {
        let node = "0::/system.slice/system-remotesync.slice/remotesync@sunip.service\n";
        assert!(cgroup_in_unit(node, "sunip"));
        assert!(!cgroup_in_unit(node, "other"));
        // A program the user started in their own session: not the unit.
        let app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n";
        assert!(!cgroup_in_unit(app, "sunip"));
        // Named alike, under the user's own manager: not the system's.
        let fake =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/remotesync@sunip.service\n";
        assert!(!cgroup_in_unit(fake, "sunip"));
    }

    #[test]
    fn the_greeter_is_found_on_seat0() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        std::fs::create_dir_all(run.join("seats")).unwrap();
        std::fs::create_dir_all(run.join("sessions")).unwrap();
        std::fs::write(run.join("seats/seat0"), "ACTIVE=c1\nACTIVE_UID=120\n").unwrap();
        std::fs::write(run.join("sessions/c1"), "UID=120\nCLASS=greeter\n").unwrap();
        assert!(greeter_active_in(run));
        std::fs::write(run.join("seats/seat0"), "ACTIVE=2\n").unwrap();
        std::fs::write(run.join("sessions/2"), "UID=1000\nCLASS=user\n").unwrap();
        assert!(!greeter_active_in(run));
        std::fs::write(run.join("seats/seat0"), "\n").unwrap();
        assert!(!greeter_active_in(run));
    }
}
