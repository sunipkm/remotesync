//! Windows' sign-in screen (see docs/SERVICE.md, "Windows"): which node the
//! service gives the computer's screen to, and the setting *Type at the
//! login screen*, which gives it to one administrator's node while nobody
//! is signed in there.
//!
//! - **The owner** is the administrator who turned the setting on: their
//!   SID, under `HKEY_LOCAL_MACHINE\SOFTWARE\RemoteSync`, which everyone may
//!   read and only administrators and SYSTEM may write. Only they turn it
//!   off, and it ends when they stop *Keep running when logged out*.
//! - **Who uses that node** (which devices view and control the computer)
//!   is the node's own to decide, as for its user's desktop.

/// Whether the node of user `node` receives the computer's screen, or why
/// not (shown to the viewer). `on_screen`: whose session is on it, `None`
/// at the sign-in screen; `owner`: whose node receives that one.
pub fn shown_to(
    on_screen: Option<&str>,
    node: &str,
    owner: Option<&str>,
) -> Result<(), &'static str> {
    match on_screen {
        Some(user) if user == node => Ok(()),
        Some(_) => Err("Another user is signed in on this computer"),
        None if owner == Some(node) => Ok(()),
        None => Err(
            "Nobody is signed in on this computer, and Type at the login screen is off for this device",
        ),
    }
}

#[cfg(windows)]
pub use imp::{forget, off, on, owner, state, status};

