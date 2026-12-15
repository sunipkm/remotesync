//! "Keep running when signed out": this user's RemoteSync as a system
//! service, from boot, with the app (and the CLI) as its front ends.
//!
//! - **Linux**: the template unit `remotesync@.service` (installed by the
//!   packages, or `install.sh --cli`) runs `remotesync daemon` as the user
//!   (`User=%i`). Enrolling enables `remotesync@<user>`; it asks for an
//!   administrator through polkit (`pkexec`).
//! - **Windows**: each user's node runs from startup as a scheduled task,
//!   and the `RemoteSync` service gives it the keyboard and mouse through
//!   the console agent (see `winservice.rs`). Enrolling asks for an
//!   administrator (UAC) once.
//! - Elsewhere (macOS): not yet.

use anyhow::{Result, bail};
use serde::Serialize;

/// Whether this computer offers the service, and whether this user is in it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceState {
    pub available: bool,
    pub enabled: bool,
    /// The service runs another build than this app (Windows: its own copy
    /// of the program, brought up to date by [`update`]).
    pub stale: bool,
}

/// This user's unit.
#[cfg(target_os = "linux")]
fn unit() -> Option<String> {
    let user = std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| {
            let out = std::process::Command::new("id").arg("-un").output().ok()?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        })?;
    // A name systemd takes as an instance as it is.
    user.chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        .then(|| format!("remotesync@{user}.service"))
}

#[cfg(target_os = "linux")]
pub fn state() -> ServiceState {
    let available = std::path::Path::new("/run/systemd/system").is_dir()
        && [
            "/etc/systemd/system/remotesync@.service",
            "/usr/lib/systemd/system/remotesync@.service",
            "/lib/systemd/system/remotesync@.service",
        ]
        .iter()
        .any(|p| std::path::Path::new(p).is_file());
    let enabled = available
        && unit().is_some_and(|u| {
            std::process::Command::new("systemctl")
                .args(["is-enabled", "--quiet", &u])
                .status()
                .is_ok_and(|s| s.success())
        });
    ServiceState {
        available,
        enabled,
        stale: false,
    }
}

/// Enrolls this user (starts their RemoteSync as a service, and from boot
/// on), or takes them out. What happened, to show.
#[cfg(target_os = "linux")]
pub fn set(on: bool) -> Result<String> {
    if !state().available {
        bail!("RemoteSync's service isn't installed here");
    }
    let Some(unit) = unit() else {
        bail!("can't tell which user this is");
    };
    let verb = if on { "enable" } else { "disable" };
    let status = std::process::Command::new("pkexec")
        .args(["systemctl", verb, "--now", &unit])
        .status();
    match status {
        Ok(s) if s.success() => Ok(if on {
            "RemoteSync now keeps running when you sign out".into()
        } else {
            "RemoteSync now runs only while you're signed in".into()
        }),
        // pkexec: the dialog was dismissed, or not authorized.
        Ok(s) if matches!(s.code(), Some(126 | 127)) => bail!("Not changed: no administrator"),
        Ok(s) => bail!("systemctl {verb} {unit} failed ({s})"),
        Err(e) => bail!(
            "couldn't ask for an administrator (pkexec: {e}): run sudo systemctl {verb} --now {unit}"
        ),
    }
}

#[cfg(windows)]
pub fn state() -> ServiceState {
    let enabled =
        crate::winservice::current_user().is_some_and(|u| crate::winservice::enrolled(&u));
    ServiceState {
        available: true,
        enabled,
        stale: enabled && crate::winservice::stale(),
    }
}

/// Brings the service up to this version (asks for an administrator).
#[cfg(windows)]
pub fn update() -> Result<String> {
    let Some(user) = crate::winservice::current_user() else {
        bail!("can't tell which user this is");
    };
    crate::winservice::elevated(&format!("enroll --user \"{user}\""))?;
    Ok("RemoteSync's service is up to date".into())
}

#[cfg(not(windows))]
pub fn update() -> Result<String> {
    bail!("nothing to update here")
}

#[cfg(windows)]
pub fn set(on: bool) -> Result<String> {
    let Some(user) = crate::winservice::current_user() else {
        bail!("can't tell which user this is");
    };
    let verb = if on { "enroll" } else { "unenroll" };
    crate::winservice::elevated(&format!("{verb} --user \"{user}\""))?;
    Ok(if on {
        "RemoteSync now keeps running when you sign out".into()
    } else {
        "RemoteSync now runs only while you're signed in".into()
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn state() -> ServiceState {
    ServiceState {
        available: false,
        enabled: false,
        stale: false,
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn set(_on: bool) -> Result<String> {
    bail!("not available on this system yet")
}
