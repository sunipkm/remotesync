//! `rss`, the RemoteSync Shell: ssh, tunnels and copies to your devices,
//! through RemoteSync, with short commands. The same program as
//! `remotesync`, run under the name `rss` (a link the packages, `install.sh
//! --cli` and the macOS command line install make), or as `remotesync rss
//! …`.
//!
//! - `rss laptop [ssh arguments]`: ssh, through RemoteSync (your own ssh,
//!   keys and options; no ssh config entries needed)
//! - `rss cp ./photos laptop:Home/Pictures`, `rss cp laptop:Home/x.pdf .`
//! - `rss tunnel here:8080 to laptop:80`
//! - `rss list` (your devices), `rss ls laptop:Home`, `rss copy-id laptop`
//! - `rss auth login | logout | status`
//!
//! Each maps to a `remotesync` command (which runs in the user's running
//! RemoteSync when there is one), except ssh, which runs `ssh` itself.

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "rss",
    about = "RemoteSync Shell: ssh, tunnels and copies to your devices, through RemoteSync",
    after_help = "rss DEVICE [ssh arguments] runs ssh to one of your devices (for example, \
                  rss laptop, rss me@laptop uptime, rss laptop -L 8080:localhost:80).",
    allow_external_subcommands = true
)]
pub struct Rss {
    #[command(subcommand)]
    cmd: Option<RssCmd>,
}

#[derive(Subcommand)]
enum RssCmd {
    /// Sign in to your RemoteSync account, or sign out.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Copy to or from a device: SRC… DEVICE:PATH, or DEVICE:PATH… DEST.
    /// Only changes are transferred, and interrupted transfers resume.
    Cp {
        #[arg(required = true, num_args = 2..)]
        paths: Vec<String>,
        /// Make the destination match the source by deleting what the source does not have.
        #[arg(long)]
        mirror: bool,
        /// Also copy files that .gitignore excludes.
        #[arg(long)]
        include_ignored: bool,
    },
    /// Forward ports.
    /// `here:8080 to laptop:80` makes a port on this device reach a port on the other device.
    /// `laptop:9000 to here:3000` forwards in the opposite direction.
    /// `udp:` selects UDP, and several rules may be given at once.
    /// Runs until Ctrl+C.
    Tunnel {
        /// Also reach `here:` services on this network, not only on this
        /// computer.
        #[arg(long)]
        lan: bool,
        #[arg(required = true, num_args = 1..)]
        rule: Vec<String>,
    },
    /// List a device's folder: DEVICE[:PATH].
    Ls {
        target: String,
        /// Include hidden files.
        #[arg(short, long)]
        all: bool,
    },
    /// List your devices, and collaborators' devices that permit you access over SSH or tunnels, with whether each is reachable.
    List,
    /// Measure the speed and latency to a device, idle and while transferring.
    Speedtest {
        device: String,
        /// Megabytes each way.
        #[arg(long, default_value_t = crate::speed::DEFAULT_MB)]
        mb: u64,
    },
    /// Add your ssh public key to authorized_keys on a device, including a Windows device.
    /// Logs in with ssh first.
    CopyId {
        /// [USER@]DEVICE (a collaborator's: NAME@SPONSOR)
        device: String,
        /// The public key (default: ~/.ssh/id_ed25519.pub, id_ecdsa.pub or
        /// id_rsa.pub).
        #[arg(short = 'i')]
        key: Option<std::path::PathBuf>,
    },
    /// Print completions for a shell: `source <(rss completions zsh)`.
    Completions { shell: clap_complete::Shell },
    #[command(external_subcommand)]
    Ssh(Vec<OsString>),
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Sign in.
    /// Unless an option selects the method, asks for one: a code to enter on GitHub, a GitHub token, or an enrollment key from one of your devices.
    Login {
        /// The coordination server, such as https://sync.example.org.
        /// Asked for if not given and not signed in before.
        server: Option<String>,
        /// Sign in with a web browser on any device, by entering a code.
        #[arg(long, conflicts_with_all = ["with_token", "key"])]
        web: bool,
        /// Read a GitHub token from standard input, for scripts: `rss auth login
        /// --with-token < token.txt`.
        #[arg(long, conflicts_with = "key")]
        with_token: bool,
        /// An enrollment key (`rsk_…`) made on one of your devices.
        #[arg(long)]
        key: Option<String>,
    },
    /// Sign out.
    /// This device leaves the account.
    Logout,
    /// Show which account is signed in, and on which server.
    Status,
}

