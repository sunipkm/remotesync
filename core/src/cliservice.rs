//! `remotesync service on|off|status`: a headless device (a server,
//! NAS or Pi) runs RemoteSync from boot, as a systemd service for the user
//! (`remotesync@<user>`, as `install.sh --cli` sets up), so it's always
//! there to reach. Linux only; the app has its own ways (Settings).

use anyhow::{Result, bail};

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use anyhow::Context;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Where `install.sh --cli` (and this) put the unit; the packages' is
    /// under /usr/lib.
    const UNIT: &str = "/etc/systemd/system/remotesync@.service";
    const PACKAGED: [&str; 2] = [
        "/usr/lib/systemd/system/remotesync@.service",
        "/lib/systemd/system/remotesync@.service",
    ];

    fn user() -> Result<String> {
        let user = std::env::var("USER")
            .ok()
            .filter(|u| !u.is_empty())
            .or_else(|| {
                let out = Command::new("id").arg("-un").output().ok()?;
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            });
        let user = user.context("could not determine the current user")?;
        if !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        {
            bail!("a user name that systemd does not accept: {user}");
        }
        Ok(user)
    }

    fn unit(exe: &Path) -> String {
        format!(
            "# RemoteSync for one user, from boot (remotesync service on, or install.sh --cli).\n\
             [Unit]\n\
             Description=RemoteSync for %i\n\
             Wants=network-online.target\n\
             After=network-online.target\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             User=%i\n\
             ExecStart={} daemon\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             NoNewPrivileges=yes\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            exe.display()
        )
    }

    /// Runs `args` as root: directly when root, else through sudo (which
    /// may ask for the password).
    fn as_root(args: &[&str]) -> Result<()> {
        let (program, rest) = args.split_first().context("no command to run")?;
        let root = rustix::process::geteuid().is_root();
        let mut cmd = if root {
            let mut c = Command::new(program);
            c.args(rest);
            c
        } else {
            let mut c = Command::new("sudo");
            c.args(args);
            c
        };
        let status = cmd.status().with_context(|| format!("running {program}"))?;
        if !status.success() {
            bail!("{} failed ({status})", args.join(" "));
        }
        Ok(())
    }

    fn systemd() -> Result<()> {
        if !Path::new("/run/systemd/system").is_dir() {
            bail!(
                "systemd is not running on this device: run `remotesync daemon` by other means (for example, from the init system)"
            );
        }
        Ok(())
    }

    fn exe() -> Result<PathBuf> {
        let exe = crate::fsutil::current_exe()?;
        Ok(exe.canonicalize().unwrap_or(exe))
    }

    pub fn on() -> Result<String> {
        systemd()?;
        let user = user()?;
        let name = format!("remotesync@{user}");
        // The packages' unit runs their program; otherwise ours, this one.
        if !PACKAGED.iter().any(|p| Path::new(p).is_file()) {
            let text = unit(&exe()?);
            if std::fs::read_to_string(UNIT).ok().as_deref() != Some(text.as_str()) {
                let tmp =
                    std::env::temp_dir().join(format!("remotesync-unit-{}", std::process::id()));
                std::fs::write(&tmp, &text)?;
                let r = as_root(&["install", "-m", "644", &tmp.display().to_string(), UNIT]);
                let _ = std::fs::remove_file(&tmp);
                r?;
            }
        }
        // A daemon started by hand holds this user's RemoteSync: it makes
        // way for the service's.
        let home = crate::config::home_dir();
        if crate::api::client::running(&home).as_deref() == Some("daemon") {
            let _ = crate::ipc::request(&home, &crate::ipc::IpcRequest::Quit);
            for _ in 0..20 {
                if crate::api::client::running(&home).is_none() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        as_root(&["systemctl", "daemon-reload"])?;
        as_root(&["systemctl", "enable", &name])?;
        as_root(&["systemctl", "restart", &name])?;
        Ok(format!(
            "RemoteSync runs from boot for {user} ({name}; systemctl status {name})"
        ))
    }

    pub fn off() -> Result<String> {
        systemd()?;
        let user = user()?;
        let name = format!("remotesync@{user}");
        as_root(&["systemctl", "disable", "--now", &name])?;
        Ok(format!("RemoteSync no longer runs from boot for {user}"))
    }

    pub fn enabled() -> bool {
        let Ok(user) = user() else { return false };
        Command::new("systemctl")
            .args(["is-enabled", "--quiet", &format!("remotesync@{user}")])
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn status() -> Result<String> {
        systemd()?;
        let user = user()?;
        let name = format!("remotesync@{user}");
        let state = |what: &str| {
            Command::new("systemctl")
                .args([what, &name])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        Ok(format!(
            "{name}: {}, {}",
            state("is-enabled"),
            state("is-active")
        ))
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    pub fn on() -> Result<String> {
        bail!(
            "this command is supported only on Linux. On macOS and Windows, use the app's Settings."
        )
    }
    pub fn off() -> Result<String> {
        on()
    }
    pub fn status() -> Result<String> {
        on()
    }
    pub fn enabled() -> bool {
        false
    }
}

pub use imp::{enabled, off, on, status};
