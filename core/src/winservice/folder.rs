//! The service's folders under `ProgramData`, where Windows lets every
//! user create files and folders: one that was there first is used only
//! if SYSTEM or an administrator made it, and always with the service's
//! permissions.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW, GetSecurityInfo,
    SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, MoveFileExW, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};

use super::security::{Owned, Sd, own_sid};
use super::{data_dir, host, users_dir};

/// The service's records: SYSTEM and administrators only, inherited by
/// everything in them.
const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// The service's folder ([`data_dir`]), with its permissions. For SYSTEM
/// or an administrator's process.
pub fn make_data_dir() -> Result<PathBuf> {
    let dir = data_dir();
    make_dir(&dir, DATA_SDDL)?;
    Ok(dir)
}

/// A folder in [`data_dir`], with the permissions `sddl` (`D:P…`).
pub fn make_data_subdir(name: &str, sddl: &str) -> Result<PathBuf> {
    let dir = make_data_dir()?.join(name);
    make_dir(&dir, sddl)?;
    Ok(dir)
}

/// `dir` and the service's folders above it, made with [`DATA_SDDL`].
pub(super) fn make_private_dir(dir: &Path) -> Result<()> {
    private_dir(dir, DATA_SDDL)
}

/// `dir` made with the permissions `sddl`, and the service's folders above
/// it with [`DATA_SDDL`].
pub(super) fn private_dir(dir: &Path, sddl: &str) -> Result<()> {
    for d in [data_dir(), users_dir()] {
        if d != dir {
            make_dir(&d, DATA_SDDL)?;
        }
    }
    make_dir(dir, sddl)
}

/// `dir` with the permissions `sddl`, owned by the administrators. One
/// made by another user, or a link, is moved aside with what is in it: its
/// owner may hold it open, and what it holds (a device's key) is theirs.
fn make_dir(dir: &Path, sddl: &str) -> Result<()> {
    let sd = Sd::new(&format!("O:BA{sddl}"))?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let w = widestring::U16CString::from_os_str(dir.as_os_str())?;
    // Again after one is moved aside: another may take its place.
    for _ in 0..5 {
        // SAFETY: the path ends in a NUL; `sa` and `sd` outlive the call.
        if unsafe { CreateDirectoryW(w.as_ptr(), &sa) } != 0 {
            return Ok(());
        }
        let error = unsafe { GetLastError() };
        if error != ERROR_ALREADY_EXISTS {
            bail!("{} cannot be created ({error})", dir.display());
        }
        let Some(found) = Found::open(dir) else {
            set_aside(dir)?;
            continue;
        };
        if !found.is_folder() || !trusted(&found.owner) {
            drop(found);
            set_aside(dir)?;
            continue;
        }
        if found.owner != ADMINISTRATORS && found.owner != SYSTEM || !same_dacl(&found.dacl, sddl) {
            found.secure(&sd, dir)?;
            // Made there while others could.
            for entry in std::fs::read_dir(dir)?.flatten() {
                let path = entry.path();
                if !Found::open(&path).is_some_and(|f| !f.is_link() && trusted(&f.owner)) {
                    set_aside(&path)?;
                }
            }
        }
        return Ok(());
    }
    bail!(
        "{} cannot be created: another program creates it again",
        dir.display()
    )
}

/// Whether what `sid` made is the service's: SYSTEM, the administrators,
/// this process's own user (an administrator), and a host device's node.
fn trusted(sid: &str) -> bool {
    [SYSTEM, ADMINISTRATORS, host::SID].contains(&sid) || own_sid().is_ok_and(|me| me == sid)
}

/// Whether the DACL `have`, as Windows writes it, is `want`: protected
/// from inheritance, with the same entries.
fn same_dacl(have: &str, want: &str) -> bool {
    fn parts(s: &str) -> Option<(bool, Vec<&str>)> {
        let (flags, entries) = s.strip_prefix("D:")?.split_once('(')?;
        let mut entries: Vec<&str> = entries.split('(').collect();
        entries.sort_unstable();
        Some((flags.contains('P'), entries))
    }
    parts(have).is_some_and(|h| h.0 && Some(h) == parts(want))
}

/// Renames `path` (a link itself, not what it leads to).
fn set_aside(path: &Path) -> Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut to = path.as_os_str().to_os_string();
    to.push(format!(".untrusted-{stamp}"));
    let from = widestring::U16CString::from_os_str(path.as_os_str())?;
    let wide = widestring::U16CString::from_os_str(&to)?;
    // SAFETY: both paths end in a NUL.
    if unsafe { MoveFileExW(from.as_ptr(), wide.as_ptr(), 0) } == 0 {
        bail!(
            "{} was created by another user and cannot be moved ({})",
            path.display(),
            unsafe { GetLastError() }
        );
    }
    log::warn!(
        "{} was created by another user; it was moved to {}",
        path.display(),
        Path::new(&to).display()
    );
    Ok(())
}

/// A file or folder that was there, open.
struct Found {
    handle: Owned,
    attributes: u32,
    owner: String,
    dacl: String,
}