/// The `rss` command line, for completions and man pages.
pub fn command() -> clap::Command {
    use clap::CommandFactory;
    Rss::command().version(crate::cli::version_line())
}

/// A remote path: `DEVICE:PATH` (not a Windows drive like `C:\`, nor a
/// path with a `/` before its first `:`).
fn remote(arg: &str) -> Option<(&str, &str)> {
    let (host, path) = arg.split_once(':')?;
    if host.is_empty() || host.contains(['/', '\\']) {
        return None;
    }
    if cfg!(windows) && host.len() == 1 {
        return None;
    }
    Some((host, path))
}

/// What `remotesync` runs for `rss cp`.
fn cp_args(paths: &[String], mirror: bool, ignored: bool) -> Result<Vec<String>> {
    let Some((dst, srcs)) = paths.split_last() else {
        bail!("give what to copy, and where");
    };
    let mut args: Vec<String> = Vec::new();
    match remote(dst) {
        Some((host, to)) => {
            if srcs.iter().any(|s| remote(s).is_some()) {
                bail!(
                    "copying from one device to another is not supported: copy through this device"
                );
            }
            args.extend(["push".into(), host.into()]);
            args.extend(srcs.iter().cloned());
            if !to.is_empty() {
                args.extend(["--to".into(), to.into()]);
            }
        }
        None => {
            let remotes: Vec<(&str, &str)> = srcs.iter().filter_map(|s| remote(s)).collect();
            if remotes.len() != srcs.len() {
                bail!(
                    "the source or the destination must be a device: DEVICE:PATH (for example, laptop:Home/notes.txt)"
                );
            }
            let Some(&(host, _)) = remotes.first() else {
                bail!("nothing to copy");
            };
            if remotes.iter().any(|(h, _)| *h != host) {
                bail!("copy from one device at a time");
            }
            args.extend(["pull".into(), host.into()]);
            args.extend(remotes.iter().map(|(_, p)| p.to_string()));
            args.extend(["--to".into(), dst.clone()]);
        }
    }
    if mirror {
        args.push("--delete".into());
    }
    if ignored {
        args.push("--include-ignored".into());
    }
    Ok(args)
}

/// `proxy DEVICE PORT` (PORT a number): see [`main`].
fn proxy_args(args: &[OsString]) -> Option<(&str, &str)> {
    match args {
        [p, device, port] if p == "proxy" => {
            let port = port.to_str()?;
            port.parse::<u16>().ok()?;
            Some((device.to_str()?, port))
        }
        _ => None,
    }
}

/// `rss …`, as run: `args` without the program's name.
pub fn main(args: Vec<OsString>) -> ! {
    // ssh's ProxyCommand, when this program runs as `rss` (see
    // `ssh_options`): `rss proxy DEVICE PORT`. Kept out of the commands
    // (and so their completions).
    if let Some((device, port)) = proxy_args(&args) {
        let argv = ["remotesync", "tunnel", device, port].map(String::from);
        crate::cli::run_args(argv.to_vec());
        std::process::exit(0)
    }
    // ssh's options before the device (`rss -p 2222 laptop`): ssh's.
    let first = args.first().and_then(|a| a.to_str()).unwrap_or_default();
    if first.starts_with('-') && !matches!(first, "-h" | "--help" | "-V" | "--version") {
        let code = ssh(args).unwrap_or_else(|e| {
            eprintln!("rss: {e:#}");
            1
        });
        std::process::exit(code);
    }
    use clap::FromArgMatches;
    let parsed = command()
        .try_get_matches_from(std::iter::once(OsString::from("rss")).chain(args))
        .and_then(|m| Rss::from_arg_matches(&m));
    let rss = parsed.unwrap_or_else(|e| e.exit());
    let code = match run(rss) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rss: {e:#}");
            1
        }
    };
    std::process::exit(code)
}

