//! Windows: a host device (`remotesync-host`), a computer that other
//! devices view and control through remote desktop, with no app on it.
//!
//! The service runs one node, the computer's own, in place of a node for
//! each enrolled user. It is recorded as they are, under the SID of the
//! account it runs as ([`SID`], LocalService): the service holds the
//! device's key and hands it over as the node starts. The account has few
//! rights, and the node's token has its privileges removed, as the node is
//! what the network reaches.
//!
//! - **The home** is `ProgramData\RemoteSync\host`, for SYSTEM,
//!   administrators and that account.
//! - **Commands** (`remotesync host <command>`) run as an administrator,
//!   whom the node's control pipe admits (see [`super::own_pipe_security`]).
//! - **The screen**: the node receives the console agent whoever's session
//!   is on the console, the login screen included.
//! - **Received files** go to [`downloads`]. They take the folder's
//!   permissions, as Windows has files inherit them.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcessId,
    PROCESS_INFORMATION, STARTUPINFOW,
};

use super::folder::{make_private_dir, private_dir};
use super::install::{ACCESS, manager, stop};
use super::security::Owned;
use super::{NO_SESSION, SERVICE, data_dir, user_dir};

/// LocalService, whose account the node runs as.
pub(super) const SID: &str = "S-1-5-19";
const ACCOUNT: &str = r"NT AUTHORITY\LOCAL SERVICE";
/// SYSTEM and administrators: everything; the node: read, write, delete.
const HOME_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)";
/// The folder for received files, unless it is the default: a value only
/// administrators change.
const KEY: &str = r"SOFTWARE\RemoteSync";
const DOWNLOADS: &str = "HostDownloads";

/// Whether this program is a host device's.
pub fn is() -> bool {
    crate::desktop::part().is_some_and(|p| p.host())
}

/// The host device's RemoteSync home.
pub fn home() -> PathBuf {
    data_dir().join("host")
}

/// Whether the control pipe owned by `sid` is the host device's, for a
/// command of its administrator's.
pub(super) fn owns_pipe(sid: &str) -> bool {
    sid == SID && is() && crate::config::home_dir() == home()
}

/// Where received files go.
pub fn downloads() -> PathBuf {
    winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey(KEY)
        .and_then(|k| k.get_value::<String, _>(DOWNLOADS))
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .unwrap_or_else(default_downloads)
}

pub fn default_downloads() -> PathBuf {
    std::env::var_os("PUBLIC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
        .join(r"Downloads\RemoteSync")
}

/// As an administrator: received files go to `folder` (None: the default)
/// from the node's next start. The node receives access to it, and loses
/// access to the one before.
pub fn set_downloads(folder: Option<&Path>) -> Result<()> {
    let before = downloads();
    let next = folder.map_or_else(default_downloads, Path::to_path_buf);
    if folder.is_none() {
        std::fs::create_dir_all(&next).with_context(|| format!("creating {}", next.display()))?;
    }
    access(&next, true)?;
    let (key, _) = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .create_subkey(KEY)
        .context("saving the setting")?;
    match folder {
        Some(f) => {
            let f = f.to_str().context("the folder's name is not Unicode")?;
            key.set_value(DOWNLOADS, &f).context("saving the setting")?;
        }
        None => match key.delete_value(DOWNLOADS) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("saving the setting");
            }
            _ => {}
        },
    }
    if before != next
        && before.is_dir()
        && let Err(e) = access(&before, false)
    {
        log::warn!("{e:#}");
    }
    Ok(())
}

