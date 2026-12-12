//! Starting RemoteSync when the user logs in, in the background (tray only,
//! no window: `remotesync --background`).
//!
//! - **macOS 13+**: the app itself, registered with
//!   `SMAppService.mainApp`, so it's listed under System Settings →
//!   General → Login Items → Open at Login with its name and icon. macOS
//!   starts it without arguments; the launch event says it's a login item
//!   (see [`launched_at_login`]). Older macOS, and runs from outside an
//!   app bundle: a standalone LaunchAgent in `~/Library/LaunchAgents`.
//! - **Windows**: the per-user `Run` registry key.
//! - **Linux**: an XDG autostart entry, `~/.config/autostart/remotesync.desktop`.
//!
//! The OS registration is the only state: there's no config flag to drift
//! out of sync with it.

use std::path::PathBuf;

use anyhow::Result;

/// Argument the login item passes: start without showing the window.
pub const BACKGROUND_ARG: &str = "--background";

/// What to launch: the AppImage itself when running from one (its mount
/// point changes every run), else this executable.
fn launch_target() -> Result<PathBuf> {
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        return Ok(PathBuf::from(appimage));
    }
    let exe = std::env::current_exe()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    // Windows canonical paths are `\\?\C:\…`, which the login launcher
    // may not accept: keep the plain drive form.
    #[cfg(windows)]
    if let Some(plain) = exe.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
        && !plain.starts_with("UNC\\")
    {
        return Ok(PathBuf::from(plain));
    }
    Ok(exe)
}

pub fn is_enabled() -> bool {
    #[cfg(target_os = "macos")]
    if mainapp::service().is_some_and(|s| mainapp::is_on(&s)) {
        return true;
    }
    current().is_some()
}

fn current() -> Option<PathBuf> {
    imp::current(&imp::location()?)
}

/// Turns starting at login on or off. Returns a one-line description.
pub fn set(enabled: bool) -> Result<String> {
    #[cfg(target_os = "macos")]
    if let Some(service) = mainapp::service() {
        // Replaces any standalone agent an older version wrote.
        if let Some(at) = imp::location() {
            imp::disable(&at)?;
        }
        return mainapp::set(&service, enabled);
    }
    if enabled {
        let at = imp::location().ok_or_else(|| anyhow::anyhow!("no home folder"))?;
        imp::enable(&at, &launch_target()?)?;
        Ok("RemoteSync will start at login".into())
    } else {
        if let Some(at) = imp::location() {
            imp::disable(&at)?;
        }
        Ok("RemoteSync won't start at login".into())
    }
}

/// If starting at login is on but out of date (the app was moved or
/// reinstalled elsewhere, or an older version wrote it), rewrites it.
pub fn refresh() {
    // An older version's standalone agent: replace it with the app's own
    // login item.
    #[cfg(target_os = "macos")]
    if mainapp::service().is_some() {
        if current().is_some() {
            match set(true) {
                Ok(_) => log::info!("start at login is now the app's own login item"),
                Err(e) => log::warn!("moving start at login: {e:#}"),
            }
        }
        return;
    }
    let (Some(at), Some(_), Ok(target)) = (imp::location(), current(), launch_target()) else {
        return;
    };
    if !imp::up_to_date(&at, &target) {
        match imp::enable(&at, &target) {
            Ok(()) => log::info!("start at login now launches {}", target.display()),
            Err(e) => log::warn!("updating start at login: {e:#}"),
        }
    }
}