fn run(rss: Rss) -> Result<i32> {
    let remotesync = |args: Vec<String>| -> Result<i32> {
        let mut argv = vec!["remotesync".to_string()];
        argv.extend(args);
        crate::cli::run_args(argv);
        Ok(0)
    };
    match rss.cmd {
        None => {
            eprintln!(
                "rss: no device given. Run `rss DEVICE` to connect with ssh, `rss list` to list \
                 your devices, or `rss --help` for all commands."
            );
            Ok(2)
        }
        Some(RssCmd::List) => remotesync(vec!["devices".into(), "--ssh".into()]),
        Some(RssCmd::Speedtest { device, mb }) => remotesync(vec![
            "speedtest".into(),
            device,
            "--mb".into(),
            mb.to_string(),
        ]),
        Some(RssCmd::Auth { cmd }) => match cmd {
            AuthCmd::Login {
                server,
                web,
                with_token,
                key,
            } => crate::account_cli::rss_login(server, web, with_token, key),
            AuthCmd::Logout => remotesync(vec!["logout".into()]),
            AuthCmd::Status => remotesync(vec!["account".into(), "status".into()]),
        },
        Some(RssCmd::Cp {
            paths,
            mirror,
            include_ignored,
        }) => remotesync(cp_args(&paths, mirror, include_ignored)?),
        Some(RssCmd::Tunnel { lan, rule }) => {
            let mut args = vec!["forward".to_string()];
            if lan {
                args.push("--lan".into());
            }
            args.extend(rule);
            remotesync(args)
        }
        Some(RssCmd::Ls { target, all }) => {
            let (host, path) = remote(&target).unwrap_or((target.as_str(), ""));
            let mut args = vec!["ls".to_string(), host.into(), path.into()];
            if all {
                args.push("--all".into());
            }
            remotesync(args)
        }
        Some(RssCmd::CopyId { device, key }) => copy_id(&device, key.as_deref()),
        Some(RssCmd::Completions { shell }) => {
            crate::docs::completions(command(), shell, &mut std::io::stdout());
            Ok(0)
        }
        Some(RssCmd::Ssh(args)) => ssh(args),
    }
}

/// The ssh options that take the RemoteSync way to `device`, under the host
/// key name the ssh config entries use (one known_hosts entry for both).
///
/// `exe` runs as `rss` when that's its name (a link on macOS keeps it, and
/// rss.exe on Windows is a copy), so its proxy command is then `proxy`.
fn ssh_options(exe: &Path, device: &str) -> Result<Vec<String>> {
    let alias = crate::tunnel::ssh_host(&crate::tunnel::device_host(device));
    let proxy = if exe
        .file_stem()
        .is_some_and(|s| s.eq_ignore_ascii_case("rss"))
    {
        "proxy"
    } else {
        "tunnel"
    };
    // ssh hands the command to a shell (Unix) or splits it itself
    // (Windows): double quotes work in both, for what they can carry.
    if device.contains(['"', '$', '`', '\\', '%']) {
        bail!("use the device's id (see `rss`) instead of {device:?}");
    }
    let device = if device
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c))
    {
        device.to_string()
    } else {
        format!("\"{device}\"")
    };
    Ok(vec![
        "-o".into(),
        format!("ProxyCommand=\"{}\" {proxy} {device} %p", exe.display()),
        "-o".into(),
        format!("HostKeyAlias={alias}"),
    ])
}

