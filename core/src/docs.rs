//! Shell completions and man pages, made from the commands' own
//! definitions (so they never fall behind): `remotesync completions SHELL`
//! for a shell to load, and `remotesync gen-docs DIR` for packages and
//! `install.sh --cli` to install.

use std::path::Path;

use anyhow::Result;
use clap::Command;
use clap_complete::Shell;

/// `cmd`'s completion script for `shell`, written to `out`.
pub fn completions(mut cmd: Command, shell: Shell, out: &mut dyn std::io::Write) {
    let name = cmd.get_name().to_string();
    // Made whole first: written straight to a pipe that closes early
    // (`| head`), clap_complete panics.
    let mut buf = Vec::new();
    clap_complete::generate(shell, &mut cmd, name, &mut buf);
    let _ = out.write_all(&buf);
    let _ = out.flush();
}

/// Into `dir`: `man/NAME.1` and one page per visible command
/// (`NAME-push.1`, …), and `completions/` for bash (`NAME.bash`), zsh
/// (`_NAME`), fish (`NAME.fish`) and PowerShell (`NAME.ps1`).
pub fn write_all(cmd: Command, dir: &Path) -> Result<()> {
    let mut cmd = cmd;
    cmd.build();
    let name = cmd.get_name().to_string();
    let man = dir.join("man");
    std::fs::create_dir_all(&man)?;
    pages(&cmd, &name, &man)?;
    let comp = dir.join("completions");
    std::fs::create_dir_all(&comp)?;
    for (shell, file) in [
        (Shell::Bash, format!("{name}.bash")),
        (Shell::Zsh, format!("_{name}")),
        (Shell::Fish, format!("{name}.fish")),
        (Shell::PowerShell, format!("{name}.ps1")),
    ] {
        let mut f = std::fs::File::create(comp.join(file))?;
        completions(cmd.clone(), shell, &mut f);
    }
    Ok(())
}

/// `cmd`'s page as `title`, then its visible subcommands' (`title-sub`).
fn pages(cmd: &Command, title: &str, dir: &Path) -> Result<()> {
    let page = cmd.clone().name(title.to_string());
    let mut f = std::fs::File::create(dir.join(format!("{title}.1")))?;
    clap_mangen::Man::new(page).render(&mut f)?;
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        pages(sub, &format!("{title}-{}", sub.get_name()), dir)?;
    }
    Ok(())
}