/// Removes a registration file; already gone is fine.
#[cfg(unix)]
fn remove(path: &std::path::Path) -> Result<()> {
    use anyhow::Context;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

// ─────────────────────────────── macOS ───────────────────────────────

/// Whether macOS started this process as a login item. Only meaningful
/// while the app is finishing launching (the launch Apple event is still
/// current then): call it from the app's setup.
#[cfg(target_os = "macos")]
pub fn launched_at_login() -> bool {
    use objc2_foundation::NSAppleEventManager;
    const fn code(c: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*c)
    }
    let manager = NSAppleEventManager::sharedAppleEventManager();
    let Some(event) = manager.currentAppleEvent() else {
        log::debug!("launch: no current Apple event");
        return false;
    };
    // kAEOpenApplication with keyAEPropData = keyAELaunchedAsLogInItem
    // (or keyAELaunchedAsServiceItem, for "reopen windows at login").
    let prop = event
        .paramDescriptorForKeyword(code(b"prdt"))
        .map(|d| d.enumCodeValue());
    log::debug!(
        "launch event {:08x}/{:08x}, prdt {:?}",
        event.eventClass(),
        event.eventID(),
        prop.map(|p| format!("{p:08x}"))
    );
    event.eventID() == code(b"oapp")
        && matches!(prop, Some(p) if p == code(b"lgit") || p == code(b"svit"))
}

#[cfg(not(target_os = "macos"))]
pub fn launched_at_login() -> bool {
    false
}

/// The app's own login item (macOS 13+).
#[cfg(target_os = "macos")]
mod mainapp {
    use anyhow::{Result, anyhow};
    use objc2::rc::Retained;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    /// The service, when this macOS has `SMAppService` and RemoteSync runs
    /// from an app bundle (a login item must be an app).
    pub fn service() -> Option<Retained<SMAppService>> {
        objc2::runtime::AnyClass::get(c"SMAppService")?;
        let exe = std::env::current_exe().ok()?;
        // …/RemoteSync.app/Contents/MacOS/remotesync
        let bundle = exe.parent()?.parent()?.parent()?;
        if bundle.extension()? != "app" {
            return None;
        }
        Some(unsafe { SMAppService::mainAppService() })
    }

    pub fn is_on(service: &SMAppService) -> bool {
        (unsafe { service.status() }) == SMAppServiceStatus::Enabled
    }

    pub fn set(service: &SMAppService, enabled: bool) -> Result<String> {
        let status = unsafe { service.status() };
        if enabled {
            if status != SMAppServiceStatus::Enabled {
                unsafe { service.registerAndReturnError() }
                    .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            }
            if unsafe { service.status() } == SMAppServiceStatus::RequiresApproval {
                unsafe { SMAppService::openSystemSettingsLoginItems() };
                return Ok(
                    "Allow RemoteSync in System Settings → General → Login Items to finish".into(),
                );
            }
            Ok("RemoteSync will start at login".into())
        } else {
            if status == SMAppServiceStatus::Enabled
                || status == SMAppServiceStatus::RequiresApproval
            {
                unsafe { service.unregisterAndReturnError() }
                    .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            }
            Ok("RemoteSync won't start at login".into())
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    /// Also the app's bundle identifier (tauri.conf.json `identifier`):
    /// `AssociatedBundleIdentifiers` ties the agent to the app, so Login
    /// Items shows RemoteSync's name and icon rather than the bare binary.
    const LABEL: &str = "com.sunipkm.remotesync";

    /// The LaunchAgent file.
    pub fn location() -> Option<PathBuf> {
        Some(
            dirs::home_dir()?
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
        )
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub fn enable(path: &Path, exe: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Loaded by launchd at the next login; not loaded now, which would
        // start a second copy.
        std::fs::write(path, render(exe)).with_context(|| format!("writing {}", path.display()))
    }

    pub fn up_to_date(path: &Path, exe: &Path) -> bool {
        std::fs::read_to_string(path).is_ok_and(|t| t == render(exe))
    }

    fn render(exe: &Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{LABEL}</string>
    </array>
</dict>
</plist>
"#,
            xml_escape(&exe.to_string_lossy()),
            super::BACKGROUND_ARG
        )
    }

    pub fn disable(path: &Path) -> Result<()> {
        super::remove(path)
    }

    /// The executable the LaunchAgent starts, if there is one.
    pub fn current(path: &Path) -> Option<PathBuf> {
        let text = std::fs::read_to_string(path).ok()?;
        let args = text.split("<array>").nth(1)?.split("</array>").next()?;
        let first = args.split("<string>").nth(1)?.split("</string>").next()?;
        Some(PathBuf::from(
            first
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&"),
        ))
    }
}

// ─────────────────────────────── Windows ───────────────────────────────

#[cfg(windows)]
mod imp {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "RemoteSync";

    /// The registry value, named like a path for symmetry with the other
    /// platforms (unused: the key is fixed).
    pub fn location() -> Option<PathBuf> {
        Some(PathBuf::from(format!(r"HKCU\{RUN}\{VALUE}")))
    }

    pub fn enable(_at: &Path, exe: &Path) -> Result<()> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(RUN)
            .context("opening the Run key")?;
        let cmd = format!("\"{}\" {}", exe.display(), super::BACKGROUND_ARG);
        key.set_value(VALUE, &cmd).context("writing the Run key")?;
        Ok(())
    }

    pub fn disable(_at: &Path) -> Result<()> {
        if let Ok(key) =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN, KEY_SET_VALUE)
        {
            match key.delete_value(VALUE) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context("removing the Run key value");
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn up_to_date(at: &Path, exe: &Path) -> bool {
        current(at).as_deref() == Some(exe)
    }

    pub fn current(_at: &Path) -> Option<PathBuf> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN, KEY_READ)
            .ok()?;
        let cmd: String = key.get_value(VALUE).ok()?;
        // `"C:\…\remotesync.exe" --background`
        let exe = cmd.strip_prefix('"')?.split('"').next()?;
        Some(PathBuf::from(exe))
    }
}

