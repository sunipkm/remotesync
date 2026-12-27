//! The login session: locking its screen, and Secure Input.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use core_foundation_sys::dictionary::CFDictionaryRef;

/// Locks the screen. macOS has no public call for it: this is the login
/// framework's, which the Apple menu's Lock Screen uses (looked up when
/// needed, so that a macOS without it only fails here).
pub fn lock_screen() -> Result<()> {
    unsafe extern "C" {
        fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut c_void;
        fn dlsym(library: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }
    const RTLD_LAZY: i32 = 1;
    let locked = || {
        // SAFETY: a dictionary this owns (+1), or null outside a graphical
        // session.
        let session = unsafe {
            let d = CGSessionCopyCurrentDictionary();
            if d.is_null() {
                return false;
            }
            CFDictionary::<CFString, core_foundation::base::CFType>::wrap_under_create_rule(d)
        };
        session
            .find(CFString::from_static_string("CGSSessionScreenIsLocked"))
            .and_then(|v| v.downcast::<CFBoolean>())
            .is_some_and(bool::from)
    };
    // SAFETY: a system library that stays loaded; the function takes nothing
    // and returns a status.
    let status = unsafe {
        let library = dlopen(
            c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login".as_ptr(),
            RTLD_LAZY,
        );
        if library.is_null() {
            bail!("the login framework of macOS is missing");
        }
        let lock = dlsym(library, c"SACLockScreenImmediate".as_ptr());
        if lock.is_null() {
            bail!("this version of macOS does not support locking the screen");
        }
        let lock: unsafe extern "C" fn() -> i32 = std::mem::transmute(lock);
        lock()
    };
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if locked() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("macOS did not lock the screen (status {status})")
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// macOS drops typed keys from other programs while Secure Input is on (a
/// password field, Terminal's Secure Keyboard Entry, a password manager,
/// or an app that left it on): logs it, and who holds it, once each time
/// it's found on.
pub(super) fn note_secure_input() {
    use std::sync::atomic::AtomicBool;
    static ON: AtomicBool = AtomicBool::new(false);
    let on = unsafe { IsSecureEventInputEnabled() } != 0;
    if ON.swap(on, Ordering::Relaxed) == on || !on {
        return;
    }
    // Who: the session's kCGSSessionSecureInputPID, by name.
    let _ = std::thread::Builder::new()
        .name("secure-input".into())
        .spawn(|| {
            let holder = std::process::Command::new("/usr/sbin/ioreg")
                .args(["-l", "-w", "0", "-d", "4", "-c", "IOConsoleUsers"])
                .output()
                .ok()
                .and_then(|o| {
                    let text = String::from_utf8_lossy(&o.stdout).into_owned();
                    let at = text.find("kCGSSessionSecureInputPID\"=")?;
                    let rest = &text[at + "kCGSSessionSecureInputPID\"=".len()..];
                    let pid: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    let name = std::process::Command::new("/bin/ps")
                        .args(["-o", "comm=", "-p", &pid])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    Some(format!("{name} (pid {pid})"))
                })
                .unwrap_or_else(|| "an unknown app".into());
            log::warn!(
                "keyboard and mouse: macOS Secure Input is on, held by {holder}: keys typed from other computers are dropped until it is off"
            );
        });
}
