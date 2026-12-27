//! Users, tokens and security descriptors.

use anyhow::{Result, bail};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenElevationType,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::host;

/// A handle closed when dropped.
pub(super) struct Owned(pub(super) HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// How this process's rights relate to its user's
/// (`TOKEN_ELEVATION_TYPE`): an administrator's programs run with limited
/// ones until Windows asks.
pub(crate) fn elevation_type() -> Option<i32> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = Owned(token);
    let mut kind = 0i32;
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevationType,
            (&raw mut kind).cast(),
            std::mem::size_of::<i32>() as u32,
            &mut len,
        )
    };
    (ok != 0).then_some(kind)
}

/// The user a token is for, as a SID string.
pub(super) fn token_user(token: HANDLE) -> Result<String> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    // u64s: TOKEN_USER holds pointers.
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0
    {
        bail!("cannot read the token's user ({})", unsafe {
            GetLastError()
        });
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut s: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        bail!("cannot read the SID");
    }
    let sid = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
    unsafe { LocalFree(s.cast()) };
    Ok(sid)
}

pub(super) fn process_user(pid: u32) -> Result<String> {
    let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        bail!("cannot open process {pid}");
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
        bail!("cannot read process {pid}'s user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// The SID of the user this process runs as.
pub(crate) fn own_sid() -> Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        bail!("cannot read this process's user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// An account's `DOMAIN\name`, by SID.
pub(crate) fn account_name(sid: &str) -> Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
    let w = widestring::U16CString::from_str(sid)?;
    let mut psid: PSID = std::ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut psid) } == 0 {
        bail!("bad SID {sid}");
    }
    let mut name = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            psid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    unsafe { LocalFree(psid.cast()) };
    if ok == 0 {
        bail!("no account for {sid} ({})", unsafe { GetLastError() });
    }
    Ok(format!(
        r"{}\{}",
        String::from_utf16_lossy(domain.get(..domain_len as usize).unwrap_or_default()),
        String::from_utf16_lossy(name.get(..name_len as usize).unwrap_or_default())
    ))
}

/// A pipe only this user (any logon of theirs) and SYSTEM may use.
pub fn own_pipe_security() -> Result<SecurityDescriptor> {
    // Owned by this user (clients check: see [`owned_by_me`]).
    let me = own_sid()?;
    // A host device's node has administrators' commands, not a user's.
    let admins = if host::is() && me == host::SID {
        "(A;;GA;;;BA)"
    } else {
        ""
    };
    let sddl = format!("O:{me}D:P(A;;GA;;;SY)(A;;GA;;;{me}){admins}");
    let sddl = widestring::U16CString::from_str(sddl)?;
    Ok(SecurityDescriptor::deserialize(&sddl)?)
}

/// Whether the kernel object behind `handle` (a pipe) is owned by this
/// process's user: one this user's RemoteSync made (see
/// [`own_pipe_security`]), not one another user put up under its name.
pub fn owned_by_me(handle: std::os::windows::io::RawHandle) -> bool {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let err = unsafe {
        GetSecurityInfo(
            handle as HANDLE,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 || owner.is_null() {
        return false;
    }
    let mut s: *mut u16 = std::ptr::null_mut();
    let sid = if unsafe { ConvertSidToStringSidW(owner, &mut s) } != 0 {
        let v = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
        unsafe { LocalFree(s.cast()) };
        Some(v)
    } else {
        None
    };
    unsafe { LocalFree(sd.cast()) };
    sid.is_some_and(|sid| own_sid().is_ok_and(|me| me == sid) || host::owns_pipe(&sid))
}

/// A security descriptor from SDDL, freed when dropped.
pub(super) struct Sd(pub(super) PSECURITY_DESCRIPTOR);

impl Sd {
    pub(super) fn new(sddl: &str) -> Result<Sd> {
        let w = widestring::U16CString::from_str(sddl)?;
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                1,
                &mut sd,
                std::ptr::null_mut(),
            )
        } == 0
        {
            bail!("bad security descriptor {sddl} ({})", unsafe {
                GetLastError()
            });
        }
        Ok(Sd(sd))
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0.cast()) };
    }
}