/// Gives the node access to `folder` and what is in it, or takes it away.
fn access(folder: &Path, give: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let mut icacls = std::process::Command::new(system_program("icacls.exe"));
    icacls.arg(folder);
    if give {
        icacls.args(["/grant", &format!("*{SID}:(OI)(CI)M")]);
    } else {
        icacls.args(["/remove:g", &format!("*{SID}")]);
    }
    let out = icacls
        .arg("/Q")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("icacls")?;
    if !out.status.success() {
        bail!(
            "the permissions of {} cannot be changed: {}",
            folder.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// A program of Windows', by its full path: this runs as an administrator.
pub(super) fn system_program(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join("System32")
        .join(name)
}

/// As an administrator (the installer), before the service starts: the
/// device's identity, kept if there is one, its home, and the folder for
/// received files.
pub(super) fn create() -> Result<()> {
    use remotesync_net::identity::{CERT_FILE, HELD_FILE, KEY_FILE, generate};
    let home = home();
    private_dir(&home, HOME_SDDL)?;
    let dir = user_dir(SID);
    make_private_dir(&dir)?;
    if !dir.join(KEY_FILE).is_file() {
        let (cert, key) = generate()?;
        std::fs::write(dir.join(CERT_FILE), &cert)?;
        std::fs::write(dir.join(KEY_FILE), &key)?;
        log::info!("host device: created its identity");
    }
    std::fs::write(dir.join("user"), format!("{ACCOUNT}\n"))?;
    std::fs::write(dir.join("home"), format!("{}\n", home.display()))?;
    std::fs::write(
        home.join(HELD_FILE),
        "This device's key is held by RemoteSync's service.\n",
    )?;
    if let Err(e) = on_path(true) {
        log::warn!("host device: the PATH: {e:#}");
    }
    // A folder set before stays set.
    if downloads() == default_downloads()
        && let Err(e) = set_downloads(None)
    {
        log::warn!("host device: the folder for received files: {e:#}");
    }
    Ok(())
}

/// As an administrator (the uninstaller): the device's home goes, with its
/// key (see [`super::install::uninstall`]). Received files stay.
pub(super) fn remove() {
    let _ = on_path(false);
    super::tasks::forget();
    let folder = downloads();
    if folder.is_dir()
        && let Err(e) = access(&folder, false)
    {
        log::warn!("{e:#}");
    }
    if let Ok(key) = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(KEY, winreg::enums::KEY_SET_VALUE)
    {
        let _ = key.delete_value(DOWNLOADS);
    }
    if let Err(e) = std::fs::remove_dir_all(home()) {
        log::warn!("removing the host device's files: {e}");
    }
}

/// `remotesync` in every terminal, or not.
fn on_path(on: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("the program has no folder")?;
    crate::wincli::machine_path(dir, on)
}

/// The node's token (SYSTEM only): LocalService, without its privileges.
pub(super) fn token() -> Result<Owned> {
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, LOGON32_LOGON_SERVICE,
        LOGON32_PROVIDER_DEFAULT, LogonUserW,
    };
    let name = widestring::u16cstr!("LocalService");
    let domain = widestring::u16cstr!("NT AUTHORITY");
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the strings end in a NUL; a service account has no password.
    let ok = unsafe {
        LogonUserW(
            name.as_ptr(),
            domain.as_ptr(),
            std::ptr::null(),
            LOGON32_LOGON_SERVICE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    if ok == 0 {
        bail!("cannot log {ACCOUNT} on ({})", unsafe { GetLastError() });
    }
    let token = Owned(token);
    let mut limited: HANDLE = std::ptr::null_mut();
    // SAFETY: a token of this process's; no SIDs or privileges are listed.
    let ok = unsafe {
        CreateRestrictedToken(
            token.0,
            DISABLE_MAX_PRIVILEGE,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            &mut limited,
        )
    };
    if ok == 0 {
        bail!("cannot limit the node's token ({})", unsafe {
            GetLastError()
        });
    }
    Ok(Owned(limited))
}

/// As an administrator: the service started again, and the node with it.
pub fn restart() -> Result<()> {
    let service = manager()?
        .open_service(SERVICE, ACCESS)
        .context("RemoteSync's service is not installed")?;
    stop(&service);
    service
        .start(&[] as &[&std::ffi::OsStr])
        .context("starting RemoteSync's service")
}

/// The console agent's (SYSTEM): runs this program with `args` as the user
/// whose session this is, on their desktop. An error at the login screen.
/// `args` are words without spaces or quotes.
pub fn run_as_session_user(args: &[&str]) -> Result<()> {
    let mut session = NO_SESSION;
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: both write to a local; the token is closed when dropped.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0
        || unsafe { WTSQueryUserToken(session, &mut token) } == 0
    {
        bail!("no user is logged in");
    }
    let token = Owned(token);
    let exe = std::env::current_exe()?;
    let mut line = format!("\"{}\"", exe.display());
    for a in args {
        if a.contains(|c: char| c.is_whitespace() || c == '"') {
            bail!("not a word: {a}");
        }
        line.push(' ');
        line.push_str(a);
    }
    let mut line = widestring::U16CString::from_str(line)?.into_vec_with_nul();
    let mut desktop = widestring::U16CString::from_str(r"winsta0\default")?.into_vec_with_nul();
    // SAFETY: every pointer is to a local that outlives the call; the
    // handles returned are closed here.
    unsafe {
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut env, token.0, 0) == 0 {
            bail!("cannot make the user's environment ({})", GetLastError());
        }
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessAsUserW(
            token.0,
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env,
            std::ptr::null(),
            &si,
            &mut pi,
        );
        let error = GetLastError();
        DestroyEnvironmentBlock(env);
        if started == 0 {
            bail!("cannot start it ({error})");
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}
