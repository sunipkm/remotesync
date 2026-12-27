//! Windows command line: `rss` in any terminal, with completions.
//!
//! The app (`remotesync.exe`) is a GUI program: a terminal doesn't wait for
//! it, nor pipe its output. So the installer also puts the console build
//! (`remotesync-cli.exe`) next to it as `bin\rss.exe`, and `remotesync
//! integrate install` (which the installer runs) adds that folder to the
//! user's PATH and, for PowerShell, completions: a script of RemoteSync's
//! own, loaded by a marked block in the user's profile. `integrate
//! uninstall` takes all of it out again.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, RegType};

const BEGIN: &str = "# >>> RemoteSync: rss completions >>>";
const END: &str = "# <<< RemoteSync: rss completions <<<";

/// `bin` next to the app, when it holds rss.exe (not in development).
fn bin_dir(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?.join("bin");
    bin.join("rss.exe").is_file().then_some(bin)
}

fn completions_file() -> PathBuf {
    crate::config::home_dir()
        .join("shell")
        .join("completions.ps1")
}

/// Windows PowerShell's and PowerShell 7's profiles (current user, current
/// host), each with the program that reads it.
fn profiles() -> Vec<(PathBuf, PathBuf)> {
    let Some(docs) = dirs::document_dir() else {
        return Vec::new();
    };
    let windir =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let mut out = vec![(
        windir.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
        docs.join(r"WindowsPowerShell\Microsoft.PowerShell_profile.ps1"),
    )];
    let pwsh = std::env::var_os("ProgramFiles")
        .map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe"))
        .filter(|p| p.is_file());
    if let Some(pwsh) = pwsh {
        out.push((
            pwsh,
            docs.join(r"PowerShell\Microsoft.PowerShell_profile.ps1"),
        ));
    }
    out
}

/// Whether `shell` runs local scripts (a profile, and ours): not when its
/// policy is Restricted (Windows' default) or AllSigned. A profile it
/// can't run would show an error each time it starts.
fn runs_scripts(shell: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new(shell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-ExecutionPolicy",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            let policy = String::from_utf8_lossy(&o.stdout)
                .trim()
                .to_ascii_lowercase();
            matches!(policy.as_str(), "remotesigned" | "unrestricted" | "bypass")
        })
}

/// `text` without our block (and the blank line before it).
fn without_block(text: &str) -> String {
    let Some(start) = text.find(BEGIN) else {
        return text.to_string();
    };
    let end = text[start..]
        .find(END)
        .map_or(text.len(), |i| start + i + END.len());
    let head = text[..start].trim_end_matches(['\r', '\n']);
    let tail = text[end..].trim_start_matches(['\r', '\n']);
    match (head.is_empty(), tail.is_empty()) {
        (true, _) => tail.to_string(),
        (false, true) => format!("{head}\r\n"),
        (false, false) => format!("{head}\r\n{tail}"),
    }
}

/// `text` with our block at its end, once.
fn with_block(text: &str, script: &Path) -> String {
    let rest = without_block(text);
    let block = format!(
        "{BEGIN}\r\n\
         $rssCompletions = '{}'\r\n\
         if (Test-Path $rssCompletions) {{ . $rssCompletions }}\r\n\
         {END}\r\n",
        script.display().to_string().replace('\'', "''")
    );
    if rest.trim().is_empty() {
        block
    } else {
        format!("{}\r\n\r\n{block}", rest.trim_end_matches(['\r', '\n']))
    }
}

/// Writes `text` keeping the file's encoding: UTF-8 with a BOM for a new
/// one, so Windows PowerShell doesn't read a non-ASCII path as ANSI.
fn write_profile(path: &Path, old: Option<&[u8]>, text: &str) -> Result<()> {
    const BOM: &[u8] = b"\xEF\xBB\xBF";
    let bom = old.is_none_or(|o| o.starts_with(BOM));
    let mut bytes = if bom { BOM.to_vec() } else { Vec::new() };
    bytes.extend_from_slice(text.as_bytes());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

fn read_profile(path: &Path) -> Option<(Vec<u8>, String)> {
    let bytes = std::fs::read(path).ok()?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    // Not UTF-8 (UTF-16, or ANSI with non-ASCII text): left alone.
    let text = std::str::from_utf8(body).ok()?.to_string();
    Some((bytes, text))
}

/// The user's PATH, as stored (a list, and whether it's REG_EXPAND_SZ).
fn user_path(env: &RegKey) -> (Vec<String>, bool) {
    match env.get_raw_value("Path") {
        Ok(v) => {
            let expand = v.vtype == RegType::REG_EXPAND_SZ;
            let units: Vec<u16> = v
                .bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .take_while(|&u| u != 0)
                .collect();
            let s = String::from_utf16_lossy(&units);
            (
                s.split(';')
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect(),
                expand,
            )
        }
        Err(_) => (Vec::new(), true),
    }
}

fn set_user_path(env: &RegKey, parts: &[String], expand: bool) -> Result<()> {
    let s = parts.join(";");
    let mut bytes: Vec<u8> = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    if bytes.is_empty() {
        bytes = vec![0, 0];
    }
    let vtype = if expand {
        RegType::REG_EXPAND_SZ
    } else {
        RegType::REG_SZ
    };
    env.set_raw_value(
        "Path",
        &winreg::RegValue {
            bytes: bytes.into(),
            vtype,
        },
    )?;
    // New terminals (and Explorer) pick up the change.
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
        };
        let what: Vec<u16> = "Environment".encode_utf16().chain([0]).collect();
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            what.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            std::ptr::null_mut(),
        );
    }
    Ok(())
}

