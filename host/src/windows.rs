//! The host device's commands on Windows. The service runs its node (see
//! `remotesync_core::winservice::host`); an administrator's
//! `remotesync host <command>` runs any command with the host device's
//! home, whose node admits administrators.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context, Result, bail};
use remotesync_core::winservice::host;

const USAGE: &str = "\
usage: remotesync host downloads              Shows the folder for received files
       remotesync host downloads <folder>
       remotesync host downloads --default    Restores the default folder

Received files inherit the permissions of the folder.
These commands require a terminal opened as administrator.";

/// The service's node: its home, before anything reads it.
pub fn prepare() {
    let service = std::env::args_os().nth(1).is_some_and(|a| a == "daemon")
        && std::env::args_os().any(|a| a == "--identity-stdin");
    if service {
        // SAFETY: the start of the program, before it has a second thread.
        unsafe { std::env::set_var("REMOTESYNC_HOME", host::home()) };
    }
}

pub fn run(rest: &[OsString]) -> Result<i32> {
    if !remotesync_core::signin::elevated() {
        bail!("this command requires a terminal opened as administrator");
    }
    match rest.split_first() {
        Some((first, args)) if first == "downloads" => downloads(args).map(|()| 0),
        _ => {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(rest)
                .env("REMOTESYNC_HOME", host::home())
                .status()
                .context("running the command as the host device")?;
            Ok(status.code().unwrap_or(1))
        }
    }
}

fn downloads(args: &[OsString]) -> Result<()> {
    match args {
        [] => {}
        [a] if a == "--default" => {
            host::set_downloads(None)?;
            host::restart()?;
        }
        [a] if !a.to_string_lossy().starts_with('-') => {
            let folder = allowed(Path::new(a))?;
            if !folder.is_dir() {
                bail!("{} is not a folder", folder.display());
            }
            host::set_downloads(Some(&folder))?;
            host::restart()?;
        }
        _ => bail!("{USAGE}"),
    }
    println!(
        "Folder for received files: {}\nReceived files inherit the permissions of the folder.",
        host::downloads().display()
    );
    Ok(())
}

/// `folder` in full, if received files may go there: not a folder of the
/// system's nor one that holds one, and on a drive of this computer, as the
/// node's account has no access to other computers.
fn allowed(folder: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(folder)?;
    // Where links lead counts.
    let full = match full.canonicalize() {
        Ok(real) => match real.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
            _ => real,
        },
        Err(_) => full,
    };
    let local = matches!(
        full.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_))
    );
    if !local {
        bail!("{} is not on a drive of this computer", full.display());
    }
    let system = [
        "SystemRoot",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ];
    let within = |a: &Path, b: &Path| {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(a).starts_with(lower(b))
    };
    let users = std::env::var_os("PUBLIC")
        .map(PathBuf::from)
        .and_then(|p| Some(p.parent()?.to_path_buf()));
    let held = system
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .any(|s| within(&full, &s) || within(&s, &full));
    if held || full.parent().is_none() || users.is_some_and(|u| within(&u, &full)) {
        bail!(
            "{} is a system folder, which cannot hold received files",
            full.display()
        );
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_of_the_system_are_refused() {
        for bad in [
            r"C:\",
            r"C:\Windows",
            r"c:\windows\Temp",
            r"C:\Program Files\X",
            r"C:\ProgramData",
            r"C:\Users",
            r"\\server\share\x",
        ] {
            assert!(allowed(Path::new(bad)).is_err(), "{bad}");
        }
        allowed(Path::new(r"C:\Users\Public\Downloads")).unwrap();
    }
}
