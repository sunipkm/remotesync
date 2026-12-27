//! The computer's screen: whose session is on it.

use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_NO_TOKEN, GetLastError, HANDLE};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};

use super::NO_SESSION;
use super::security::{Owned, token_user};

/// The computer's screen: the console session, and its user (SID), or
/// nobody at the sign-in screen.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Screen {
    pub(super) session: u32,
    pub(super) user: Option<String>,
}

/// What is on the computer's screen. `None` between two sessions, and when
/// Windows doesn't say whose it is: never taken for the sign-in screen.
pub(super) fn screen() -> Option<Screen> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == NO_SESSION {
        return None;
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        let nobody = unsafe { GetLastError() } == ERROR_NO_TOKEN;
        return nobody.then_some(Screen {
            session,
            user: None,
        });
    }
    let token = Owned(token);
    let user = Some(token_user(token.0).ok()?);
    Some(Screen { session, user })
}

/// [`screen`], waiting a few seconds for the next session where one just
/// ended: a refusal would close the viewer's window.
pub(super) fn settled_screen() -> Option<Screen> {
    for _ in 0..20 {
        if let Some(s) = screen() {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// The console session and its user (SID), if someone's logged in there.
pub(super) fn console() -> Option<(u32, String)> {
    screen().and_then(|s| Some((s.session, s.user?)))
}

/// Whether the sign-in screen, with nobody signed in, is on the computer's
/// screen (for the console agent: only SYSTEM is told).
pub fn at_sign_in_screen() -> bool {
    screen().is_some_and(|s| s.user.is_none())
}