/// Puts `dir` on every user's PATH, or takes it off (as an administrator:
/// a host device's installer). Nothing is written unless the PATH was
/// read: it is the system's.
pub(crate) fn machine_path(dir: &Path, on: bool) -> Result<()> {
    let env = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            KEY_READ | KEY_WRITE,
        )
        .context("opening the system's environment settings")?;
    env.get_raw_value("Path")
        .context("reading the system's PATH")?;
    let (parts, expand) = user_path(&env);
    let mut new: Vec<String> = parts
        .iter()
        .filter(|p| !same_dir(p, dir))
        .cloned()
        .collect();
    if on {
        if new.len() != parts.len() {
            return Ok(());
        }
        new.push(dir.display().to_string());
    }
    if new.len() != parts.len() {
        set_user_path(&env, &new, expand)?;
    }
    Ok(())
}

fn same_dir(a: &str, b: &Path) -> bool {
    a.trim_end_matches('\\')
        .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'))
}

/// Puts `bin\rss.exe` on the PATH and its PowerShell completions in place.
/// Says what it did, or nothing when there's no rss.exe here.
pub fn install(exe: &Path) -> Result<String> {
    let exe = PathBuf::from(exe.to_string_lossy().trim_start_matches(r"\\?\"));
    let Some(bin) = bin_dir(&exe) else {
        return Ok(String::new());
    };
    let env = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
        .context("opening your environment settings")?;
    let (mut parts, expand) = user_path(&env);
    if !parts.iter().any(|p| same_dir(p, &bin)) {
        parts.push(bin.display().to_string());
        set_user_path(&env, &parts, expand)?;
    }

    let script = completions_file();
    let mut buf = Vec::new();
    crate::docs::completions(
        crate::rss::command(),
        clap_complete::Shell::PowerShell,
        &mut buf,
    );
    if let Some(dir) = script.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend(buf);
    std::fs::write(&script, bytes)?;
    let mut shells = Vec::new();
    for (shell, profile) in profiles() {
        let old = read_profile(&profile);
        if profile.exists() && old.is_none() {
            continue;
        }
        if !runs_scripts(&shell) {
            continue;
        }
        let text = old.as_ref().map_or("", |(_, t)| t.as_str());
        let new = with_block(text, &script);
        if new != text {
            write_profile(&profile, old.as_ref().map(|(b, _)| b.as_slice()), &new)?;
        }
        shells.push(if shell.ends_with("pwsh.exe") {
            "PowerShell 7"
        } else {
            "Windows PowerShell"
        });
    }
    let completions = if shells.is_empty() {
        " (without completions: PowerShell does not run scripts on this computer; see `rss completions powershell`)"
            .to_string()
    } else {
        format!(", with completions in {}", shells.join(" and "))
    };
    Ok(format!(
        "rss is on your PATH in new terminals{completions}."
    ))
}

/// Takes rss off the PATH and its completions out of PowerShell.
pub fn uninstall(exe: &Path) -> Result<String> {
    let exe = PathBuf::from(exe.to_string_lossy().trim_start_matches(r"\\?\"));
    let bin = exe.parent().map(|d| d.join("bin"));
    if let (Some(bin), Ok(env)) = (
        bin,
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE),
    ) {
        let (parts, expand) = user_path(&env);
        let kept: Vec<String> = parts
            .iter()
            .filter(|p| !same_dir(p, &bin))
            .cloned()
            .collect();
        if kept.len() != parts.len() {
            set_user_path(&env, &kept, expand)?;
        }
    }
    for (_, profile) in profiles() {
        if let Some((bytes, text)) = read_profile(&profile)
            && text.contains(BEGIN)
        {
            write_profile(&profile, Some(&bytes), &without_block(&text))?;
        }
    }
    let _ = std::fs::remove_file(completions_file());
    Ok("Removed rss from your PATH.".into())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn profile_block_goes_in_once_and_comes_out() {
        let script = Path::new(r"C:\Users\o'neil\AppData\Roaming\remotesync\shell\completions.ps1");
        let added = with_block("Set-Alias ll ls\r\n", script);
        assert!(added.starts_with("Set-Alias ll ls\r\n\r\n# >>>"));
        assert!(added.contains("'C:\\Users\\o''neil\\"));
        assert_eq!(with_block(&added, script), added);
        assert_eq!(without_block(&added), "Set-Alias ll ls\r\n");
        assert_eq!(without_block(&with_block("", script)), "");
    }
}
