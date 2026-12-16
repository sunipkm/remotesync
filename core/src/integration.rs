//! OS integration: a "Send with RemoteSync" entry in the file manager's
//! context menu, plus (Linux) a launcher entry and icons.
//!
//! Every entry just runs `remotesync send <paths…>`, which forwards to the
//! running instance over IPC (see `ipc.rs`), or starts the app with the
//! send dialog open.
//!
//! - **Windows**: per-user registry verbs under `HKCU\Software\Classes`
//!   for files (`*`) and folders (`Directory`). No admin rights needed.
//! - **macOS**: a Finder Quick Action (`~/Library/Services/*.workflow`),
//!   shown under right-click > Quick Actions.
//! - **Linux**: Nautilus/Caja scripts, a Nemo action and a KDE Dolphin
//!   service menu. Thunar keeps custom actions in one shared `uca.xml`,
//!   so it isn't touched automatically (see the README).

use std::path::{Path, PathBuf};

use anyhow::Result;

pub const MENU_LABEL: &str = "Send with RemoteSync";

fn exe() -> Result<PathBuf> {
    let exe = crate::fsutil::current_exe()?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

pub fn install() -> Result<String> {
    imp::install(&exe()?)
}

pub fn uninstall() -> Result<String> {
    imp::uninstall()
}

pub fn is_installed() -> bool {
    imp::is_installed()
}

/// macOS: a Quick Action installed before it was switched on as it's
/// installed (see `imp::switch_on`) is switched on once, unless the user
/// set it either way. Elsewhere nothing.
pub fn ensure_switched_on() {
    #[cfg(target_os = "macos")]
    imp::switch_on_if_unset();
}

// ─────────────────────────────── Windows ───────────────────────────────

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    const ROOTS: [&str; 2] = [
        r"Software\Classes\*\shell\RemoteSync",
        r"Software\Classes\Directory\shell\RemoteSync",
    ];

    pub fn install(exe: &Path) -> Result<String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let exe = exe
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();
        for root in ROOTS {
            let (key, _) = hkcu.create_subkey(root)?;
            key.set_value("", &MENU_LABEL)?;
            key.set_value("Icon", &format!("\"{exe}\",0"))?;
            let (cmd, _) = hkcu.create_subkey(format!(r"{root}\command"))?;
            cmd.set_value("", &format!("\"{exe}\" send \"%1\""))?;
        }
        Ok(format!(
            "Added \"{MENU_LABEL}\" to Explorer's context menu (Windows 11: under \"Show more options\")."
        ))
    }

    pub fn uninstall() -> Result<String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for root in ROOTS {
            let _ = hkcu.delete_subkey_all(root);
        }
        Ok("Removed the Explorer context-menu entry.".into())
    }

    pub fn is_installed() -> bool {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(ROOTS[0])
            .is_ok()
    }
}

