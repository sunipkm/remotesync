//! macOS: `remotesync` in Terminal, with shell completions and man pages
//! (Settings → General, or `remotesync integrate cli`). The program lives
//! inside the app, so nothing's on the PATH otherwise.
//!
//! One administrator prompt makes links under `/usr/local` (on the PATH,
//! and where macOS's zsh and `man` look): the command to the app's own
//! binary, the rest to files RemoteSync keeps in its folder and rewrites as
//! it starts, so they follow updates. A version that adds commands needs
//! links to their pages: then it's [`State::stale`] (Settings offers to
//! update them).

// Only macOS makes the links; the scripts are tested everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(target_os = "macos")]
use anyhow::{Context, bail};
use serde::Serialize;

/// Where each link goes.
const BIN: &str = "/usr/local/bin/remotesync";
/// The RemoteSync Shell: the same program, as `rss`.
const RSS: &str = "/usr/local/bin/rss";
const MAN: &str = "/usr/local/share/man/man1";
const COMPLETIONS: [(&str, &str); 6] = [
    ("_rss", "/usr/local/share/zsh/site-functions/_rss"),
    (
        "rss.bash",
        "/usr/local/share/bash-completion/completions/rss",
    ),
    (
        "rss.fish",
        "/usr/local/share/fish/vendor_completions.d/rss.fish",
    ),
    (
        "_remotesync",
        "/usr/local/share/zsh/site-functions/_remotesync",
    ),
    (
        "remotesync.bash",
        "/usr/local/share/bash-completion/completions/remotesync",
    ),
    (
        "remotesync.fish",
        "/usr/local/share/fish/vendor_completions.d/remotesync.fish",
    ),
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// This system can have it (macOS).
    pub available: bool,
    pub installed: bool,
    /// Installed, but this version's pages or completions aren't all linked.
    pub stale: bool,
}

/// The man pages and completions RemoteSync keeps for the links.
fn docs_dir() -> PathBuf {
    crate::config::home_dir().join("shell")
}

/// The man pages written in `docs`.
fn pages(docs: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(docs.join("man"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".1"))
        .collect();
    v.sort();
    v
}

fn quote(p: &str) -> String {
    format!("'{}'", p.replace('\'', r"'\''"))
}

/// The shell script making the links: to `exe` and into `docs`.
fn install_script(exe: &Path, docs: &Path, pages: &[String]) -> String {
    let mut s = String::from("set -e\n");
    s += &format!(
        "mkdir -p /usr/local/bin {MAN} /usr/local/share/zsh/site-functions \
         /usr/local/share/bash-completion/completions /usr/local/share/fish/vendor_completions.d\n"
    );
    // Pages of an earlier version (commands gone since).
    s += &format!(
        "for f in {MAN}/remotesync.1 {MAN}/remotesync-*.1 {MAN}/rss.1 {MAN}/rss-*.1; do [ -L \"$f\" ] && rm -f \"$f\"; done; true\n"
    );
    s += &format!("ln -sfn {} {BIN}\n", quote(&exe.display().to_string()));
    s += &format!("ln -sfn {} {RSS}\n", quote(&exe.display().to_string()));
    for (file, link) in COMPLETIONS {
        let target = docs.join("completions").join(file);
        s += &format!("ln -sfn {} {link}\n", quote(&target.display().to_string()));
    }
    for page in pages {
        let target = docs.join("man").join(page);
        s += &format!(
            "ln -sfn {} {MAN}/{page}\n",
            quote(&target.display().to_string())
        );
    }
    s
}

/// The shell script taking the links away (only links: a file someone put
/// there stays).
fn remove_script() -> String {
    let mut s = format!("[ -L {BIN} ] && rm -f {BIN}\n[ -L {RSS} ] && rm -f {RSS}\n");
    for (_, link) in COMPLETIONS {
        s += &format!("[ -L {link} ] && rm -f {link}\n");
    }
    s += &format!(
        "for f in {MAN}/remotesync.1 {MAN}/remotesync-*.1 {MAN}/rss.1 {MAN}/rss-*.1; do [ -L \"$f\" ] && rm -f \"$f\"; done\ntrue\n"
    );
    s
}

/// Writes this version's man pages and completions for the links.
fn write_docs() -> Result<PathBuf> {
    let docs = docs_dir();
    let _ = std::fs::remove_dir_all(docs.join("man"));
    crate::docs::write_all(crate::cli::app_command(), &docs)?;
    crate::docs::write_all(crate::rss::command(), &docs)?;
    Ok(docs)
}

