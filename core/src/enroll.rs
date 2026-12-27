//! "Keep running when logged out": this user's RemoteSync as a system
//! service, from boot, with the app (and the CLI) as its front ends.
//!
//! - **Linux**: the template unit `remotesync@.service` (installed by the
//!   packages, or `install.sh --cli`) runs `remotesync daemon` as the user
//!   (`User=%i`). Enrolling enables `remotesync@<user>`; it asks for an
//!   administrator through polkit (`pkexec`).
//! - **Windows**: in a system-wide installation (the installer's choice,
//!   as an administrator), the `RemoteSync` service starts each enrolled
//!   user's node from boot, holds its key, and gives it the keyboard and
//!   mouse through the console agent (see `winservice.rs`). Enrolling is
//!   the user's own request to the service; no administrator.
//! - **macOS**: "Keep running in the background": a launchd agent in the
//!   app bundle (`Contents/Library/LaunchAgents`, from
//!   `packaging/macos`), registered with `SMAppService`, runs `remotesync
//!   daemon --service` from login whether or not the app is open. No
//!   administrator; macOS lists it under Login Items. Not while logged out:
//!   keyboard and mouse need the login session.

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
    /// The setting's name and hint, in this system's terms.
    pub label: &'static str,
    pub hint: &'static str,
}

#[cfg(not(target_os = "macos"))]
const LABEL: &str = "Keep running when logged out";
#[cfg(target_os = "macos")]
const LABEL: &str = "Keep running in the background";
#[cfg(target_os = "linux")]
const HINT: &str = "Requires administrator privileges.";
#[cfg(target_os = "macos")]
const HINT: &str = "From login.";

#[cfg(not(target_os = "macos"))]
const ON: &str = "Runs when logged out";
#[cfg(not(target_os = "macos"))]
const OFF: &str = "Runs only while signed in";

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
        label: LABEL,
        hint: HINT,
    }
}

/// Enrolls this user (starts their RemoteSync as a service, and from boot
/// on), or takes them out. What happened, to show.
#[cfg(target_os = "linux")]
pub fn set(on: bool) -> Result<String> {
    if !state().available {
        bail!("RemoteSync's service is not installed on this device");
    }
    let Some(unit) = unit() else {
        bail!("could not determine the current user");
    };
    let verb = if on { "enable" } else { "disable" };
    let status = std::process::Command::new("pkexec")
        .args(["systemctl", verb, "--now", &unit])
        .status();
    match status {
        Ok(s) if s.success() => Ok(if on { ON } else { OFF }.into()),
        // pkexec: the dialog was dismissed, or not authorized.
        Ok(s) if matches!(s.code(), Some(126 | 127)) => {
            bail!("Not changed: administrator authorization was not granted")
        }
        Ok(s) => bail!("systemctl {verb} {unit} failed ({s})"),
        Err(e) => bail!(
            "could not request administrator authorization (pkexec: {e}). Run: sudo systemctl {verb} --now {unit}"
        ),
    }
}

#[cfg(windows)]
pub fn state() -> ServiceState {
    use crate::winservice;
    let system_wide = winservice::system_wide();
    ServiceState {
        available: true,
        enabled: winservice::enrolled(),
        stale: false,
        label: LABEL,
        hint: if system_wide {
            "Keeps this device's key inaccessible to other programs."
        } else {
            "Requires RemoteSync installed for everyone on this computer."
        },
    }
}

/// The service runs the installed program: updating RemoteSync updates it.
#[cfg(windows)]
pub fn update() -> Result<String> {
    bail!("nothing to update here")
}

#[cfg(not(windows))]
pub fn update() -> Result<String> {
    bail!("nothing to update here")
}

/// Asks the service (a system-wide installation's) to keep this user's
/// RemoteSync running, or to stop: no administrator, as the service acts
/// only for the user asking.
#[cfg(windows)]
pub fn set(on: bool) -> Result<String> {
    use crate::winservice;
    if !winservice::system_wide() || !winservice::installed() {
        bail!(
            "Requires RemoteSync installed for everyone on this computer: run the installer \
             again as an administrator and choose that option"
        );
    }
    if on {
        winservice::enroll()?;
    } else {
        winservice::leave()?;
    }
    Ok(if on { ON } else { OFF }.into())
}

#[cfg(target_os = "macos")]
mod agent {
    use objc2::rc::Retained;
    use objc2_foundation::NSString;
    use objc2_service_management::SMAppService;

    /// In the bundle's `Contents/Library/LaunchAgents`.
    const PLIST: &str = "com.sunipkm.remotesync.agent.plist";

