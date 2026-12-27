//! The launcher entry and icons of an app that runs without a package.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::exe;
use super::linux::data_home;

/// Linux: the launcher `.desktop` entry's ID, matched by the window's
/// `app_id` so taskbars associate the window with its icon.
pub const APP_ID: &str = "remotesync";

/// Linux only: self-registers a `.desktop` launcher and hicolor icons, the
/// way kicad-auto-importer does (and Telegram's tarball build), for a bare
/// binary run without a package. When a package (the .deb or .rpm) has
/// installed a launcher for this binary, it removes its own instead, or
/// GNOME and others list the app twice. Runs off the GUI thread and is a
/// no-op once registered for this binary path.
pub fn spawn_desktop_registration() {
    let _ = std::thread::Builder::new()
        .name("desktop-integration".into())
        .spawn(|| {
            let Some(data) = data_home() else { return };
            if let Err(err) = register_desktop_entry(&data) {
                log::warn!("desktop integration: {err:#}");
            }
        });
}

fn register_desktop_entry(data_home: &Path) -> Result<()> {
    let exe = exe()?;
    let desktop_path = data_home
        .join("applications")
        .join(format!("{APP_ID}.desktop"));
    let system_dirs: Vec<PathBuf> = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into())
        .split(':')
        .map(PathBuf::from)
        .collect();
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(packaged) = packaged_entry(&system_dirs, &path_dirs, &exe) {
        if remove_own_entry(data_home, &desktop_path) {
            log::info!(
                "removed this app's launcher: {} is installed",
                packaged.display()
            );
        }
        return Ok(());
    }
    let quoted = {
        let s = exe.to_string_lossy();
        if s.chars().any(|c| c.is_whitespace() || c == '"') {
            format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            s.into_owned()
        }
    };
    let exec_line = format!("Exec={quoted} %F");
    if let Ok(existing) = std::fs::read_to_string(&desktop_path)
        && existing.lines().any(|l| l == exec_line)
    {
        return Ok(());
    }
    for (size, png) in crate::ICONS {
        let dir = data_home.join(format!("icons/hicolor/{size}x{size}/apps"));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(format!("{APP_ID}.png")), png)?;
    }
    if let Some(dir) = desktop_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // No MimeType=: that could make RemoteSync the default handler for
    // folders. "Send" lives in the file manager context menu instead.
    std::fs::write(
        &desktop_path,
        format!(
            "[Desktop Entry]\nType=Application\nVersion=1.0\nName=RemoteSync\nComment=Send files and sync folders between your devices\n{exec_line}\nIcon={APP_ID}\nTerminal=false\nCategories=Network;FileTransfer;Utility;\nStartupWMClass={APP_ID}\n"
        ),
    )?;
    let _ = std::process::Command::new("update-desktop-database")
        .arg(data_home.join("applications"))
        .status();
    let _ = std::process::Command::new("gtk-update-icon-cache")
        .args(["-f", "-t"])
        .arg(data_home.join("icons/hicolor"))
        .status();
    Ok(())
}

/// A launcher in the system's application folders whose `Exec=` runs this
/// binary (a package's), by absolute path or by name through `PATH`.
fn packaged_entry(data_dirs: &[PathBuf], path_dirs: &[PathBuf], exe: &Path) -> Option<PathBuf> {
    let me = std::fs::canonicalize(exe).ok()?;
    let runs_me = |cmd: &str| {
        let first = cmd
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches('"');
        if first.is_empty() {
            return false;
        }
        let first = Path::new(first);
        let candidates: Vec<PathBuf> = if first.is_absolute() {
            vec![first.to_path_buf()]
        } else {
            path_dirs.iter().map(|d| d.join(first)).collect()
        };
        candidates
            .iter()
            .any(|c| std::fs::canonicalize(c).is_ok_and(|c| c == me))
    };
    for dir in data_dirs {
        let Ok(entries) = std::fs::read_dir(dir.join("applications")) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if text
                .lines()
                .filter_map(|l| l.strip_prefix("Exec="))
                .any(runs_me)
            {
                return Some(path);
            }
        }
    }
    None
}

/// Removes the launcher and icons [`register_desktop_entry`] wrote, if it
/// did (its launcher names RemoteSync and runs a binary called like this
/// one). True if there was one.
fn remove_own_entry(data_home: &Path, desktop_path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(desktop_path) else {
        return false;
    };
    let ours = text.lines().any(|l| l == "Name=RemoteSync")
        && text
            .lines()
            .any(|l| l.starts_with("Exec=") && l.ends_with(&format!("/{APP_ID} %F")));
    if !ours || std::fs::remove_file(desktop_path).is_err() {
        return false;
    }
    for (size, _) in crate::ICONS {
        let _ = std::fs::remove_file(
            data_home.join(format!("icons/hicolor/{size}x{size}/apps/{APP_ID}.png")),
        );
    }
    let _ = std::process::Command::new("update-desktop-database")
        .arg(data_home.join("applications"))
        .status();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packaged_launcher_replaces_our_own() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("usr/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(APP_ID);
        std::fs::write(&exe, b"").unwrap();
        let system = t.path().join("usr/share");
        let apps = system.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        let other = system.join("other");

        // No package launcher: none found.
        assert!(
            packaged_entry(
                std::slice::from_ref(&system),
                std::slice::from_ref(&bin),
                &exe
            )
            .is_none()
        );
        // A launcher for something else isn't ours.
        std::fs::write(
            apps.join("x.desktop"),
            "[Desktop Entry]\nExec=/usr/bin/xterm\n",
        )
        .unwrap();
        assert!(
            packaged_entry(
                std::slice::from_ref(&system),
                std::slice::from_ref(&bin),
                &exe
            )
            .is_none()
        );
        // The package's, by name through PATH (as Tauri writes it)...
        std::fs::write(
            apps.join("RemoteSync.desktop"),
            format!("[Desktop Entry]\nExec={APP_ID}\n"),
        )
        .unwrap();
        assert!(
            packaged_entry(
                std::slice::from_ref(&system),
                std::slice::from_ref(&bin),
                &exe
            )
            .is_some()
        );
        // ...but not when that name resolves to another binary.
        assert!(
            packaged_entry(
                std::slice::from_ref(&system),
                std::slice::from_ref(&other),
                &exe
            )
            .is_none()
        );
        // By absolute path.
        std::fs::write(
            apps.join("RemoteSync.desktop"),
            format!("[Desktop Entry]\nExec={} %U\n", exe.display()),
        )
        .unwrap();
        assert!(packaged_entry(&[system], &[], &exe).is_some());

        // Our own launcher and icons go; someone else's file stays.
        let home = t.path().join("home/.local/share");
        let own = home.join(format!("applications/{APP_ID}.desktop"));
        let icon = home.join(format!("icons/hicolor/64x64/apps/{APP_ID}.png"));
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::create_dir_all(icon.parent().unwrap()).unwrap();
        std::fs::write(
            &own,
            format!("[Desktop Entry]\nName=Other\nExec=/opt/x/{APP_ID} %F\n"),
        )
        .unwrap();
        assert!(!remove_own_entry(&home, &own));
        assert!(own.exists());
        std::fs::write(
            &own,
            format!(
                "[Desktop Entry]\nName=RemoteSync\nExec={} %F\n",
                exe.display()
            ),
        )
        .unwrap();
        std::fs::write(&icon, b"png").unwrap();
        assert!(remove_own_entry(&home, &own));
        assert!(!own.exists() && !icon.exists());
    }
}
