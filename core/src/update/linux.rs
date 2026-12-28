//! Linux: packages, the services that run RemoteSync, and the timer of
//! automatic updates.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{BY_APP, BY_PACKAGES, Installed, Wanted, succeed};

/// Root's: the update from its download until it is installed.
const FOLDER: &str = "/var/cache/remotesync-update";
/// The unit an installation runs in.
const INSTALLATION: &str = "remotesync-update-install";
const SERVICE: &str = "/etc/systemd/system/remotesync-update.service";
const TIMER: &str = "/etc/systemd/system/remotesync-update.timer";
const TIMER_NAME: &str = "remotesync-update.timer";
/// Where `install.sh --cli` puts the program, its manual pages and its
/// completions.
const SCRIPTS: &str = "/usr/local/bin/remotesync";
const SHARE: &str = "/usr/local/share";

/// Installs the package `$1`, and removes the file. apt also installs what
/// the new version requires; it never removes another package for it.
const INSTALL: &str = r#"
if command -v apt-get >/dev/null 2>&1; then
  apt-get install -y --no-remove -o DPkg::Lock::Timeout=300 "$1"
else
  dpkg -i "$1"
fi
status=$?
rm -f "$1"
exit $status
"#;

/// The package or package manager `exe` is from; none: it was copied.
pub(super) fn packaged(exe: &Path) -> Result<Option<Installed>> {
    // "<package>: <path>", or an error where no package has it.
    let owner = Command::new("dpkg-query")
        .arg("-S")
        .arg(exe)
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    match owner {
        Some(o) => by_package(&o, std::env::consts::ARCH).map(Some),
        // Nothing else puts it there.
        None if exe.starts_with("/usr/bin") => Ok(Some(Installed::Otherwise(BY_PACKAGES))),
        None => Ok(None),
    }
}

fn by_package(owner: &str, arch: &str) -> Result<Installed> {
    let name = owner.split([':', ',']).next().unwrap_or_default().trim();
    let wanted = match (name, arch) {
        ("remote-sync", _) => return Ok(Installed::Otherwise(BY_APP)),
        ("remotesync-cli", "x86_64") => Wanted {
            key: "cli-linux-x86_64-deb",
            file: "remotesync-cli_{debian}_amd64.deb",
        },
        ("remotesync-cli", "aarch64") => Wanted {
            key: "cli-linux-aarch64-deb",
            file: "remotesync-cli_{debian}_arm64.deb",
        },
        ("remotesync-host", "x86_64") => Wanted {
            key: "host-linux-x86_64-deb",
            file: "remotesync-host_{debian}_amd64.deb",
        },
        _ => bail!("releases have no update file for the package {name} on {arch}"),
    };
    Ok(Installed::Package(wanted))
}

fn systemd() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

/// Installs the package `data`, in a unit of its own: RemoteSync restarts,
/// and this command, which may run over it, can end before that is done.
pub(super) fn install(name: &str, data: &[u8]) -> Result<()> {
    let file = keep(name, data)?;
    let started = chrono::Utc::now().timestamp();
    let mut cmd = if systemd() {
        let mut c = Command::new("systemd-run");
        c.args(["--quiet", "--collect", "--wait"])
            .arg(format!("--unit={INSTALLATION}"))
            .args([
                "--setenv=DEBIAN_FRONTEND=noninteractive",
                "--setenv=NEEDRESTART_SUSPEND=1",
                "--",
                "/bin/sh",
            ]);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.env("DEBIAN_FRONTEND", "noninteractive");
        c
    };
    let status = cmd
        .args(["-c", INSTALL, "remotesync-update"])
        .arg(&file)
        .status()
        .context("installing the package")?;
    if status.success() {
        return Ok(());
    }
    let log = Command::new("journalctl")
        .args(["--no-pager", "-o", "cat", "-u", INSTALLATION])
        .arg(format!("--since=@{started}"))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    bail!("the package was not installed ({status})\n{log}")
}

