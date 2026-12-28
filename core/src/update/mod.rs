//! `remotesync update`: the command line's and the host device's updates
//! from the project's releases. The app has its own updater
//! (`src-tauri/src/update.rs`), and so has the server.
//!
//! - **What is installed** decides the file ([`Installed`]): a `.deb` for
//!   the `remotesync-cli` and `remotesync-host` packages, the program alone
//!   where it was copied or `install.sh --cli` put it, and the installer for
//!   RemoteSync Host on Windows.
//! - **Every file is signed** with the updater key, and states its version
//!   and its name (see [`release`]).
//! - **The installation runs apart** from this command: it restarts
//!   RemoteSync, and with it the connection the command may run over.
//! - **Automatic updates** are off by default. Turned on, the system starts
//!   `update --scheduled` once a night as root (SYSTEM on Windows), which
//!   waits until nothing is going on ([`crate::busy`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::busy::Busy;
use crate::cli::Update;
use crate::ipc::{self, IpcRequest};

#[cfg(target_os = "linux")]
mod linux;
mod program;
mod release;
#[cfg(windows)]
mod windows;

use release::{Offer, Wanted};

/// How often a scheduled update asks again whether something is going on,
/// and how many times before it leaves the update to the next night.
const ASK_EVERY: Duration = Duration::from_secs(5 * 60);
const ASK_TIMES: u32 = 72;
/// The longest a node may take to say what is going on.
#[cfg(any(windows, target_os = "linux"))]
const ANSWER: Duration = Duration::from_secs(15);

/// How this program was installed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Installed {
    /// Updated in some other way, which this describes.
    Otherwise(&'static str),
    /// A Debian package.
    #[cfg(target_os = "linux")]
    Package(Wanted),
    /// The program alone.
    Program(Wanted, PathBuf),
    /// RemoteSync Host on Windows.
    #[cfg(windows)]
    Host(Wanted),
}

const BY_APP: &str = "This program is part of the RemoteSync app, which is updated under Settings → About in the app.";
#[cfg(target_os = "linux")]
const BY_PACKAGES: &str =
    "RemoteSync was installed by the system's package manager. Update it with the package manager.";

/// The file for the program alone on this system.
fn program_file() -> Option<Wanted> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(Wanted {
            key: "cli-linux-x86_64",
            file: "remotesync-cli-linux-x86_64",
        }),
        ("macos", "aarch64") => Some(Wanted {
            key: "cli-darwin-aarch64",
            file: "remotesync-cli-macos-aarch64",
        }),
        ("windows", "x86_64") => Some(Wanted {
            key: "cli-windows-x86_64",
            file: "remotesync-cli-windows-x86_64.exe",
        }),
        _ => None,
    }
}

fn host_device() -> bool {
    crate::desktop::part().is_some_and(|p| p.host())
}

fn installed() -> Result<Installed> {
    if !crate::cli::is_terminal_build() {
        return Ok(Installed::Otherwise(BY_APP));
    }
    let exe = crate::fsutil::current_exe()?;
    // Not on Windows, whose full paths have a prefix (`\\?\`).
    #[cfg(unix)]
    let exe = exe.canonicalize().unwrap_or(exe);
    #[cfg(target_os = "linux")]
    if let Some(by) = linux::packaged(&exe)? {
        return Ok(by);
    }
    #[cfg(windows)]
    if let Some(by) = windows::packaged(&exe)? {
        return Ok(by);
    }
    #[cfg(target_os = "macos")]
    if exe.components().any(|c| c.as_os_str() == "Contents") {
        return Ok(Installed::Otherwise(BY_APP));
    }
    if host_device() {
        bail!("RemoteSync Host was not installed from its package, and cannot be updated");
    }
    let Some(wanted) = program_file() else {
        bail!(
            "releases have no update file for this system ({} on {})",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    };
    Ok(Installed::Program(wanted, exe))
}

/// This build's version, without the commit after it.
fn current() -> &'static str {
    crate::cli::build()
        .split_whitespace()
        .next()
        .unwrap_or_default()
}

pub fn run(what: Update) -> Result<()> {
    if what.busy {
        return say_busy();
    }
    if let Some(setting) = &what.automatic {
        return automatic(setting);
    }
    let installed = installed()?;
    let wanted = match &installed {
        Installed::Otherwise(how) => {
            println!("{how}");
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Installed::Package(w) => *w,
        #[cfg(windows)]
        Installed::Host(w) => *w,
        Installed::Program(w, _) => *w,
    };
    let rt = crate::cli::runtime()?;
    let Some(offer) = rt.block_on(release::latest(wanted, current()))? else {
        tell(
            what.scheduled,
            &format!("RemoteSync {} is up to date.", current()),
        );
        return Ok(());
    };
    tell(
        what.scheduled,
        &format!(
            "RemoteSync {} is available (installed: {}).",
            offer.version,
            current()
        ),
    );
    if what.check {
        if let Some(n) = &offer.notes {
            println!("\n{}", n.trim());
        }
        return Ok(());
    }
    permitted(&installed)?;
    if what.scheduled {
        trusted(&installed)?;
        let data = rt.block_on(release::download(&offer))?;
        if !idle() {
            log::info!("The update is postponed until the next check.");
            return Ok(());
        }
        return install(&installed, &offer, &data, true);
    }
    if let Some(n) = &offer.notes {
        println!("\n{}\n", n.trim());
    }
    if !what.yes && !confirmed()? {
        println!("RemoteSync was not updated.");
        return Ok(());
    }
    println!("Downloading {}", offer.url);
    let data = rt.block_on(release::download(&offer))?;
    install(&installed, &offer, &data, false)
}

/// To the terminal, or, from the system's schedule, to the log.
fn tell(scheduled: bool, text: &str) {
    if scheduled {
        log::info!("{text}");
    } else {
        println!("{text}");
    }
}

fn confirmed() -> Result<bool> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        bail!("the update requires confirmation in a terminal, or --yes");
    }
    print!(
        "Transfers, remote desktop sessions and SSH connections through RemoteSync are interrupted.\nInstall the update? [y/N] "
    );
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn is_admin() -> bool {
    #[cfg(unix)]
    return rustix::process::geteuid().is_root();
    #[cfg(windows)]
    return crate::signin::elevated();
}