/// ssh's options that take a value (the next argument, or the rest of this
/// one): to tell them from the destination.
const SSH_VALUE_FLAGS: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// Where ssh's destination is in `args` (options may come before it, as
/// ssh allows), after checking none of them replaces RemoteSync's way there.
fn ssh_destination(args: &[String]) -> Result<usize> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" {
            return if i + 1 < args.len() {
                Ok(i + 1)
            } else {
                bail!("no device given for ssh")
            };
        }
        let Some(flags) = a.strip_prefix('-').filter(|f| !f.is_empty()) else {
            return Ok(i);
        };
        for (j, c) in flags.char_indices() {
            if !SSH_VALUE_FLAGS.contains(c) {
                continue;
            }
            let attached = flags.get(j + c.len_utf8()..).unwrap_or_default();
            let value = if attached.is_empty() {
                i += 1;
                args.get(i).map(String::as_str).unwrap_or_default()
            } else {
                attached
            };
            if c == 'J' {
                bail!(
                    "-J (ProxyJump) is not supported by rss: RemoteSync provides the path to the device"
                );
            }
            if c == 'o' {
                let name = value
                    .split(['=', ' '])
                    .next()
                    .unwrap_or_default()
                    .to_lowercase();
                if name == "proxycommand" || name == "proxyjump" {
                    bail!(
                        "-o {name} is not supported by rss: RemoteSync provides the path to the device"
                    );
                }
            }
            break;
        }
        i += 1;
    }
    bail!("no device given for ssh")
}

/// The ssh program on the PATH, or how to get one.
fn find_ssh() -> Result<std::path::PathBuf> {
    let name = if cfg!(windows) { "ssh.exe" } else { "ssh" };
    let found = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.is_file());
    if let Some(p) = found {
        return Ok(p);
    }
    let how = if cfg!(windows) {
        "Settings → System → Optional features → Add a feature → OpenSSH Client \
         (or, as an administrator: Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0)"
    } else if cfg!(target_os = "macos") {
        "macOS includes it: check that /usr/bin is on your PATH"
    } else {
        "sudo apt install openssh-client (Debian, Ubuntu), sudo dnf install openssh-clients \
         (Fedora), or your system's OpenSSH client package"
    };
    bail!("ssh not found: install the OpenSSH client. {how}")
}

/// What ssh connects to for `[user@]DEVICE`: `[user@]DEVICE.rs.internal`
/// (a collaborator's `name@sponsor`: `name.sponsor.rs.internal`).
fn ssh_target(user: Option<&str>, device: &str) -> String {
    let host = crate::tunnel::ssh_host(&crate::tunnel::device_host(device));
    user.map_or_else(|| host.clone(), |u| format!("{u}@{host}"))
}

/// `[user@]DEVICE` as its user and device, where DEVICE may be a
/// collaborator's `name@sponsor`. `a@b` is a device when `b` is a
/// collaborator (or this account's login) with a device called `a`;
/// otherwise user `a` on device `b`, as ssh reads it.
fn split_dest(dest: &str) -> (Option<String>, String) {
    let parts: Vec<&str> = dest.split('@').collect();
    match parts.as_slice() {
        [d] => (None, d.to_string()),
        [a, b] if names_device(a, b) => (None, dest.to_string()),
        [u, d] => (Some(u.to_string()), d.to_string()),
        [u, rest @ ..] => (Some(u.to_string()), rest.join("@")),
        [] => (None, String::new()),
    }
}

/// Whether `sponsor` has a device called `name`, as this device knows.
fn names_device(name: &str, sponsor: &str) -> bool {
    crate::config::Config::load(&crate::config::home_dir())
        .is_ok_and(|c| c.find_device(&format!("{name}@{sponsor}")).is_some())
}

/// Runs ssh, waiting for it. On Windows, Ctrl+C reaches every program on
/// the console: ssh decides what it means, and rss waits for it (else the
/// prompt comes back under a running ssh). A handler, unlike ignoring,
/// isn't inherited.
fn wait_for_ssh(mut cmd: std::process::Command) -> Result<std::process::Child> {
    #[cfg(windows)]
    unsafe {
        unsafe extern "system" fn wait(_: u32) -> windows_sys::core::BOOL {
            1
        }
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(wait), 1);
    }
    cmd.spawn().map_err(|e| anyhow::anyhow!("running ssh: {e}"))
}

