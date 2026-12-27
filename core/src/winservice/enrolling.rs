//! Taking a user's device key into the service's keeping, and giving it back.

use std::os::windows::io::{AsHandle, AsRawHandle};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode};
use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
use windows_sys::Win32::Security::RevertToSelf;
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;

use super::folder::make_private_dir;
use super::nodes::{HELD, NODES, enrolled_sids, ensure_node, record};
use super::security::account_name;
use super::{host, system_wide, user_dir};
use crate::Locked;

/// Acts as the pipe's client until dropped.
struct AsClient;

impl AsClient {
    fn new(conn: &DuplexPipeStream<pipe_mode::Bytes>) -> Result<AsClient> {
        if unsafe { ImpersonateNamedPipeClient(conn.as_handle().as_raw_handle() as HANDLE) } == 0 {
            bail!("cannot act as the user ({})", unsafe { GetLastError() });
        }
        Ok(AsClient)
    }
}

impl Drop for AsClient {
    fn drop(&mut self) {
        unsafe { RevertToSelf() };
    }
}

/// `sid` (whose request came on `conn`) keeps RemoteSync running: the
/// device's certificate and key, read from `home` as the user, go to the
/// service's records; the user's home keeps the certificate and the
/// marker in place of the key; their node starts.
pub(super) fn enroll_user(
    conn: &DuplexPipeStream<pipe_mode::Bytes>,
    sid: &str,
    home: &Path,
) -> Result<()> {
    use remotesync_net::identity::{CERT_FILE, HELD_FILE, KEY_FILE};
    if !system_wide() {
        bail!("RemoteSync is not installed for everyone on this computer");
    }
    if host::is() {
        bail!("this computer is a host device, whose service runs no user's RemoteSync");
    }
    if !home.is_absolute() {
        bail!("not a folder: {}", home.display());
    }
    let user = account_name(sid)?;
    let dir = user_dir(sid);
    let (cert, key) = {
        let _as = AsClient::new(conn)?;
        let cert = std::fs::read_to_string(home.join(CERT_FILE));
        let key = std::fs::read_to_string(home.join(KEY_FILE));
        match (cert, key) {
            (Ok(c), Ok(k)) => (c, k),
            // Enrolled already (the key is here).
            (Ok(c), Err(_)) if dir.join(KEY_FILE).is_file() && home.join(HELD_FILE).exists() => {
                drop(c);
                drop(_as);
                return ensure_node(sid);
            }
            (c, k) => bail!(
                "no device identity in {}: {}",
                home.display(),
                c.err()
                    .or(k.err())
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            ),
        }
    };
    remotesync_net::identity::validate(&cert, &key)?;
    make_private_dir(&dir)?;
    std::fs::write(dir.join("user"), format!("{user}\n"))?;
    std::fs::write(dir.join("home"), format!("{}\n", home.display()))?;
    std::fs::write(dir.join(CERT_FILE), &cert)?;
    std::fs::write(dir.join(KEY_FILE), &key)?;
    {
        let _as = AsClient::new(conn)?;
        std::fs::write(
            home.join(HELD_FILE),
            "This device's key is held by RemoteSync's service (Keep running when logged out).\n",
        )?;
        std::fs::remove_file(home.join(KEY_FILE))?;
    }
    log::info!("enrolled {user} ({sid})");
    HELD.locked().retain(|(u, _)| u != sid);
    ensure_node(sid)
}

/// `sid` no longer keeps RemoteSync running: their node ends, and the key
/// goes back to their home (written as the user).
pub(super) fn leave_user(conn: &DuplexPipeStream<pipe_mode::Bytes>, sid: &str) -> Result<()> {
    use remotesync_net::identity::{HELD_FILE, KEY_FILE};
    let dir = user_dir(sid);
    if !dir.is_dir() {
        return Ok(());
    }
    if let Some(n) = NODES.locked().remove(sid) {
        n.end();
    }
    let key = std::fs::read_to_string(dir.join(KEY_FILE))?;
    let home = record(sid, "home")?;
    let home = PathBuf::from(home.trim());
    {
        let _as = AsClient::new(conn)?;
        remotesync_net::identity::write_private(&home.join(KEY_FILE), key.as_bytes())?;
        let _ = std::fs::remove_file(home.join(HELD_FILE));
    }
    std::fs::remove_dir_all(&dir)?;
    // The sign-in screen was reached through the node that ended.
    if crate::signin::owner().as_deref() == Some(sid)
        && let Err(e) = crate::signin::forget()
    {
        log::warn!("turning off the sign-in screen's setting: {e:#}");
    }
    log::info!("took {sid} out");
    Ok(())
}

/// As an administrator, at uninstall: every enrolled user's key goes back
/// to their home.
pub(super) fn give_back_all() {
    use remotesync_net::identity::{HELD_FILE, KEY_FILE};
    for sid in enrolled_sids() {
        let dir = user_dir(&sid);
        let back = || -> Result<()> {
            let key = std::fs::read_to_string(dir.join(KEY_FILE))?;
            let home = PathBuf::from(record(&sid, "home")?.trim());
            remotesync_net::identity::write_private(&home.join(KEY_FILE), key.as_bytes())?;
            let _ = std::fs::remove_file(home.join(HELD_FILE));
            Ok(())
        };
        match back() {
            Ok(()) => log::info!("gave {sid}'s key back"),
            Err(e) => log::warn!("giving {sid}'s key back: {e:#}"),
        }
    }
}