/// What to run instead, where this requires an administrator.
fn needs_admin(command: &str) -> anyhow::Error {
    if cfg!(windows) {
        anyhow::anyhow!("this command requires a terminal opened as administrator")
    } else {
        anyhow::anyhow!("this command requires root: sudo {command}")
    }
}

/// Before anything is downloaded: whether this user may install it.
fn permitted(installed: &Installed) -> Result<()> {
    let may = match installed {
        Installed::Program(_, exe) => program::may_replace(exe),
        _ => is_admin(),
    };
    if !may {
        return Err(needs_admin("remotesync update"));
    }
    Ok(())
}

/// The system's schedule runs this program as root, and what it downloads
/// after it: only where nobody else can change the program.
fn trusted(installed: &Installed) -> Result<()> {
    match installed {
        #[cfg(unix)]
        Installed::Program(_, exe) => program::only_roots(exe),
        _ => Ok(()),
    }
}

fn install(installed: &Installed, offer: &Offer, data: &[u8], scheduled: bool) -> Result<()> {
    match installed {
        Installed::Otherwise(_) => return Ok(()),
        #[cfg(target_os = "linux")]
        Installed::Package(w) => linux::install(&w.name(&offer.version), data)?,
        #[cfg(windows)]
        Installed::Host(_) => {
            windows::install(data)?;
            // This program is replaced too: it must not run any longer.
            tell(
                scheduled,
                &format!(
                    "RemoteSync {} is being installed, which takes about a minute. The device restarts its connections.",
                    offer.version
                ),
            );
            return Ok(());
        }
        Installed::Program(_, exe) => program::install(exe, data)?,
    }
    tell(
        scheduled,
        &format!("RemoteSync was updated to {}.", offer.version),
    );
    // One started by hand: root restarts the service's.
    if is_admin() {
        return Ok(());
    }
    let running = ipc::request(&crate::config::home_dir(), &IpcRequest::Build);
    if let Ok(Some(r)) = running
        && r.ok
        && r.message == crate::cli::version_line()
    {
        tell(
            scheduled,
            "The running RemoteSync uses the earlier version until it is restarted.",
        );
    }
    Ok(())
}

/// Waits until nothing is going on; false if that takes too long.
fn idle() -> bool {
    for n in 0..ASK_TIMES {
        let Some(b) = going_on() else { return true };
        if n == 0 {
            log::info!("The update waits: {}.", b.text());
        }
        std::thread::sleep(ASK_EVERY);
    }
    false
}

/// What goes on in the nodes the system runs.
fn going_on() -> Option<Busy> {
    #[cfg(target_os = "linux")]
    return linux::nodes().into_iter().find_map(asked);
    #[cfg(windows)]
    return windows::node().and_then(asked);
    #[cfg(not(any(windows, target_os = "linux")))]
    return None;
}

/// `node`: this program, set to run with the user and the home of a node.
/// What goes on there: none too if it does not answer.
#[cfg(any(windows, target_os = "linux"))]
fn asked(mut node: std::process::Command) -> Option<Busy> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = node
        .args(["update", "--busy"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let end = std::time::Instant::now() + ANSWER;
    while !matches!(child.try_wait(), Ok(Some(_))) {
        if std::time::Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut said = String::new();
    child
        .stdout
        .take()?
        .take(100)
        .read_to_string(&mut said)
        .ok()?;
    Busy::from_word(&said)
}

/// `update --busy`: what goes on in this home's node, as a word.
fn say_busy() -> Result<()> {
    if let Some(r) = ipc::request(&crate::config::home_dir(), &IpcRequest::Busy)?
        && r.ok
    {
        println!("{}", r.message);
    }
    Ok(())
}

/// `update --automatic on|off|status`.
fn automatic(setting: &str) -> Result<()> {
    if let Installed::Otherwise(how) = installed()? {
        bail!("{how}");
    }
    #[cfg(target_os = "linux")]
    use linux as system;
    #[cfg(windows)]
    use windows as system;
    #[cfg(any(windows, target_os = "linux"))]
    {
        if cfg!(windows) && !host_device() {
            bail!("automatic updates on Windows are supported only by RemoteSync Host and the app");
        }
        if setting != "status" {
            if !is_admin() {
                return Err(needs_admin(&format!(
                    "remotesync update --automatic {setting}"
                )));
            }
            let on = setting == "on";
            if on {
                trusted(&installed()?)?;
            }
            system::schedule(on)?;
        }
        println!(
            "Automatic updates: {}",
            if system::scheduled() { "on" } else { "off" }
        );
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = setting;
        bail!("automatic updates of the command line are supported only on Linux and Windows")
    }
}

/// Runs `cmd`; its error output if it fails.
#[cfg(target_os = "linux")]
fn succeed(cmd: &mut std::process::Command) -> Result<String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd.output().with_context(|| format!("running {name}"))?;
    if !out.status.success() {
        bail!(
            "{name} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `name` in the folder of `exe`.
fn beside(exe: &Path, name: &str) -> Result<PathBuf> {
    Ok(exe
        .parent()
        .context("the program has no folder")?
        .join(name))
}