// ─────────────────────────────── Linux etc. ───────────────────────────────

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    /// The XDG autostart entry.
    pub fn location() -> Option<PathBuf> {
        Some(dirs::config_dir()?.join("autostart/remotesync.desktop"))
    }

    /// Quotes for a desktop entry's `Exec` (spec: double quotes, with
    /// `"`, `` ` ``, `$` and `\` escaped).
    fn quote(s: &str) -> String {
        let mut out = String::from('"');
        for c in s.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    }

    pub fn enable(path: &Path, exe: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, render(exe)).with_context(|| format!("writing {}", path.display()))
    }

    pub fn up_to_date(path: &Path, exe: &Path) -> bool {
        std::fs::read_to_string(path).is_ok_and(|t| t == render(exe))
    }

    fn render(exe: &Path) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=RemoteSync\n\
             Comment=Send files and sync folders between your devices\n\
             Exec={} {}\n\
             Icon=remotesync\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n",
            quote(&exe.to_string_lossy()),
            super::BACKGROUND_ARG
        )
    }

    pub fn disable(path: &Path) -> Result<()> {
        super::remove(path)
    }

    pub fn current(path: &Path) -> Option<PathBuf> {
        let text = std::fs::read_to_string(path).ok()?;
        let exec = text.lines().find_map(|l| l.strip_prefix("Exec="))?;
        let rest = exec.strip_prefix('"')?;
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.extend(chars.next()),
                '"' => break,
                c => out.push(c),
            }
        }
        Some(PathBuf::from(out))
    }
}

#[cfg(test)]
mod tests {
    /// Writes a registration into a temp folder, reads the executable path
    /// back (with characters that need escaping), then removes it.
    #[cfg(unix)]
    #[test]
    fn enable_read_back_disable() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("sub/entry");
        let exe = std::path::Path::new("/Apps/File \"Sync\" & $co <x>/remotesync");
        super::imp::enable(&at, exe).unwrap();
        assert_eq!(super::imp::current(&at).as_deref(), Some(exe));
        assert!(super::imp::up_to_date(&at, exe));
        assert!(!super::imp::up_to_date(
            &at,
            std::path::Path::new("/elsewhere/remotesync")
        ));
        super::imp::disable(&at).unwrap();
        assert!(super::imp::current(&at).is_none());
        super::imp::disable(&at).unwrap();
    }
}