// ──────────────────────────────── macOS ────────────────────────────────

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use anyhow::Context;

    fn workflow_dir() -> Result<PathBuf> {
        Ok(dirs::home_dir()
            .context("no home directory")?
            .join("Library/Services")
            .join(format!("{MENU_LABEL}.workflow")))
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    pub fn install(exe: &Path) -> Result<String> {
        write_workflow(&workflow_dir()?, exe)?;
        switch_on();
        // Ask the services registry to pick it up now rather than at next login.
        let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
            .arg("-update")
            .status();
        Ok(format!(
            "Installed the Finder Quick Action \"{MENU_LABEL}\" (right-click > Quick Actions). \
             If it doesn't show up, enable it in System Settings > Keyboard > Keyboard Shortcuts > Services."
        ))
    }

    /// Where macOS keeps whether a service shows, and where: a workflow
    /// without an entry there isn't in Finder's right-click menu.
    fn status_key() -> String {
        format!("(null) - {MENU_LABEL} - runWorkflowAsService")
    }

    /// Shows it in Finder's right-click menu and Quick Actions, and the
    /// Services menu.
    fn switch_on() {
        let modes = "<dict><key>presentation_modes</key><dict>\
            <key>ContextMenu</key><true/><key>FinderPreview</key><true/>\
            <key>ServicesMenu</key><true/><key>TouchBar</key><false/></dict></dict>";
        let r = std::process::Command::new("defaults")
            .args(["write", "pbs", "NSServicesStatus", "-dict-add"])
            // Quoted: the key's parentheses are property-list syntax.
            .arg(format!("\"{}\"", status_key()))
            .arg(modes)
            .status();
        if !r.is_ok_and(|s| s.success()) {
            log::info!("couldn't switch the Finder Quick Action on");
        }
    }

    pub fn switch_on_if_unset() {
        if !is_installed() {
            return;
        }
        let set = std::process::Command::new("defaults")
            .args(["read", "pbs", "NSServicesStatus"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&status_key()));
        if !set {
            switch_on();
            let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
                .arg("-update")
                .status();
            log::info!("switched the Finder Quick Action on");
        }
    }

    pub(super) fn write_workflow(dir: &Path, exe: &Path) -> Result<()> {
        let contents = dir.join("Contents");
        std::fs::create_dir_all(&contents)?;
        std::fs::write(
            contents.join("Info.plist"),
            INFO_PLIST.replace("{LABEL}", MENU_LABEL),
        )?;
        // Detach: the Quick Action runner waits for the script, and the app
        // may become the long-running GUI instance.
        let command = format!(
            "nohup {} send \"$@\" >/dev/null 2>&1 &",
            sh_quote(&exe.to_string_lossy())
        );
        std::fs::write(
            contents.join("document.wflow"),
            WORKFLOW.replace("{COMMAND}", &xml_escape(&command)),
        )?;
        Ok(())
    }

    pub fn uninstall() -> Result<String> {
        let dir = workflow_dir()?;
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
            .arg("-update")
            .status();
        Ok("Removed the Finder Quick Action.".into())
    }

    pub fn is_installed() -> bool {
        workflow_dir().is_ok_and(|d| d.exists())
    }

    const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSServices</key>
	<array>
		<dict>
			<key>NSBackgroundColorName</key>
			<string>background</string>
			<key>NSIconName</key>
			<string>NSActionTemplate</string>
			<key>NSMenuItem</key>
			<dict>
				<key>default</key>
				<string>{LABEL}</string>
			</dict>
			<key>NSMessage</key>
			<string>runWorkflowAsService</string>
			<key>NSRequiredContext</key>
			<dict>
				<key>NSApplicationIdentifier</key>
				<string>com.apple.finder</string>
			</dict>
			<key>NSSendFileTypes</key>
			<array>
				<string>public.item</string>
			</array>
		</dict>
	</array>
</dict>
</plist>
"#;

    const WORKFLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AMApplicationBuild</key>
	<string>523</string>
	<key>AMApplicationVersion</key>
	<string>2.10</string>
	<key>AMDocumentVersion</key>
	<string>2</string>
	<key>actions</key>
	<array>
		<dict>
			<key>action</key>
			<dict>
				<key>AMAccepts</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Optional</key>
					<true/>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>AMActionVersion</key>
				<string>2.0.3</string>
				<key>AMApplication</key>
				<array>
					<string>Automator</string>
				</array>
				<key>AMParameterProperties</key>
				<dict>
					<key>COMMAND_STRING</key>
					<dict/>
					<key>CheckedForUserDefaultShell</key>
					<dict/>
					<key>inputMethod</key>
					<dict/>
					<key>shell</key>
					<dict/>
					<key>source</key>
					<dict/>
				</dict>
				<key>AMProvides</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>ActionBundlePath</key>
				<string>/System/Library/Automator/Run Shell Script.action</string>
				<key>ActionName</key>
				<string>Run Shell Script</string>
				<key>ActionParameters</key>
				<dict>
					<key>COMMAND_STRING</key>
					<string>{COMMAND}</string>
					<key>CheckedForUserDefaultShell</key>
					<true/>
					<key>inputMethod</key>
					<integer>1</integer>
					<key>shell</key>
					<string>/bin/bash</string>
					<key>source</key>
					<string></string>
				</dict>
				<key>BundleIdentifier</key>
				<string>com.apple.RunShellScript</string>
				<key>CFBundleVersion</key>
				<string>2.0.3</string>
				<key>CanShowSelectedItemsWhenRun</key>
				<false/>
				<key>CanShowWhenRun</key>
				<true/>
				<key>Category</key>
				<array>
					<string>AMCategoryUtilities</string>
				</array>
				<key>Class Name</key>
				<string>RunShellScriptAction</string>
				<key>InputUUID</key>
				<string>8A2B3C4D-1E2F-4A5B-9C8D-7E6F5A4B3C2D</string>
				<key>Keywords</key>
				<array>
					<string>Shell</string>
					<string>Script</string>
				</array>
				<key>OutputUUID</key>
				<string>1D2C3B4A-5F6E-4D7C-8B9A-0F1E2D3C4B5A</string>
				<key>UUID</key>
				<string>5E4D3C2B-1A0F-4E9D-8C7B-6A5F4E3D2C1B</string>
				<key>UnlocalizedApplications</key>
				<array>
					<string>Automator</string>
				</array>
				<key>isViewVisible</key>
				<integer>1</integer>
				<key>location</key>
				<string>309.000000:253.000000</string>
				<key>nibPath</key>
				<string>/System/Library/Automator/Run Shell Script.action/Contents/Resources/Base.lproj/main.nib</string>
			</dict>
			<key>isViewVisible</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>connectors</key>
	<dict/>
	<key>workflowMetaData</key>
	<dict>
		<key>applicationBundleIDsByPath</key>
		<dict/>
		<key>applicationPaths</key>
		<array/>
		<key>inputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>outputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>presentationMode</key>
		<integer>15</integer>
		<key>processesInput</key>
		<false/>
		<key>serviceApplicationBundleID</key>
		<string>com.apple.finder</string>
		<key>serviceApplicationPath</key>
		<string>/System/Library/CoreServices/Finder.app</string>
		<key>serviceInputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>serviceOutputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>serviceProcessesInput</key>
		<false/>
		<key>systemImageName</key>
		<string>NSActionTemplate</string>
		<key>useAutomaticInputType</key>
		<false/>
		<key>workflowTypeIdentifier</key>
		<string>com.apple.Automator.servicesMenu</string>
	</dict>
</dict>
</plist>
"#;
}