    /// The app bundle this runs from, when it has the agent.
    pub fn bundle() -> Option<std::path::PathBuf> {
        let exe = crate::fsutil::current_exe().ok()?;
        // …/RemoteSync.app/Contents/MacOS/remotesync
        let contents = exe.parent()?.parent()?;
        let app = contents.parent()?;
        (app.extension()? == "app" && contents.join("Library/LaunchAgents").join(PLIST).is_file())
            .then(|| app.to_path_buf())
    }

    /// The agent, when RemoteSync runs from an app bundle that has it.
    pub fn service() -> Option<Retained<SMAppService>> {
        bundle()?;
        Some(unsafe { SMAppService::agentServiceWithPlistName(&NSString::from_str(PLIST)) })
    }
}

/// The managed agent (`SMAppService`, the bundle's
/// `Contents/Library/LaunchAgents`): macOS ties it to the code it was
/// registered from, which without a Developer ID (a Team ID) is that one
/// build: after an update launchd kills it ("Launch Constraint
/// Violation"). Used with the `macos-managed-agent` feature, for builds
/// signed with a Developer ID; plain builds only take it out (see
/// [`migrate`]).
#[cfg(target_os = "macos")]
#[cfg_attr(not(feature = "macos-managed-agent"), allow(dead_code))]
mod managed {
    use super::*;

    /// The agent is registered but launchd doesn't start it: it finds the
    /// program through the app bundle it was registered from, and after the
    /// app was replaced (an update), or with other copies about (a build's
    /// output, a mounted disk image), it can lose it ("Could not find and/or
    /// execute program"). Registers this bundle with Launch Services afresh,
    /// then the agent again.
    pub fn repair() -> Result<()> {
        const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
        let (Some(bundle), Some(service)) = (super::agent::bundle(), super::agent::service())
        else {
            bail!("this installation of RemoteSync has no background agent");
        };
        use objc2_service_management::SMAppServiceStatus;
        let _ = std::process::Command::new(LSREGISTER)
            .arg("-f")
            .arg(&bundle)
            .status();
        let err = |e: objc2::rc::Retained<objc2_foundation::NSError>| {
            anyhow::anyhow!("{}", e.localizedDescription())
        };
        unsafe { service.unregisterAndReturnError() }.map_err(err)?;
        // Registered again at once, the old record (the old build's code
        // requirement, the old bundle) stays: launchd then kills the new
        // program, or can't find it. Off for good first, then a moment.
        for _ in 0..50 {
            if unsafe { service.status() } != SMAppServiceStatus::Enabled {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        unsafe { service.registerAndReturnError() }.map_err(err)?;
        Ok(())
    }

    pub fn state() -> ServiceState {
        use objc2_service_management::SMAppServiceStatus;
        let service = super::agent::service();
        ServiceState {
            available: service.is_some(),
            enabled: service.is_some_and(|s| unsafe { s.status() } == SMAppServiceStatus::Enabled),
            stale: false,
            label: super::LABEL,
            hint: super::HINT,
        }
    }

    /// Registers the agent (launchd starts it now, and at each login; it asks
    /// the app to hand over), or unregisters it (launchd stops it).
    pub fn set(on: bool) -> Result<String> {
        use objc2_service_management::{SMAppService, SMAppServiceStatus};
        let Some(service) = super::agent::service() else {
            bail!("this installation of RemoteSync has no background agent");
        };
        let status = unsafe { service.status() };
        let err = |e: objc2::rc::Retained<objc2_foundation::NSError>| {
            anyhow::anyhow!("{}", e.localizedDescription())
        };
        if on {
            if status != SMAppServiceStatus::Enabled {
                unsafe { service.registerAndReturnError() }.map_err(err)?;
            }
            if unsafe { service.status() } == SMAppServiceStatus::RequiresApproval {
                unsafe { SMAppService::openSystemSettingsLoginItems() };
                return Ok(
                    "Allow RemoteSync in System Settings → General → Login Items to finish".into(),
                );
            }
            Ok("Running in the background".into())
        } else {
            if status == SMAppServiceStatus::Enabled
                || status == SMAppServiceStatus::RequiresApproval
            {
                unsafe { service.unregisterAndReturnError() }.map_err(err)?;
            }
            Ok("Runs only with the app open".into())
        }
    }
}

/// A plain launch agent (`~/Library/LaunchAgents`), the default: launchd
/// runs the program at its path, with no record of its code to go stale
/// when the app is updated (see [`managed`]). It runs while the program is
/// there (an app deleted, it rests), and the app writes the path again as
/// it starts (an app moved).
#[cfg(target_os = "macos")]
#[cfg_attr(feature = "macos-managed-agent", allow(dead_code))]
mod plain {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    pub const JOB: &str = "com.sunipkm.remotesync.daemon";

    fn plist_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(format!("Library/LaunchAgents/{JOB}.plist")))
    }