/// `data` as the file `name` in [`FOLDER`].
fn keep(name: &str, data: &[u8]) -> Result<PathBuf> {
    let dir = Path::new(FOLDER);
    // In root's /var/cache. What an earlier update left goes.
    let _ = std::fs::remove_dir_all(dir);
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("creating {FOLDER}"))?;
    let path = dir.join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The running units with a node, and the process of each.
fn units() -> Vec<(String, u32)> {
    let Ok(out) = succeed(Command::new("systemctl").args([
        "list-units",
        "--type=service",
        "--state=active",
        "--plain",
        "--no-legend",
        "remotesync@*.service",
        "remotesync-host.service",
    ])) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|unit| {
            let pid = succeed(Command::new("systemctl").args([
                "show",
                "--property=MainPID",
                "--value",
                unit,
            ]))
            .ok()?;
            let pid = pid.trim().parse().ok().filter(|p| *p != 0)?;
            Some((unit.to_string(), pid))
        })
        .collect()
}

/// This program, for each running node, with the node's user and home.
pub(super) fn nodes() -> Vec<Command> {
    units()
        .into_iter()
        .filter_map(|(_, pid)| node(pid))
        .collect()
}

fn node(pid: u32) -> Option<Command> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let id = |field: &str| -> Option<u32> {
        let line = status.lines().find_map(|l| l.strip_prefix(field))?;
        line.split_whitespace().next()?.parse().ok()
    };
    let mut cmd = Command::new(crate::fsutil::current_exe().ok()?);
    cmd.env_clear().uid(id("Uid:")?).gid(id("Gid:")?);
    let vars = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    for var in vars.split(|b| *b == 0) {
        for name in ["HOME", "XDG_CONFIG_HOME", "REMOTESYNC_HOME"] {
            let value = var
                .strip_prefix(name.as_bytes())
                .and_then(|v| v.strip_prefix(b"="));
            if let Some(v) = value {
                cmd.env(name, OsStr::from_bytes(v));
            }
        }
    }
    cmd.current_dir("/");
    Some(cmd)
}

/// The running units that run the program `exe`.
pub(super) fn services_of(exe: &Path) -> Vec<String> {
    units()
        .into_iter()
        .filter(|(_, pid)| std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|e| e == exe))
        .map(|(unit, _)| unit)
        .collect()
}

/// Restarts `units`, without waiting: this command may run over one.
pub(super) fn restart(units: &[String]) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    succeed(
        Command::new("systemctl")
            .args(["restart", "--no-block"])
            .args(units),
    )
    .context("restarting RemoteSync")?;
    Ok(())
}

/// The manual pages and completions `install.sh --cli` installed, for the
/// new version.
pub(super) fn refresh_docs(exe: &Path) {
    let man = Path::new(SHARE).join("man/man1");
    if exe != Path::new(SCRIPTS) || !man.join("remotesync.1").is_file() {
        return;
    }
    if let Err(e) = docs(exe, &man) {
        log::warn!("the manual pages and completions were not updated: {e:#}");
    }
}

