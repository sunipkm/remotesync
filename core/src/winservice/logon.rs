//! Logging a user on without a password, and loading their profile.

use anyhow::{Context, Result, anyhow, bail};
use windows_sys::Win32::Foundation::{GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::Authentication::Identity::{
    KERB_S4U_LOGON, KerbS4ULogon, LSA_STRING, LSA_UNICODE_STRING, LsaDeregisterLogonProcess,
    LsaFreeReturnBuffer, LsaLogonUser, LsaLookupAuthenticationPackage, LsaNtStatusToWinError,
    LsaRegisterLogonProcess, MSV1_0_S4U_LOGON, MsV1_0S4ULogon, SECURITY_LOGON_TYPE,
};
use windows_sys::Win32::Security::{AllocateLocallyUniqueId, QUOTA_LIMITS, TOKEN_SOURCE};
use windows_sys::Win32::UI::Shell::{LoadUserProfileW, PROFILEINFOW};

use super::security::Owned;

/// An ANSI string for LSA, borrowing `s` (which must outlive it).
fn lsa_string(s: &[u8]) -> LSA_STRING {
    LSA_STRING {
        Length: s.len() as u16,
        MaximumLength: s.len() as u16,
        Buffer: s.as_ptr() as *mut u8,
    }
}

/// A token for `user` (`DOMAIN\name`) without their password: an S4U logon
/// through LSA, as the service (which holds the TCB privilege this needs).
/// MSV1_0 for an account of this computer (a local or Microsoft account),
/// Kerberos for a domain's.
pub(super) fn s4u_logon(user: &str) -> Result<Owned> {
    let (domain, name) = user
        .split_once('\\')
        .with_context(|| format!("not DOMAIN\\name: {user}"))?;
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    let local = domain.eq_ignore_ascii_case(&computer);
    let err =
        |what: &str, status: i32| anyhow!("{what} ({})", unsafe { LsaNtStatusToWinError(status) });
    unsafe {
        let process_name = b"RemoteSync";
        let mut lsa: HANDLE = std::ptr::null_mut();
        let mut mode = 0u32;
        let s = LsaRegisterLogonProcess(&lsa_string(process_name), &mut lsa, &mut mode);
        if s != 0 {
            return Err(err("cannot reach LSA", s));
        }
        struct Lsa(HANDLE);
        impl Drop for Lsa {
            fn drop(&mut self) {
                unsafe { LsaDeregisterLogonProcess(self.0) };
            }
        }
        let lsa = Lsa(lsa);
        let package_name: &[u8] = if local {
            b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0"
        } else {
            b"Kerberos"
        };
        let mut package = 0u32;
        let s = LsaLookupAuthenticationPackage(lsa.0, &lsa_string(package_name), &mut package);
        if s != 0 {
            return Err(err("no authentication package", s));
        }
        // The logon structure, followed by its two strings, in one buffer
        // (the strings point into it). MSV1_0_S4U_LOGON and KERB_S4U_LOGON
        // share a layout.
        let name_w: Vec<u16> = name.encode_utf16().collect();
        let domain_w: Vec<u16> = domain.encode_utf16().collect();
        let head = std::mem::size_of::<MSV1_0_S4U_LOGON>();
        let bytes = head + (name_w.len() + domain_w.len()) * 2;
        let mut buf = vec![0u64; bytes.div_ceil(8)];
        let base = buf.as_mut_ptr() as *mut u8;
        let name_at = base.add(head) as *mut u16;
        std::ptr::copy_nonoverlapping(name_w.as_ptr(), name_at, name_w.len());
        let domain_at = name_at.add(name_w.len());
        std::ptr::copy_nonoverlapping(domain_w.as_ptr(), domain_at, domain_w.len());
        let ustr = |p: *mut u16, len: usize| LSA_UNICODE_STRING {
            Length: (len * 2) as u16,
            MaximumLength: (len * 2) as u16,
            Buffer: p,
        };
        if local {
            *(base as *mut MSV1_0_S4U_LOGON) = MSV1_0_S4U_LOGON {
                MessageType: MsV1_0S4ULogon,
                Flags: 0,
                UserPrincipalName: ustr(name_at, name_w.len()),
                DomainName: ustr(domain_at, domain_w.len()),
            };
        } else {
            *(base as *mut KERB_S4U_LOGON) = KERB_S4U_LOGON {
                MessageType: KerbS4ULogon,
                Flags: 0,
                ClientUpn: ustr(name_at, name_w.len()),
                ClientRealm: ustr(domain_at, domain_w.len()),
            };
        }
        let mut source: TOKEN_SOURCE = std::mem::zeroed();
        for (d, s) in source.SourceName.iter_mut().zip(b"RmtSync") {
            *d = *s as _;
        }
        let mut luid: LUID = std::mem::zeroed();
        AllocateLocallyUniqueId(&mut luid);
        source.SourceIdentifier = luid;
        let origin = b"RemoteSync service";
        let mut last = 0;
        // Network first (every user may), then Batch.
        for kind in [SECURITY_LOGON_TYPE::Network, SECURITY_LOGON_TYPE::Batch] {
            let mut profile: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut profile_len = 0u32;
            let mut logon_id: LUID = std::mem::zeroed();
            let mut token: HANDLE = std::ptr::null_mut();
            let mut quotas: QUOTA_LIMITS = std::mem::zeroed();
            let mut sub = 0i32;
            let s = LsaLogonUser(
                lsa.0,
                &lsa_string(origin),
                kind,
                package,
                buf.as_ptr().cast(),
                bytes as u32,
                std::ptr::null(),
                &source,
                &mut profile,
                &mut profile_len,
                &mut logon_id,
                &mut token,
                &mut quotas,
                &mut sub,
            );
            if !profile.is_null() {
                LsaFreeReturnBuffer(profile);
            }
            if s == 0 {
                return Ok(Owned(token));
            }
            last = s;
        }
        Err(err(&format!("cannot log {user} on"), last))
    }
}

/// Loads `user`'s profile (their registry hive, for the node's settings);
/// unloaded with [`UnloadUserProfile`].
pub(super) fn load_profile(token: &Owned, user: &str) -> Result<HANDLE> {
    let name = user.rsplit('\\').next().unwrap_or(user);
    let mut name = widestring::U16CString::from_str(name)?.into_vec_with_nul();
    let mut info: PROFILEINFOW = unsafe { std::mem::zeroed() };
    info.dwSize = std::mem::size_of::<PROFILEINFOW>() as u32;
    info.dwFlags = 1; // PI_NOUI
    info.lpUserName = name.as_mut_ptr();
    if unsafe { LoadUserProfileW(token.0, &mut info) } == 0 {
        bail!("cannot load {user}'s profile ({})", unsafe {
            GetLastError()
        });
    }
    Ok(info.hProfile)
}