impl Found {
    /// None: it cannot be opened (its owner shut administrators out).
    fn open(path: &Path) -> Option<Found> {
        let w = widestring::U16CString::from_os_str(path.as_os_str()).ok()?;
        // SAFETY: the path ends in a NUL; the handle is closed when dropped.
        let handle = unsafe {
            CreateFileW(
                w.as_ptr(),
                READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let handle = Owned(handle);
        // SAFETY: out-pointers to locals; the strings and the descriptor
        // are freed once, after they are copied.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(handle.0, &mut info) == 0 {
                return None;
            }
            let mut owner: PSID = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if GetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            ) != 0
            {
                return None;
            }
            let sd = Sd(sd);
            let mut s: *mut u16 = std::ptr::null_mut();
            if owner.is_null() || ConvertSidToStringSidW(owner, &mut s) == 0 {
                return None;
            }
            let owner = take_string(s);
            let mut s: *mut u16 = std::ptr::null_mut();
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd.0,
                1,
                DACL_SECURITY_INFORMATION,
                &mut s,
                std::ptr::null_mut(),
            ) == 0
            {
                return None;
            }
            Some(Found {
                attributes: info.dwFileAttributes,
                owner,
                dacl: take_string(s),
                handle,
            })
        }
    }

    fn is_link(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    fn is_folder(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 && !self.is_link()
    }

    /// Gives it the owner and permissions of `sd`; what is in it inherits
    /// them.
    fn secure(&self, sd: &Sd, path: &Path) -> Result<()> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let (mut defaulted, mut present) = (0, 0);
        // SAFETY: the owner and DACL point into `sd`, which outlives them.
        let error = unsafe {
            if GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted) == 0
                || GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) == 0
                || present == 0
                || dacl.is_null()
            {
                bail!("a security descriptor has no owner or permissions");
            }
            SetSecurityInfo(
                self.handle.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if error != 0 {
            bail!(
                "the permissions of {} cannot be changed ({error})",
                path.display()
            );
        }
        Ok(())
    }
}

/// Copies and frees a string that Windows allocated.
///
/// # Safety
/// `s` ends in a NUL and was allocated with `LocalAlloc`.
unsafe fn take_string(s: *mut u16) -> String {
    let v = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
    unsafe { LocalFree(s.cast()) };
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icacls(args: &[&str]) {
        let out = std::process::Command::new("icacls.exe")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    fn assert_secured(dir: &Path) {
        let f = Found::open(dir).unwrap();
        assert!(f.is_folder());
        assert_eq!(f.owner, ADMINISTRATORS);
        assert!(same_dacl(&f.dacl, DATA_SDDL), "{}", f.dacl);
    }

    #[test]
    fn permissions_are_compared_in_any_order() {
        assert!(same_dacl(
            "D:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
            DATA_SDDL
        ));
        assert!(!same_dacl(
            "D:AI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            DATA_SDDL
        ));
        assert!(!same_dacl(
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;FA;;;BU)",
            DATA_SDDL
        ));
        assert!(!same_dacl("D:NO_ACCESS_CONTROL", DATA_SDDL));
    }

    /// Needs an administrator, as the service's installation does.
    #[test]
    fn a_folder_that_was_there_is_secured_or_moved_aside() {
        if !crate::signin::elevated() {
            eprintln!("skipped: not an administrator");
            return;
        }
        let base = std::env::temp_dir().join(format!("remotesync-folder-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let users = "*S-1-5-32-545";

        // Made anew.
        let new = base.join("new");
        make_dir(&new, DATA_SDDL).unwrap();
        assert_secured(&new);
        make_dir(&new, DATA_SDDL).unwrap();
        assert_eq!(names(&base), ["new"]);

        // An administrator's, open to everyone: kept, with its files;
        // others' files go aside.
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::write(open.join("ours"), "1").unwrap();
        std::fs::write(open.join("theirs"), "2").unwrap();
        let o = open.to_str().unwrap();
        icacls(&[o, "/grant", &format!("{users}:(OI)(CI)F")]);
        icacls(&[open.join("theirs").to_str().unwrap(), "/setowner", users]);
        make_dir(&open, DATA_SDDL).unwrap();
        assert_secured(&open);
        let inside = names(&open);
        assert_eq!(inside.len(), 2, "{inside:?}");
        assert_eq!(inside[0], "ours");
        assert!(inside[1].starts_with("theirs.untrusted-"), "{inside:?}");
        let ours = Found::open(&open.join("ours")).unwrap();
        assert!(!ours.dacl.contains("BU"), "{}", ours.dacl);

        // Another user's: moved aside with what is in it.
        let planted = base.join("planted");
        std::fs::create_dir(&planted).unwrap();
        std::fs::write(planted.join("identity.key"), "theirs").unwrap();
        icacls(&[planted.to_str().unwrap(), "/setowner", users]);
        make_dir(&planted, DATA_SDDL).unwrap();
        assert_secured(&planted);
        assert!(names(&planted).is_empty());

        // A link to elsewhere: moved aside, what it leads to untouched.
        let target = base.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("kept"), "").unwrap();
        let link = base.join("link");
        let made = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .args([&link, &target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        make_dir(&link, DATA_SDDL).unwrap();
        assert_secured(&link);
        assert!(names(&link).is_empty());
        assert_eq!(names(&target), ["kept"]);

        let aside = names(&base)
            .iter()
            .filter(|n| n.contains(".untrusted-"))
            .count();
        assert_eq!(aside, 2);
        // The junction first, so that nothing follows it.
        for n in names(&base) {
            if n.starts_with("link.untrusted-") {
                std::fs::remove_dir(base.join(n)).unwrap();
            }
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
