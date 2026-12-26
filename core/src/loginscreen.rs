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
//! - **A host device** (`remotesync-host`) owns the setting through its
//!   system user, set when the package is installed (`host = true`): the
//!   helper serves the host's unit ([`HOST_UNIT`]), and shows it whatever
//!   session is on the display, whoever's it is.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// The setting: the owner's user ID and name.
pub const CONFIG: &str = "/etc/remotesync/login-screen.toml";
/// Where the helper listens.
pub const SOCKET: &str = "/run/remotesync/login-screen.sock";
/// The helper's system unit.
pub const UNIT: &str = "remotesync-login-screen.service";
/// A host device's node, as its system user (`remotesync-host`).
pub const HOST_UNIT: &str = "remotesync-host.service";

/// Who turned the setting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub user: String,
    /// A host device's system user: shown every session, not only the
    /// login screen and its own.
    pub host: bool,
}

impl Owner {
    /// The unit its node runs in.
    pub fn unit(&self) -> String {
        if self.host {
            HOST_UNIT.into()
        } else {
            format!("remotesync@{}.service", self.user)
        }
    }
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
        host: kv.get("host").is_some_and(|h| h == "true"),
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

/// What the helper may show `owner`: the login screen; for a host device,
/// any session on the display; else the owner's own Wayland session.
pub fn shows(owner: &Owner) -> bool {
    greeter_active()
        || if owner.host {
            user_session_active()
        } else {
            wayland_session_of(owner.uid)
        }
}

/// Whether someone's session is on the display (logind's active session
/// on `seat0` has the class `user`).
pub fn user_session_active() -> bool {
    active_user_in(Path::new("/run/systemd")).is_some()
}

/// The user whose session is on the display, if one is (not the login
/// screen's): their user ID.
pub fn active_user() -> Option<u32> {
    active_user_in(Path::new("/run/systemd"))
}

fn active_user_in(run: &Path) -> Option<u32> {
    let seat = parse(&std::fs::read_to_string(run.join("seats/seat0")).ok()?);
    let active = seat.get("ACTIVE")?;
    let s = parse(&std::fs::read_to_string(run.join("sessions").join(active)).ok()?);
    if s.get("CLASS").map(String::as_str) != Some("user") {
        return None;
    }
    s.get("UID")?.parse().ok()
}

/// Whether user `uid`'s Wayland session is on the display (logind's active
/// session on `seat0`): the login-screen helper also shows such a desktop to
/// that user's own devices, since X11 can't capture it.
pub fn wayland_session_of(uid: u32) -> bool {
    wayland_session_in(Path::new("/run/systemd"), uid)
}

fn wayland_session_in(run: &Path, uid: u32) -> bool {
    let Ok(seat) = std::fs::read_to_string(run.join("seats/seat0")) else {
        return false;
    };
    let Some(active) = parse(&seat).get("ACTIVE").cloned() else {
        return false;
    };
    let Ok(session) = std::fs::read_to_string(run.join("sessions").join(&active)) else {
        return false;
    };
    let s = parse(&session);
    s.get("CLASS").is_some_and(|c| c == "user")
        && s.get("TYPE").is_some_and(|t| t == "wayland")
        && s.get("UID")
            .is_some_and(|u| u.parse::<u32>().ok() == Some(uid))
}

/// The login screen's X display, when it runs on X11 (GDM with Wayland
/// disabled): its name (`:0`) and the file holding its access cookie; why
/// not, for the viewer, otherwise.
pub fn greeter_x11() -> Result<(String, std::path::PathBuf)> {
    greeter_x11_in(Path::new("/run/systemd"), Path::new("/run/user"))
}

fn greeter_x11_in(run: &Path, users: &Path) -> Result<(String, std::path::PathBuf)> {
    active_x11_in(run, users, true)
}

/// The X display of whichever session is on the display, the login
/// screen's or a user's, when it runs on X11: a host device's console.
/// Its name and access file, as [`greeter_x11`].
pub fn session_x11() -> Result<(String, std::path::PathBuf)> {
    active_x11_in(Path::new("/run/systemd"), Path::new("/run/user"), false)
}

fn active_x11_in(
    run: &Path,
    users: &Path,
    greeter_only: bool,
) -> Result<(String, std::path::PathBuf)> {
    let seat = parse(&std::fs::read_to_string(run.join("seats/seat0"))?);
    let active = seat.get("ACTIVE").context("no session on the display")?;
    let session = parse(&std::fs::read_to_string(run.join("sessions").join(active))?);
    let field = |k: &str| session.get(k).map(String::as_str).unwrap_or_default();
    if greeter_only && field("CLASS") != "greeter" {
        bail!("the login screen is not on the display");
    }
    if field("TYPE") != "x11" {
        bail!("the session on the display is not supported here (it runs on Wayland)");
    }
    // GDM keeps the session's cookie in its user's runtime directory, the
    // login screen's as a user's.
    let auth = users.join(field("UID")).join("gdm/Xauthority");
    let file = std::fs::read(&auth)
        .with_context(|| format!("the login screen's access: {}", auth.display()))?;
    // The file names the display, or doesn't (GDM's matches any): then the
    // X server started with it says which it is.
    let number = xauth_display(&file)
        .or_else(|| x_server_display(&auth))
        .context("the login screen's display was not found")?;
    Ok((format!(":{number}"), auth))
}

/// The display number of the X server started with the access file `auth`
/// (`Xorg … -auth <auth>`): the one its listening socket has.
fn x_server_display(auth: &Path) -> Option<u32> {
    let auth = auth.as_os_str().as_encoded_bytes();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        if !args.windows(2).any(|w| w == [b"-auth".as_slice(), auth]) {
            continue;
        }
        let sockets: std::collections::HashSet<u64> = std::fs::read_dir(entry.path().join("fd"))
            .ok()?
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter_map(|l| {
                let l = l.to_string_lossy().into_owned();
                l.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
            })
            .collect();
        return listening_display(&std::fs::read_to_string("/proc/net/unix").ok()?, &sockets);
    }
    None
}

