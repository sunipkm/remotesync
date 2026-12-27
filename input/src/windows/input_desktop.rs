//! The desktop input goes to (the user's, or the lock screen's), and locking
//! the session.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};

/// Set in the console agent: see [`follow_input_desktop`].
static FOLLOW: AtomicBool = AtomicBool::new(false);

pub fn follow_input_desktop() {
    FOLLOW.store(true, Ordering::Relaxed);
}

/// Moves the calling thread onto the desktop that has the input now (see
/// [`follow_input_desktop`]): for the console agent's screen capture,
/// which duplicates whichever desktop is shown. Does nothing unless
/// following was asked for.
pub fn attach_to_input_desktop() {
    on_input_desktop();
}

/// In the console agent: moves this thread onto the desktop that has the
/// input now (the default one, or the secure desktop of a UAC prompt or the
/// lock screen), so SendInput and the pointer reach it. The threads doing
/// this own no windows (the capture thread, which does, stays on its own).
pub(super) fn on_input_desktop() {
    use std::cell::Cell;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, HDESK, OpenInputDesktop, SetThreadDesktop,
    };
    thread_local! {
        static ON: Cell<HDESK> = const { Cell::new(std::ptr::null_mut()) };
    }
    if !FOLLOW.load(Ordering::Relaxed) {
        return;
    }
    // GENERIC_ALL: reading the pointer, and SendInput (journal playback).
    let desk = unsafe { OpenInputDesktop(0, 0, 0x1000_0000) };
    if desk.is_null() {
        attach_failed("opening the input desktop");
        return;
    }
    if unsafe { SetThreadDesktop(desk) } == 0 {
        attach_failed("moving a thread to the input desktop");
        unsafe { CloseDesktop(desk) };
        return;
    }
    let old = ON.with(|c| c.replace(desk));
    if !old.is_null() {
        unsafe { CloseDesktop(old) };
    }
}

/// Logs why a thread stays on the desktop it was on: once for each error in
/// a row, as every input event tries again.
fn attach_failed(what: &str) {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let e = std::io::Error::last_os_error();
    let code = e.raw_os_error().unwrap_or(0).cast_unsigned();
    if LAST.swap(code, Ordering::Relaxed) != code {
        log::warn!("windows: {what}: {e}");
    }
}

/// Locks this session, as Windows+L does. The call only asks for it: Windows
/// is then watched until it says that the session is locked.
pub fn lock_screen() -> Result<()> {
    if unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() } == 0 {
        // Already locked, perhaps.
        if session_locked() != Some(true) {
            bail!("LockWorkStation: {}", std::io::Error::last_os_error());
        }
        return Ok(());
    }
    for _ in 0..20 {
        match session_locked() {
            Some(true) => return Ok(()),
            Some(false) => std::thread::sleep(Duration::from_millis(250)),
            None => bail!("asked Windows to lock, but its state cannot be read"),
        }
    }
    bail!("asked Windows to lock, but it did not")
}

/// Whether this process's session is locked, as Windows says.
fn session_locked() -> Option<bool> {
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
        WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    let mut info: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: Windows allocates the answer, read only if it is as large as
    // the structure, and freed after.
    unsafe {
        if WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut info,
            &mut len,
        ) == 0
            || info.is_null()
        {
            return None;
        }
        let flags = (len as usize >= std::mem::size_of::<WTSINFOEXW>()).then(|| {
            std::ptr::read_unaligned(info.cast::<WTSINFOEXW>())
                .Data
                .WTSInfoExLevel1
                .SessionFlags
        });
        WTSFreeMemory(info.cast());
        match flags?.cast_unsigned() {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        }
    }
}

/// The name of the desktop that has the input now ("Default", or "Winlogon"
/// for the sign-in and UAC prompts). None unless following was asked for
/// (see [`follow_input_desktop`]), or while Windows switches.
pub fn input_desktop_name() -> Option<String> {
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };
    if !FOLLOW.load(Ordering::Relaxed) {
        return None;
    }
    // DESKTOP_READOBJECTS.
    let desk = unsafe { OpenInputDesktop(0, 0, 0x0001) };
    if desk.is_null() {
        return None;
    }
    let mut name = [0u16; 64];
    // SAFETY: the buffer's own size in bytes; the handle is closed after.
    let done = unsafe {
        let done = GetUserObjectInformationW(
            desk,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            std::mem::size_of_val(&name) as u32,
            std::ptr::null_mut(),
        );
        CloseDesktop(desk);
        done
    };
    (done != 0).then(|| String::from_utf16_lossy(name.split(|&c| c == 0).next().unwrap_or(&[])))
}
