//! Windows: RemoteSync Host's installer, run by a scheduled task as SYSTEM.
//! It stops the service and replaces the program, so it cannot be a child
//! of this command, nor of a connection through RemoteSync.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use super::{BY_APP, Installed, Wanted, host_device};
use crate::winservice::{host, system_wide, tasks};

pub(super) fn packaged(exe: &Path) -> Result<Option<Installed>> {
    if host_device() && system_wide() {
        return Ok(Some(Installed::Host(Wanted {
            key: "host-windows-x86_64-nsis",
            file: "RemoteSync-Host_{version}_x64-setup.exe",
        })));
    }
    // The app's command line: `bin\rss.exe` in its folder.
    let of_app = exe
        .parent()
        .and_then(Path::parent)
        .is_some_and(|d| d.join("remotesync.exe").is_file())
        && exe.file_name().is_some_and(|n| n == "rss.exe");
    Ok(of_app.then_some(Installed::Otherwise(BY_APP)))
}

/// Starts the installer `data`.
pub(super) fn install(data: &[u8]) -> Result<()> {
    let file = tasks::update_dir()?.join("setup.exe");
    std::fs::write(&file, data).with_context(|| format!("writing {}", file.display()))?;
    tasks::create(tasks::INSTALLATION, &file, "/S", false)?;
    tasks::start(tasks::INSTALLATION)
}

pub(super) fn schedule(on: bool) -> Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        tasks::create(tasks::DAILY, &exe, "update --scheduled", true)
    } else {
        tasks::delete(tasks::DAILY)
    }
}

pub(super) fn scheduled() -> bool {
    tasks::exists(tasks::DAILY)
}

/// This program, with the host device's home, whose node admits
/// administrators and SYSTEM.
pub(super) fn node() -> Option<Command> {
    let mut cmd = Command::new(std::env::current_exe().ok()?);
    cmd.env("REMOTESYNC_HOME", host::home());
    Some(cmd)
}