/// In `/proc/net/unix`'s lines (Num RefCount Protocol Flags Type St Inode
/// Path), the display number of an X server's listening socket among
/// `sockets` (inodes).
fn listening_display(table: &str, sockets: &std::collections::HashSet<u64>) -> Option<u32> {
    const LISTENING: u32 = 0x0001_0000;
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        let flags = u32::from_str_radix(f.get(3)?, 16).ok()?;
        let inode: u64 = f.get(6)?.parse().ok()?;
        let path = f.get(7)?.trim_start_matches('@');
        if flags & LISTENING == 0 || !sockets.contains(&inode) {
            return None;
        }
        path.strip_prefix("/tmp/.X11-unix/X")?.parse().ok()
    })
}

/// The display number of the first entry of an Xauthority file: (family,
/// address, number, name, data), each but the family after its 16-bit
/// length, big-endian.
fn xauth_display(file: &[u8]) -> Option<u32> {
    let field = |at: usize| -> Option<(&[u8], usize)> {
        let len = usize::from(u16::from_be_bytes(*file.get(at..at + 2)?.as_array::<2>()?));
        Some((file.get(at + 2..at + 2 + len)?, at + 2 + len))
    };
    let (_address, next) = field(2)?;
    let (number, _) = field(next)?;
    std::str::from_utf8(number).ok()?.parse().ok()
}

/// Whether the process `pid` runs in `owner`'s RemoteSync unit
/// (`remotesync@<user>.service`, or a host's [`HOST_UNIT`]): only root and
/// systemd move processes between the system's units, so no other program
/// of the owner's does.
pub fn in_unit_of(pid: i32, owner: &Owner) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .is_ok_and(|c| cgroup_in_unit(&c, &owner.unit()))
}

fn cgroup_in_unit(cgroup: &str, unit: &str) -> bool {
    let unit = format!("/{unit}");
    cgroup.lines().any(|l| {
        // `0::/system.slice/system-remotesync.slice/remotesync@sunip.service`
        let path = l.rsplit(':').next().unwrap_or_default();
        path.starts_with("/system.slice/") && path.ends_with(&unit)
    })
}

/// Whether `user`'s RemoteSync runs from boot (their unit is enabled).
pub fn runs_from_boot(user: &str) -> bool {
    enabled(&format!("remotesync@{user}.service"))
}

fn enabled(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["is-enabled", "--quiet", unit])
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
    user_name(o.uid).as_deref() == Some(o.user.as_str()) && enabled(&o.unit())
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
    bail!("run this as your user, not as root: it requests administrator authorization itself")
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
        .context("could not request administrator authorization (pkexec)")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Some(126 | 127) => bail!("Not changed: administrator authorization was not granted"),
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
        bail!("{user} is not an administrator of this computer");
    }
    if !runs_from_boot(&user) {
        bail!("turn on Keep running when logged out first: the login screen is reached through it");
    }
    if let Some(o) = owner()
        && o.uid != uid
    {
        bail!(
            "{} turned this on. Only {} may turn it off.",
            o.user,
            o.user
        );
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
        bail!(
            "{} turned this on. Only {} may turn it off.",
            o.user,
            o.user
        );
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
            "On, but {} no longer runs RemoteSync from boot. The setting ends at the helper's next check.",
            o.user
        ),
        None => "Off".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_x_servers_display_is_its_listening_sockets() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path
