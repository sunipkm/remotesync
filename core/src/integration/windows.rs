//! Explorer's context menu: per-user registry verbs.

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
    Ok("Removed".into())
}

pub fn is_installed() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(ROOTS[0])
        .is_ok()
}