/// Whether `device` (a name, or its ID) runs Windows, as the account's
/// device list says: from the running RemoteSync, or else from the account.
fn runs_windows(device: &str) -> Result<bool> {
    // A collaborator's: its system isn't listed here.
    if remotesync_coord::names::split(device).is_some() {
        return Ok(false);
    }
    let devices = crate::cli::account_devices()?;
    let alias = crate::tunnel::host_alias(device);
    let q = device.to_lowercase().replace('-', "");
    let found = devices.iter().find(|(name, id, _)| {
        name.eq_ignore_ascii_case(device)
            || crate::tunnel::host_alias(name) == alias
            || (q.len() >= 4 && id.to_lowercase().replace('-', "").starts_with(&q))
    });
    match found {
        Some((_, _, platform)) => Ok(platform.starts_with("windows")),
        None => bail!("no device of yours is called {device:?} (see `rss list`)"),
    }
}

/// `rss copy-id [-i KEY] [USER@]DEVICE`: ssh-copy-id, through RemoteSync.
/// ssh logs in as usual (a password, or a key the device already takes);
/// the key goes on its stdin to a command that adds it (see `sshkey.rs`).
fn copy_id(dest: &str, key: Option<&Path>) -> Result<i32> {
    use std::io::Write;
    let key = crate::sshkey::read_key(key)?;
    let (user, device) = split_dest(dest);
    let (user, device) = (user.as_deref(), device.as_str());
    let command = if runs_windows(device)? {
        crate::sshkey::windows()
    } else {
        crate::sshkey::UNIX.to_string()
    };
    let exe = crate::fsutil::current_exe()?;
    let mut cmd = std::process::Command::new(find_ssh()?);
    cmd.args(ssh_options(&exe, device)?)
        .arg(ssh_target(user, device))
        .arg(command)
        .stdin(std::process::Stdio::piped());
    let mut child = wait_for_ssh(cmd)?;
    if let Some(mut stdin) = child.stdin.take() {
        // Gone if ssh failed to log in: it says why.
        let _ = writeln!(stdin, "{key}");
    }
    let status = child.wait()?;
    if status.success() {
        eprintln!("To connect, run: rss {dest}");
    }
    Ok(status.code().unwrap_or(1))
}