#[cfg(windows)]
mod imp {
    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, SECURITY_MAX_SID_SIZE, TokenElevationTypeFull,
        TokenElevationTypeLimited, WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SW_HIDE};
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    use crate::winservice;

    const KEY: &str = r"SOFTWARE\RemoteSync";
    const VALUE: &str = "SignInScreenOwner";

    /// The SID of the administrator who turned the setting on.
    pub fn owner() -> Option<String> {
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey(KEY)
            .and_then(|k| k.get_value::<String, _>(VALUE))
            .ok()
            .filter(|sid| !sid.is_empty())
    }

    /// Clears the setting (as an administrator or SYSTEM).
    pub fn forget() -> Result<()> {
        if owner().is_none() {
            return Ok(());
        }
        let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(KEY)?;
        key.delete_value(VALUE)?;
        Ok(())
    }

    /// Whether this process may act as an administrator now.
    fn elevated() -> bool {
        let mut sid = [0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut len = std::mem::size_of_val(&sid) as u32;
        let mut member = 0;
        // SAFETY: `sid` holds SECURITY_MAX_SID_SIZE bytes, the most a SID
        // takes; no token means this process's own.
        unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                std::ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &mut len,
            ) != 0
                && CheckTokenMembership(std::ptr::null_mut(), sid.as_mut_ptr().cast(), &mut member)
                    != 0
                && member != 0
        }
    }

    /// Whether this user administers the computer: also when this process
    /// runs without those rights, as an administrator's programs do.
    fn is_admin() -> bool {
        elevated()
            || winservice::elevation_type()
                .is_some_and(|t| t == TokenElevationTypeFull || t == TokenElevationTypeLimited)
    }

    /// Runs `remotesync login-screen <verb>` as an administrator (Windows
    /// asks), and waits for it.
    fn elevate(verb: &str) -> Result<()> {
        let exe = widestring::U16CString::from_os_str(std::env::current_exe()?.as_os_str())?;
        let args = widestring::U16CString::from_str(format!("login-screen {verb}"))?;
        let runas = widestring::U16CString::from_str("runas")?;
        // SAFETY: the strings outlive the call, which SEE_MASK_NOASYNC
        // completes before it returns; the process handle is closed here.
        unsafe {
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
            // The prompt comes up in front of the window that asked.
            info.hwnd = GetForegroundWindow();
            info.lpVerb = runas.as_ptr();
            info.lpFile = exe.as_ptr();
            info.lpParameters = args.as_ptr();
            info.nShow = SW_HIDE;
            if ShellExecuteExW(&mut info) == 0 {
                match GetLastError() {
                    ERROR_CANCELLED => {
                        bail!("Not changed: administrator authorization was not granted")
                    }
                    e => bail!("could not request administrator authorization ({e})"),
                }
            }
            if info.hProcess.is_null() {
                bail!("could not request administrator authorization");
            }
            let mut code = 1;
            WaitForSingleObject(info.hProcess, INFINITE);
            let read = GetExitCodeProcess(info.hProcess, &mut code);
            CloseHandle(info.hProcess);
            if read == 0 || code != 0 {
                bail!(
                    "Not changed. For the reason, run this in a terminal opened as administrator: remotesync login-screen {verb}"
                );
            }
        }
        Ok(())
    }

    /// Whoever turned it on, unless that is `me`.
    fn not_anothers(me: &str) -> Result<()> {
        if let Some(o) = owner()
            && o != me
        {
            let who = winservice::account_name(&o).unwrap_or(o);
            bail!("{who} turned this on. Only {who} may turn it off.");
        }
        Ok(())
    }

    /// Turns the setting on for this user: an administrator who keeps
    /// RemoteSync running when logged out, unless another turned it on.
    pub fn on() -> Result<String> {
        let me = winservice::own_sid()?;
        if !winservice::system_wide() || !winservice::installed() {
            bail!("requires RemoteSync installed for everyone on this computer");
        }
        if !is_admin() {
            bail!("requires an administrator of this computer");
        }
        if !winservice::enrolled() {
            bail!(
                "turn on Keep running when logged out first: the login screen is reached through it"
            );
        }
        not_anothers(&me)?;
        if elevated() {
            // The service's records (administrators read them), not only
            // the marker in the user's home.
            if !winservice::keeps_running(&me) {
                bail!("RemoteSync's service does not run this user's RemoteSync");
            }
            let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE)
                .create_subkey(KEY)
                .context("saving the setting")?;
            key.set_value(VALUE, &me).context("saving the setting")?;
        } else {
            elevate("on")?;
        }
        Ok(
            "Your other devices can now type at the login screen, through this user's RemoteSync"
                .into(),
        )
    }

    /// Turns the setting off, for its owner only.
    pub fn off() -> Result<String> {
        not_anothers(&winservice::own_sid()?)?;
        if owner().is_some() {
            if elevated() {
                forget()?;
            } else {
                elevate("off")?;
            }
        }
        Ok("Your other devices can no longer type at the login screen".into())
    }

    /// The app's view of the setting, as `loginscreen::State` on Linux.
    #[derive(Debug, Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct State {
        /// Offered here: RemoteSync is installed for everyone, and this user
        /// administers the computer and keeps RemoteSync running.
        pub available: bool,
        pub on: bool,
        /// This user turned it on (only they turn it off).
        pub mine: bool,
        /// Who turned it on.
        pub owner: Option<String>,
    }

    /// Whether the app offers the setting to this user, and its state.
    pub fn state() -> State {
        let o = owner();
        State {
            available: winservice::system_wide()
                && winservice::installed()
                && winservice::enrolled()
                && is_admin(),
            on: o.is_some(),
            mine: o.is_some() && winservice::own_sid().ok() == o,
            owner: o.map(|o| winservice::account_name(&o).unwrap_or(o)),
        }
    }

    /// What `remotesync login-screen status` says.
    pub fn status() -> String {
        match owner() {
            Some(o) => {
                let who = winservice::account_name(&o).unwrap_or(o);
                format!(
                    "On: {who}'s other devices can type at the login screen (turned on by {who})"
                )
            }
            None => "Off".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shown_to;

    const ANN: &str = "S-1-5-21-1-1001";
    const BOB: &str = "S-1-5-21-1-1002";

    #[test]
    fn a_signed_in_user_has_the_screen_alone() {
        assert!(shown_to(Some(ANN), ANN, None).is_ok());
        assert!(shown_to(Some(ANN), BOB, None).is_err());
        // The setting's owner included: another's session stays off limits.
        assert!(shown_to(Some(ANN), BOB, Some(BOB)).is_err());
        assert!(shown_to(Some(ANN), ANN, Some(BOB)).is_ok());
    }

    #[test]
    fn the_sign_in_screen_is_the_settings_owners() {
        assert!(shown_to(None, ANN, None).is_err());
        assert!(shown_to(None, ANN, Some(BOB)).is_err());
        assert!(shown_to(None, ANN, Some(ANN)).is_ok());
    }
}
