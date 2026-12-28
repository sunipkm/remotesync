//! The program alone, replaced where it is.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::beside;

/// The new program until it is in place.
const NEW: &str = if cfg!(windows) {
    "remotesync-update.exe"
} else {
    ".remotesync-update"
};

/// Whether this user may write to the program's folder.
pub(super) fn may_replace(exe: &Path) -> bool {
    let Ok(new) = beside(exe, NEW) else {
        return false;
    };
    let made = create(&new).is_ok();
    let _ = std::fs::remove_file(&new);
    made
}

/// A file made here, not one or a link that was there.
fn create(path: &Path) -> std::io::Result<std::fs::File> {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o755);
    options.open(path)
}

/// Replaces `exe` with `data`, once that has run here.
pub(super) fn install(exe: &Path, data: &[u8]) -> Result<()> {
    #[cfg(target_os = "linux")]
    let services = super::linux::services_of(exe);
    replace(exe, data)?;
    #[cfg(target_os = "linux")]
    {
        super::linux::refresh_docs(exe);
        super::linux::restart(&services)?;
    }
    Ok(())
}

fn replace(exe: &Path, data: &[u8]) -> Result<()> {
    let new = beside(exe, NEW)?;
    let done = write(&new, exe, data)
        .and_then(|()| runs(&new))
        .and_then(|()| exchange(&new, exe));
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done
}

fn write(new: &Path, exe: &Path, data: &[u8]) -> Result<()> {
    let context = || format!("writing {}", new.display());
    let mut file = create(new).with_context(context)?;
    file.write_all(data).with_context(context)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // The umask does not apply to it, and its owner stays.
        let old = std::fs::metadata(exe)?;
        if rustix::process::geteuid().is_root() {
            std::os::unix::fs::fchown(&file, Some(old.uid()), Some(old.gid()))?;
        }
        file.set_permissions(std::fs::Permissions::from_mode(old.mode() & 0o777))?;
    }
    #[cfg(not(unix))]
    let _ = exe;
    file.sync_all().with_context(context)
}

/// The new program starts on this system (its libraries are recent enough).
fn runs(new: &Path) -> Result<()> {
    let start = || std::process::Command::new(new).arg("--version").output();
    let mut out = start();
    // Another thread that starts a program holds the file open for a moment.
    for _ in 0..20 {
        if !matches!(&out, Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        out = start();
    }
    let out = out.context("the new version does not start on this system")?;
    if !out.status.success() {
        bail!(
            "the new version does not start on this system: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn exchange(new: &Path, exe: &Path) -> Result<()> {
    std::fs::rename(new, exe).with_context(|| format!("replacing {}", exe.display()))
}

/// Windows renames a running program, but does not replace it: the earlier
/// one stays beside it until the next update.
#[cfg(windows)]
fn exchange(new: &Path, exe: &Path) -> Result<()> {
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).with_context(|| format!("replacing {}", exe.display()))?;
    if let Err(e) = std::fs::rename(new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e).with_context(|| format!("replacing {}", exe.display()));
    }
    Ok(())
}

/// An error unless only root can change `exe`, or a folder it is in.
#[cfg(unix)]
pub(super) fn only_roots(exe: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for p in exe.ancestors() {
        let m = std::fs::metadata(p).with_context(|| p.display().to_string())?;
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            bail!(
                "automatic updates require a program that only root can change, and other users can change {}",
                p.display()
            );
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_program_that_runs_replaces_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotesync");
        std::fs::write(&exe, "old").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(may_replace(&exe));

        assert!(replace(&exe, b"#!/bin/sh\necho broken >&2; exit 3\n").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let good = b"#!/bin/sh\necho 9.9.9\n";
        replace(&exe, good).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), good);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // A user's folder: not for updates as root.
        assert!(only_roots(&exe).is_err());
        assert!(only_roots(Path::new("/usr/bin/env")).is_ok());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_running_program_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotesync.exe");
        let new = dir.path().join(NEW);
        let windows = std::env::var_os("SystemRoot").unwrap();
        std::fs::copy(Path::new(&windows).join(r"System32\ping.exe"), &exe).unwrap();
        let mut running = std::process::Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(may_replace(&exe));
        std::fs::write(&new, "new").unwrap();
        exchange(&new, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        running.kill().unwrap();
        running.wait().unwrap();
        // The one left goes with the next update.
        std::fs::write(&new, "newer").unwrap();
        exchange(&new, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"newer");
    }
}
