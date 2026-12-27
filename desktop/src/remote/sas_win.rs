//! Ctrl+Alt+Del for a remote viewer, on Windows: the secure attention
//! sequence, which Windows takes from no simulated keys. `SendSAS` (sas.dll)
//! sends it for SYSTEM, once the `SoftwareSASGeneration` policy lets
//! services do so. The console agent, which hosts the session as SYSTEM
//! where RemoteSync's service runs, sets that policy the first time it's
//! needed; a node running as its user can do neither.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{s, w};

/// Where the policy is.
const POLICY_KEY: windows::core::PCWSTR =
    w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
const POLICY_VALUE: windows::core::PCWSTR = w!("SoftwareSASGeneration");

/// Sends the secure attention sequence to the console's session.
pub fn send() -> Result<()> {
    allow_services()?;
    // SAFETY: sas.dll is Windows' own; `SendSAS` takes one BOOL (whether
    // the caller is an Ease of Access application: no) and returns nothing.
    unsafe {
        let lib = LoadLibraryW(w!("sas.dll")).context("sas.dll")?;
        let Some(f) = GetProcAddress(lib, s!("SendSAS")) else {
            bail!("sas.dll has no SendSAS");
        };
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(f);
        send_sas(0);
    }
    Ok(())
}

/// Lets services generate the sequence: `SoftwareSASGeneration` 1
/// (services), or 3 where Ease of Access applications already may (2).
fn allow_services() -> Result<()> {
    // SAFETY: a key of HKLM opened (created if missing) and closed here;
    // the value is a DWORD read into and written from a local.
    unsafe {
        let mut key = HKEY::default();
        let r = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            POLICY_KEY,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        );
        if r != ERROR_SUCCESS {
            bail!(
                "the SoftwareSASGeneration policy cannot be set ({r:?}): Ctrl+Alt+Del requires Keep running when logged out"
            );
        }
        let mut value = [0u8; 4];
        let mut size = 4u32;
        let read = RegQueryValueExW(
            key,
            POLICY_VALUE,
            None,
            None,
            Some(value.as_mut_ptr()),
            Some(&mut size),
        );
        let now = if read == ERROR_SUCCESS {
            u32::from_le_bytes(value)
        } else {
            0
        };
        let want = match now {
            1 | 3 => None,
            2 => Some(3u32),
            _ => Some(1u32),
        };
        let result = match want {
            Some(v) => {
                let w = RegSetValueExW(key, POLICY_VALUE, None, REG_DWORD, Some(&v.to_le_bytes()));
                if w == ERROR_SUCCESS {
                    log::info!(
                        "desktop: services may now send Ctrl+Alt+Del (SoftwareSASGeneration {v})"
                    );
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(
                        "the SoftwareSASGeneration policy was not set ({w:?})"
                    ))
                }
            }
            None => Ok(()),
        };
        let _ = RegCloseKey(key);
        result
    }
}
