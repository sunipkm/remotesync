//! The file managers' entries: Nautilus, Nemo, Caja and Dolphin.

use super::*;
use anyhow::Context;

pub(super) fn data_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            return Some(dir);
        }
    }
    dirs::home_dir().map(|h| h.join(".local/share"))
}

fn config_home() -> Option<PathBuf> {
    dirs::config_dir()
}

fn files() -> Result<Vec<PathBuf>> {
    let data = data_home().context("no XDG data directory")?;
    let mut v = vec![
        data.join("nautilus/scripts").join(MENU_LABEL),
        data.join("nemo/actions/remotesync.nemo_action"),
        data.join("kio/servicemenus/remotesync.desktop"),
    ];
    if let Some(cfg) = config_home() {
        v.push(cfg.join("caja/scripts").join(MENU_LABEL));
    }
    Ok(v)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn desktop_quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
    )
}

fn write_exec(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

pub fn install(exe: &Path) -> Result<String> {
    let exe_s = exe.to_string_lossy();
    let script = format!(
        "#!/bin/sh\n# Installed by RemoteSync: sends the selected files/folders.\nexec {} send \"$@\"\n",
        sh_quote(&exe_s)
    );
    let f = files()?;
    let [nautilus, nemo, kde, ..] = f.as_slice() else {
        anyhow::bail!("no file managers to integrate with");
    };
    write_exec(nautilus, &script)?;
    write_exec(
        nemo,
        &format!(
            "[Nemo Action]\nName={MENU_LABEL}\nComment=Send to another device\nExec={} send %F\nIcon-Name={}\nSelection=notnone\nExtensions=any;\n",
            desktop_quote(&exe_s),
            APP_ID
        ),
    )?;
    write_exec(
        kde,
        &format!(
            "[Desktop Entry]\nType=Service\nMimeType=all/all;\nActions=sendWithRemoteSync\nX-KDE-Priority=TopLevel\n\n[Desktop Action sendWithRemoteSync]\nName={MENU_LABEL}\nIcon={}\nExec={} send %F\n",
            APP_ID,
            desktop_quote(&exe_s)
        ),
    )?;
    if let Some(caja) = f.get(3) {
        write_exec(caja, &script)?;
    }
    Ok(format!(
        "Added \"{MENU_LABEL}\" for Nautilus/Files (Scripts submenu), Nemo, Caja and Dolphin."
    ))
}

pub fn uninstall() -> Result<String> {
    for f in files()? {
        let _ = std::fs::remove_file(f);
    }
    Ok("Removed".into())
}

pub fn is_installed() -> bool {
    files().is_ok_and(|f| f.first().is_some_and(|p| p.exists()))
}