// ──────────────────────────────── Linux ────────────────────────────────

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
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
        write_exec(&f[0], &script)?; // Nautilus
        write_exec(
            &f[1],
            &format!(
                "[Nemo Action]\nName={MENU_LABEL}\nComment=Send to another device\nExec={} send %F\nIcon-Name={}\nSelection=notnone\nExtensions=any;\n",
                desktop_quote(&exe_s),
                APP_ID
            ),
        )?;
        write_exec(
            &f[2],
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
        Ok("Removed the file-manager context-menu entries.".into())
    }

    pub fn is_installed() -> bool {
        files().is_ok_and(|f| f[0].exists())
    }
}

/// Linux: the launcher `.desktop` entry's ID, matched by the window's
/// `app_id` so taskbars associate the window with its icon.
#[cfg(all(unix, not(target_os = "macos")))]
pub const APP_ID: &str = "remotesync";

/// Linux only: self-registers a `.desktop` launcher and hicolor icons, the
/// way kicad-auto-importer does (and Telegram's tarball build), for a bare
/// binary run without a package. When a package (the .deb or .rpm) has
/// installed a launcher for this binary, it removes its own instead, or
/// GNOME and others list the app twice. Runs off the GUI thread and is a
/// no-op once registered for this binary path.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn spawn_desktop_registration() {
    let _ = std::thread::Builder::new()
        .name("desktop-integration".into())
        .spawn(|| {
            let Some(data) = imp::data_home() else { return };
            if let Err(err) = register_desktop_entry(&data) {
                log::warn!("desktop integration: {err:#}");
            }
        });
}

#[cfg(all(unix, not(target_os = "macos")))]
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
                "removed this app's own launcher: {} is installed",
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
#[cfg(all(unix, not(target_os = "macos")))]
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
#[cfg(all(unix, not(target_os = "macos")))]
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

#[cfg(all(test, unix, not(target_os = "macos")))]
mod linux_tests {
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The Quick Action must be valid plists, and Automator must actually
    /// run it, handing the selected paths to `remotesync send`.
    #[test]
    fn quick_action_runs_and_passes_paths() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("args.txt");
        // A stand-in "remotesync" that records its arguments.
        let fake = dir.path().join("fake remotesync");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wf = dir.path().join("Test.workflow");
        imp::write_workflow(&wf, &fake).unwrap();
        for f in ["Info.plist", "document.wflow"] {
            let st = std::process::Command::new("plutil")
                .arg("-lint")
                .arg(wf.join("Contents").join(f))
                .status()
                .unwrap();
            assert!(st.success(), "{f} is not a valid plist");
        }
        let sel = dir.path().join("some file.txt");
        std::fs::write(&sel, b"x").unwrap();
        let st = std::process::Command::new("automator")
            .arg("-i")
            .arg(&sel)
            .arg(&wf)
            .status()
            .unwrap();
        assert!(st.success());
        // The script backgrounds the command; give it a moment.
        for _ in 0..50 {
            if out.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let args = std::fs::read_to_string(&out).unwrap();
        assert_eq!(args, format!("send\n{}\n", sel.display()));
    }
}