/// `rss [ssh options] [user@]DEVICE [ssh options] [command]`: ssh, through
/// RemoteSync. Its own options go first: ssh takes the first value given.
fn ssh(args: Vec<OsString>) -> Result<i32> {
    let mut args: Vec<String> = args
        .into_iter()
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("an argument is not valid text"))
        })
        .collect::<Result<_>>()?;
    let at = ssh_destination(&args)?;
    let dest = args
        .get_mut(at)
        .ok_or_else(|| anyhow::anyhow!("no device given for ssh"))?;
    let (user, device) = split_dest(dest);
    // ssh sees DEVICE.rs.internal: the user's own config for the bare
    // name (another machine called that) doesn't apply.
    *dest = ssh_target(user.as_deref(), &device);
    let program = find_ssh()?;
    let exe = crate::fsutil::current_exe()?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(ssh_options(&exe, &device)?).args(&args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        bail!("running ssh: {e}")
    }
    #[cfg(not(unix))]
    {
        let status = wait_for_ssh(cmd)?.wait()?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn destinations_with_a_sponsor() {
        // user@system@sponsor: the user, and the collaborator's device.
        assert_eq!(
            split_dest("me@lab-nas@bob"),
            (Some("me".to_string()), "lab-nas@bob".to_string())
        );
        assert_eq!(split_dest("lab-nas"), (None, "lab-nas".to_string()));
        assert_eq!(
            ssh_target(Some("me"), "Lab NAS@Bob"),
            "me@lab-nas.bob.rs.internal"
        );
        assert_eq!(ssh_target(None, "lab-nas"), "lab-nas.rs.internal");
    }

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn copies_map_to_push_and_pull() {
        assert_eq!(
            cp_args(&v(&["a.txt", "b", "laptop:Home/Docs"]), false, false).unwrap(),
            v(&["push", "laptop", "a.txt", "b", "--to", "Home/Docs"])
        );
        assert_eq!(
            cp_args(&v(&["photos", "laptop:"]), true, false).unwrap(),
            v(&["push", "laptop", "photos", "--delete"])
        );
        assert_eq!(
            cp_args(
                &v(&["laptop:Home/x.pdf", "laptop:Home/y", "."]),
                false,
                true
            )
            .unwrap(),
            v(&[
                "pull",
                "laptop",
                "Home/x.pdf",
                "Home/y",
                "--to",
                ".",
                "--include-ignored"
            ])
        );
        assert!(cp_args(&v(&["a", "b"]), false, false).is_err());
        assert!(cp_args(&v(&["mac:x", "laptop:y"]), false, false).is_err());
        assert!(cp_args(&v(&["mac:x", "laptop:y", "."]), false, false).is_err());
        // A path with a slash before its colon is local.
        assert_eq!(remote("./odd:name"), None);
    }

    #[test]
    fn finds_the_device_among_ssh_options() {
        let d = |a: &[&str]| ssh_destination(&v(a)).map(|i| a[i].to_string());
        assert_eq!(d(&["laptop"]).unwrap(), "laptop");
        assert_eq!(
            d(&["-p", "2222", "me@laptop", "uptime"]).unwrap(),
            "me@laptop"
        );
        assert_eq!(d(&["-p2222", "-A", "laptop"]).unwrap(), "laptop");
        assert_eq!(
            d(&["-At", "-L", "8080:localhost:80", "laptop"]).unwrap(),
            "laptop"
        );
        assert_eq!(
            d(&["-o", "ServerAliveInterval=30", "laptop"]).unwrap(),
            "laptop"
        );
        assert_eq!(d(&["--", "laptop"]).unwrap(), "laptop");
        assert!(d(&["-J", "jump", "laptop"]).is_err());
        assert!(d(&["-oProxyCommand=nc x 22", "laptop"]).is_err());
        assert!(d(&["-o", "ProxyJump jump", "laptop"]).is_err());
        assert!(d(&["-p", "22"]).is_err());
    }

    #[test]
    fn commands_and_ssh_parse() {
        let r = Rss::try_parse_from(["rss", "laptop", "-L", "8080:localhost:80"]).unwrap();
        assert!(matches!(r.cmd, Some(RssCmd::Ssh(a)) if a.len() == 3 && a[0] == "laptop"));
        let r = Rss::try_parse_from(["rss", "tunnel", "here:8080", "to", "laptop:80"]).unwrap();
        assert!(matches!(r.cmd, Some(RssCmd::Tunnel { rule, .. }) if rule.len() == 3));
        assert!(Rss::try_parse_from(["rss"]).unwrap().cmd.is_none());
        let o = ssh_options(Path::new("/usr/bin/remotesync"), "Sunip's Mac").unwrap();
        assert_eq!(
            o[1],
            "ProxyCommand=\"/usr/bin/remotesync\" tunnel \"Sunip's Mac\" %p"
        );
        assert_eq!(o[3], "HostKeyAlias=sunip-s-mac.rs.internal");
        assert_eq!(
            ssh_target(Some("me"), "dragonfly"),
            "me@dragonfly.rs.internal"
        );
        assert_eq!(ssh_target(None, "Sunip's Mac"), "sunip-s-mac.rs.internal");
        let o = ssh_options(Path::new("/usr/local/bin/rss"), "laptop").unwrap();
        assert_eq!(o[1], "ProxyCommand=\"/usr/local/bin/rss\" proxy laptop %p");
        assert!(ssh_options(Path::new("rss"), "a$(x)").is_err());
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            proxy_args(&a(&["proxy", "laptop", "22"])),
            Some(("laptop", "22"))
        );
        assert_eq!(proxy_args(&a(&["proxy", "uptime"])), None);
        assert_eq!(proxy_args(&a(&["proxy", "laptop", "ls"])), None);
    }
}