    /// The program, when it runs from an app bundle.
    fn exe() -> Option<PathBuf> {
        super::agent::bundle()?;
        let exe = crate::fsutil::current_exe().ok()?;
        Some(exe.canonicalize().unwrap_or(exe))
    }

    fn domain() -> String {
        format!("gui/{}", rustix::process::getuid().as_raw())
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn plist(exe: &std::path::Path) -> String {
        let exe = xml(&exe.to_string_lossy());
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- RemoteSync's background agent ("Keep running in the background"),
     written by RemoteSync: it runs this user's RemoteSync from login,
     whether or not the app is open, while the program is there. -->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{JOB}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>--service</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>PathState</key>
        <dict>
            <key>{exe}</key>
            <true/>
        </dict>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>com.sunipkm.remotesync</string>
    </array>
</dict>
</plist>
"#
        )
    }

    pub fn available() -> bool {
        exe().is_some()
    }

    pub fn enabled() -> bool {
        plist_path().is_some_and(|p| p.is_file())
    }

    fn launchctl(args: &[&str]) -> bool {
        Command::new("launchctl")
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Writes the agent for this program and (re)loads it: launchd starts
    /// it now.
    pub fn load() -> Result<()> {
        let (Some(path), Some(exe)) = (plist_path(), exe()) else {
            bail!("this installation of RemoteSync does not support running in the background");
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, plist(&exe))?;
        let target = format!("{}/{JOB}", domain());
        launchctl(&["bootout", &target]);
        launchctl(&["enable", &target]);
        if !launchctl(&["bootstrap", &domain(), &path.to_string_lossy()]) {
            bail!("launchd did not accept RemoteSync's background agent");
        }
        Ok(())
    }

    /// The agent is written for this program as it is (else it's written
    /// and loaded again: the app moved, or the agent's from another build).
    pub fn up_to_date() -> bool {
        let (Some(path), Some(exe)) = (plist_path(), exe()) else {
            return true;
        };
        std::fs::read_to_string(path).is_ok_and(|s| s == plist(&exe))
    }

    pub fn unload() -> Result<()> {
        launchctl(&["bootout", &format!("{}/{JOB}", domain())]);
        if let Some(path) = plist_path()
            && path.is_file()
        {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// The agent doesn't come up (after an update, or launchd lost it): set
/// up again from this copy of the app.
#[cfg(target_os = "macos")]
pub fn repair() -> Result<()> {
    if cfg!(feature = "macos-managed-agent") {
        managed::repair()
    } else {
        plain::load()
    }
}

#[cfg(target_os = "macos")]
pub fn state() -> ServiceState {
    if cfg!(feature = "macos-managed-agent") {
        return managed::state();
    }
    ServiceState {
        available: plain::available(),
        enabled: plain::enabled(),
        stale: false,
        label: LABEL,
        hint: HINT,
    }
}

/// Turns the agent on (launchd starts it now, and at each login; it asks
/// the app to hand over) or off (launchd stops it).
#[cfg(target_os = "macos")]
pub fn set(on: bool) -> Result<String> {
    if cfg!(feature = "macos-managed-agent") {
        return managed::set(on);
    }
    if on {
        plain::load()?;
        Ok("Running in the background".into())
    } else {
        plain::unload()?;
        Ok("Runs only with the app open".into())
    }
}

/// Plain builds: a managed agent registered by an earlier build is taken
/// out (it can't be started after an update) and a plain one set up in
/// its place; an agent written for another path is written again for
/// this one. Once at each start of the app.
#[cfg(target_os = "macos")]
pub fn migrate() {
    if cfg!(feature = "macos-managed-agent") {
        return;
    }
    let was_managed = managed::state().enabled;
    if was_managed {
        log::info!("background agent: moving to a plain launch agent");
        if let Err(e) = managed::set(false) {
            log::warn!("background agent: taking out the managed one: {e:#}");
        }
    }
    if (was_managed || (plain::enabled() && !plain::up_to_date()))
        && let Err(e) = plain::load()
    {
        log::warn!("background agent: {e:#}");
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn state() -> ServiceState {
    ServiceState {
        available: false,
        enabled: false,
        stale: false,
        label: LABEL,
        hint: HINT,
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn set(_on: bool) -> Result<String> {
    bail!("not supported on this system")
}