#[cfg(target_os = "macos")]
fn installed() -> bool {
    std::fs::read_link(BIN).is_ok_and(|target| {
        target.ends_with("Contents/MacOS/remotesync")
            || crate::fsutil::current_exe().is_ok_and(|exe| exe == target)
    })
}

#[cfg(target_os = "macos")]
pub fn state() -> State {
    let installed = installed();
    let stale = installed && {
        let docs = docs_dir();
        let linked =
            |link: &Path, target: &Path| std::fs::read_link(link).is_ok_and(|t| t == target);
        !pages(&docs)
            .iter()
            .all(|p| linked(&Path::new(MAN).join(p), &docs.join("man").join(p)))
            || std::fs::read_link(RSS).is_err()
            || !COMPLETIONS
                .iter()
                .all(|(f, l)| linked(Path::new(l), &docs.join("completions").join(f)))
    };
    State {
        available: true,
        installed,
        stale,
    }
}

/// Runs `script` as an administrator (macOS asks).
#[cfg(target_os = "macos")]
fn as_admin(script: &str) -> Result<()> {
    let escaped = script.replace('\\', "\\\\").replace('"', "\\\"");
    let apple = format!(
        "do shell script \"{escaped}\" with administrator privileges \
         with prompt \"RemoteSync requests permission to install the remotesync command.\""
    );
    let out = std::process::Command::new("osascript")
        .args(["-e", &apple])
        .output()
        .context("running osascript")?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // -128: the dialog was cancelled.
    if err.contains("-128") {
        bail!("Not changed: administrator authorization was not granted");
    }
    bail!("{}", err.trim())
}

/// Installs (or brings up to date) the command, its completions and man
/// pages. What happened, to show.
#[cfg(target_os = "macos")]
pub fn install() -> Result<String> {
    let exe = crate::fsutil::current_exe()?;
    let docs = write_docs()?;
    as_admin(&install_script(&exe, &docs, &pages(&docs)))?;
    Ok("The remotesync command is installed. Open a new Terminal window to use it.".into())
}

#[cfg(target_os = "macos")]
pub fn remove() -> Result<String> {
    as_admin(&remove_script())?;
    let _ = std::fs::remove_dir_all(docs_dir());
    Ok("Removed the remotesync command".into())
}

/// As the app starts: this version's pages and completions, for the links
/// (no administrator needed; they're RemoteSync's files).
#[cfg(target_os = "macos")]
pub fn refresh() {
    if installed()
        && let Err(e) = write_docs()
    {
        log::warn!("command line: man pages and completions: {e:#}");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn state() -> State {
    State {
        available: false,
        installed: false,
        stale: false,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install() -> Result<String> {
    anyhow::bail!(
        "macOS only: elsewhere the packages (or install.sh --cli) install the command, its \
         completions and man pages"
    )
}

#[cfg(not(target_os = "macos"))]
pub fn remove() -> Result<String> {
    install()
}

#[cfg(not(target_os = "macos"))]
pub fn refresh() {}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // The scripts are macOS's; Windows would join the paths with `\`.
    #[cfg(unix)]
    #[test]
    fn the_scripts_link_and_unlink() {
        let docs = Path::new("/Users/me/Library/Application Support/remotesync/shell");
        let exe = Path::new("/Applications/RemoteSync.app/Contents/MacOS/remotesync");
        let s = install_script(
            exe,
            docs,
            &["remotesync.1".into(), "remotesync-push.1".into()],
        );
        assert!(s.starts_with("set -e\n"));
        assert!(s.contains(
            "ln -sfn '/Applications/RemoteSync.app/Contents/MacOS/remotesync' /usr/local/bin/remotesync"
        ));
        assert!(s.contains("ln -sfn '/Users/me/Library/Application Support/remotesync/shell/completions/_remotesync' /usr/local/share/zsh/site-functions/_remotesync"));
        assert!(
            s.contains("/shell/man/remotesync-push.1' /usr/local/share/man/man1/remotesync-push.1")
        );
        let r = remove_script();
        assert!(r.contains("[ -L /usr/local/bin/remotesync ] && rm -f /usr/local/bin/remotesync"));
        // Both run as sh scripts.
        for script in [s, r] {
            let ok = std::process::Command::new("sh")
                .args(["-n", "-c", &script])
                .status()
                .unwrap();
            assert!(ok.success(), "{script}");
        }
        assert_eq!(quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn pages_are_this_versions() {
        let dir = tempfile::tempdir().unwrap();
        crate::docs::write_all(crate::cli::app_command(), dir.path()).unwrap();
        let p = pages(dir.path());
        assert!(p.contains(&"remotesync.1".to_string()), "{p:?}");
        assert!(p.contains(&"remotesync-push.1".to_string()), "{p:?}");
    }
}