ffff8a16e1e38480: 00000003 00000000 00000000 0001 03 12224 @/tmp/.X11-unix/X0
ffff8a168b330900: 00000002 00000000 00010000 0001 01 21747 /tmp/.X11-unix/X1
ffff8a16ba335a00: 00000002 00000000 00010000 0001 01 21746 @/tmp/.X11-unix/X1
ffff8a16ba335a01: 00000002 00000000 00010000 0001 01 30000 /run/other.sock
";
        let of = |inodes: &[u64]| listening_display(table, &inodes.iter().copied().collect());
        assert_eq!(of(&[21746, 12224]), Some(1), "the listening one");
        assert_eq!(of(&[12224]), None, "a connection, not listening");
        assert_eq!(of(&[30000]), None, "not an X socket");
    }

    #[test]
    fn a_users_wayland_session_on_the_display_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("systemd");
        std::fs::create_dir_all(run.join("seats")).unwrap();
        std::fs::create_dir_all(run.join("sessions")).unwrap();
        std::fs::write(run.join("seats/seat0"), "ACTIVE=2\n").unwrap();
        let session = |kind: &str, class: &str, uid: u32| {
            std::fs::write(
                run.join("sessions/2"),
                format!("UID={uid}\nTYPE={kind}\nCLASS={class}\n"),
            )
            .unwrap()
        };
        session("wayland", "user", 1000);
        assert!(wayland_session_in(&run, 1000));
        assert!(!wayland_session_in(&run, 1001), "another user's");
        session("x11", "user", 1000);
        assert!(!wayland_session_in(&run, 1000), "X11 captures it itself");
        session("wayland", "greeter", 1000);
        assert!(!wayland_session_in(&run, 1000), "the login screen");
    }

    #[test]
    fn the_login_screens_x_display_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let (run, users) = (dir.path().join("systemd"), dir.path().join("user"));
        std::fs::create_dir_all(run.join("seats")).unwrap();
        std::fs::create_dir_all(run.join("sessions")).unwrap();
        std::fs::create_dir_all(users.join("120/gdm")).unwrap();
        std::fs::write(run.join("seats/seat0"), "ACTIVE=c1\n").unwrap();
        let session = |kind: &str, class: &str| {
            std::fs::write(
                run.join("sessions/c1"),
                format!("UID=120\nTYPE={kind}\nCLASS={class}\n"),
            )
            .unwrap()
        };
        // FamilyLocal, host "dragonfly", display 0, MIT-MAGIC-COOKIE-1.
        let mut auth = vec![1, 0, 0, 9];
        auth.extend(b"dragonfly");
        auth.extend([0, 1, b'0', 0, 18]);
        auth.extend(b"MIT-MAGIC-COOKIE-1");
        auth.extend([0, 2, 7, 7]);
        std::fs::write(users.join("120/gdm/Xauthority"), &auth).unwrap();
        session("x11", "greeter");
        let (display, file) = greeter_x11_in(&run, &users).unwrap();
        assert_eq!(display, ":0");
        assert_eq!(file, users.join("120/gdm/Xauthority"));
        session("wayland", "greeter");
        let why = |r: Result<(String, std::path::PathBuf)>| format!("{:#}", r.unwrap_err());
        assert!(why(greeter_x11_in(&run, &users)).contains("Wayland"));
        session("x11", "user");
        assert!(why(greeter_x11_in(&run, &users)).contains("is not on the display"));
        // A host device's console: a user's X11 session too.
        assert_eq!(active_x11_in(&run, &users, false).unwrap().0, ":0");
        session("x11", "greeter");
        std::fs::remove_file(users.join("120/gdm/Xauthority")).unwrap();
        assert!(why(greeter_x11_in(&run, &users)).contains("access"));
        assert_eq!(xauth_display(&auth[..10]), None, "cut short");
    }

    #[test]
    fn the_owner_is_read_back() {
        let o = owner_from("# comment\nowner = 1000\nuser = \"sunip\"\n").unwrap();
        assert_eq!(
            o,
            Owner {
                uid: 1000,
                user: "sunip".into(),
                host: false,
            }
        );
        assert!(owner_from("user = \"x\"\n").is_none());
        let host = owner_from("owner = 990\nuser = \"remotesync\"\nhost = true\n").unwrap();
        assert!(host.host);
        assert_eq!(host.unit(), HOST_UNIT);
    }

    #[test]
    fn only_the_owners_unit_counts() {
        let node = "0::/system.slice/system-remotesync.slice/remotesync@sunip.service\n";
        assert!(cgroup_in_unit(node, "remotesync@sunip.service"));
        assert!(!cgroup_in_unit(node, "remotesync@other.service"));
        // A program the user started in their own session: not the unit.
        let app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n";
        assert!(!cgroup_in_unit(app, "remotesync@sunip.service"));
        // Named alike, under the user's own manager: not the system's.
        let fake =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/remotesync@sunip.service\n";
        assert!(!cgroup_in_unit(fake, "remotesync@sunip.service"));
        // A host device's node.
        let host = "0::/system.slice/remotesync-host.service\n";
        assert!(cgroup_in_unit(host, HOST_UNIT));
        assert!(!cgroup_in_unit(host, "remotesync@remotesync.service"));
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
        assert_eq!(active_user_in(run), Some(1000), "someone's session");
        std::fs::write(run.join("seats/seat0"), "ACTIVE=c1\n").unwrap();
        assert_eq!(active_user_in(run), None, "the login screen's");
        std::fs::write(run.join("seats/seat0"), "\n").unwrap();
        assert!(!greeter_active_in(run));
        assert_eq!(active_user_in(run), None);
    }
}