fn docs(exe: &Path, man: &Path) -> Result<()> {
    let dir = Path::new(FOLDER);
    let _ = std::fs::remove_dir_all(dir);
    std::fs::DirBuilder::new().mode(0o755).create(dir)?;
    succeed(Command::new(exe).arg("gen-docs").arg(dir))?;
    for old in std::fs::read_dir(man)?.flatten() {
        let name = old.file_name();
        let name = name.to_string_lossy();
        let ours = ["remotesync.1", "rss.1"].contains(&&*name)
            || ((name.starts_with("remotesync-") || name.starts_with("rss-"))
                && name.ends_with(".1")
                && !name.starts_with("remotesync-server"));
        if ours {
            let _ = std::fs::remove_file(old.path());
        }
    }
    for page in std::fs::read_dir(dir.join("man"))?.flatten() {
        std::fs::copy(page.path(), man.join(page.file_name()))?;
    }
    for (file, to) in [
        ("remotesync.bash", "bash-completion/completions/remotesync"),
        ("_remotesync", "zsh/site-functions/_remotesync"),
        (
            "remotesync.fish",
            "fish/vendor_completions.d/remotesync.fish",
        ),
        ("rss.bash", "bash-completion/completions/rss"),
        ("_rss", "zsh/site-functions/_rss"),
        ("rss.fish", "fish/vendor_completions.d/rss.fish"),
    ] {
        let to = Path::new(SHARE).join(to);
        // Only what was installed.
        if to.is_file() {
            std::fs::copy(dir.join("completions").join(file), to)?;
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

fn service_unit(exe: &Path) -> Result<String> {
    let exe = exe.to_str().filter(|e| {
        e.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
    });
    let exe = exe.context("automatic updates require a program path without special characters")?;
    Ok(format!(
        "# Automatic updates of RemoteSync (remotesync update --automatic on).\n\
         [Unit]\n\
         Description=RemoteSync update\n\
         Documentation=https://github.com/sunipkm/remotesync\n\
         Wants=network-online.target\n\
         After=network-online.target\n\
         ConditionPathExists={exe}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={exe} update --scheduled\n\
         TimeoutStartSec=8h\n"
    ))
}

const TIMER_UNIT: &str = "\
# Automatic updates of RemoteSync (remotesync update --automatic on).
[Unit]
Description=RemoteSync update every night

[Timer]
OnCalendar=*-*-* 03:00:00
RandomizedDelaySec=2h
Persistent=true

[Install]
WantedBy=timers.target
";

/// Turns the timer on or off.
pub(super) fn schedule(on: bool) -> Result<()> {
    if !systemd() {
        bail!("automatic updates require systemd, which is not running on this device");
    }
    if on {
        let exe = crate::fsutil::current_exe()?;
        let exe = exe.canonicalize().unwrap_or(exe);
        std::fs::write(SERVICE, service_unit(&exe)?).context(SERVICE)?;
        std::fs::write(TIMER, TIMER_UNIT).context(TIMER)?;
        succeed(Command::new("systemctl").arg("daemon-reload"))?;
        succeed(Command::new("systemctl").args(["enable", "--now", TIMER_NAME]))?;
        return Ok(());
    }
    if Path::new(TIMER).exists() {
        succeed(Command::new("systemctl").args(["disable", "--now", TIMER_NAME]))?;
    }
    for f in [TIMER, SERVICE] {
        match std::fs::remove_file(f) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).context(f),
            _ => {}
        }
    }
    succeed(Command::new("systemctl").arg("daemon-reload"))?;
    Ok(())
}

pub(super) fn scheduled() -> bool {
    Command::new("systemctl")
        .args(["is-enabled", "--quiet", TIMER_NAME])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_decides_the_file() {
        let of = |o: &str, a: &str| by_package(o, a);
        let Installed::Package(w) = of("remotesync-host: /usr/bin/remotesync\n", "x86_64").unwrap()
        else {
            panic!("not a package");
        };
        assert_eq!(w.name("0.4.2"), "remotesync-host_0.4.2_amd64.deb");
        let Installed::Package(w) = of("remotesync-cli: /usr/bin/remotesync\n", "aarch64").unwrap()
        else {
            panic!("not a package");
        };
        assert_eq!(w.name("0.4.2"), "remotesync-cli_0.4.2_arm64.deb");
        assert_eq!(
            of("remote-sync: /usr/bin/remotesync\n", "x86_64").unwrap(),
            Installed::Otherwise(BY_APP)
        );
        assert!(of("remotesync-host: /usr/bin/remotesync\n", "aarch64").is_err());
        assert!(of("other: /usr/bin/remotesync\n", "x86_64").is_err());
    }

    #[test]
    fn units_name_the_program() {
        let u = service_unit(Path::new("/usr/bin/remotesync")).unwrap();
        assert!(u.contains("\nExecStart=/usr/bin/remotesync update --scheduled\n"));
        assert!(service_unit(Path::new("/opt/a b/remotesync")).is_err());
    }
}
