//! A host device's notification on Windows that a remote desktop session
//! started or ended. The console agent, which hosts the session, runs as
//! SYSTEM, and Windows shows notifications of the logged-in user's programs
//! only: it starts this program as that user ([`announce`]), which shows
//! the notification ([`show_notification`]). The login screen shows none.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, IDI_APPLICATION, LoadIconW,
    MSG, PM_REMOVE, PeekMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{PCWSTR, w};

/// This program, showing a notification: its text follows, in hex.
pub const NOTIFY_COMMAND: [&str; 2] = ["login-screen", "notify"];
/// How long the notification's icon stays: Windows takes a notification
/// away with its icon.
const SHOWN: Duration = Duration::from_secs(10);

/// Tells the user at the computer that `peer` started a session
/// (`Some(controls)`) or ended it (`None`).
pub fn announce(peer: &str, controls: Option<bool>) {
    let body = super::announcement(peer, controls);
    // In hex: a device's name is not to be read as part of a command line.
    let text: String = body.bytes().map(|b| format!("{b:02x}")).collect();
    let [login, notify] = NOTIFY_COMMAND;
    match remotesync_core::winservice::host::run_as_session_user(&[login, notify, &text]) {
        Ok(()) => log::info!("desktop: told the user at the computer: {body}"),
        Err(e) => log::info!("desktop: no notification ({e:#}): {body}"),
    }
}

fn from_hex(text: &str) -> Option<String> {
    let digits: Vec<u8> = text
        .chars()
        .map(|c| c.to_digit(16).and_then(|d| u8::try_from(d).ok()))
        .collect::<Option<_>>()?;
    let (pairs, rest) = digits.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    String::from_utf8(pairs.iter().map(|[h, l]| h << 4 | l).collect()).ok()
}

/// [`NOTIFY_COMMAND`]: the exit code.
pub fn show_notification(args: &[String]) -> i32 {
    let Some(body) = args.first().and_then(|t| from_hex(t)) else {
        return 2;
    };
    match show("Remote Desktop", &body) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("remotesync: the notification was not shown: {e:#}");
            1
        }
    }
}

/// `text` in a field of fixed size, cut to leave its closing NUL.
fn put<const N: usize>(field: &mut [u16; N], text: &str) {
    let units = text.encode_utf16().take(N.saturating_sub(1));
    for (to, from) in field.iter_mut().zip(units) {
        *to = from;
    }
}

fn show(title: &str, body: &str) -> Result<()> {
    // SAFETY: the window and its icon live to the end of this function, on
    // this thread; the structure outlives each call that reads it.
    unsafe {
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("RemoteSync"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )?;
        // The program's icon (host/build.rs), else Windows' own.
        let module = GetModuleHandleW(None)?;
        let icon = LoadIconW(
            Some(HINSTANCE::from(module)),
            PCWSTR(std::ptr::without_provenance(1)),
        )
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))?;
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: 1,
            uFlags: NIF_ICON | NIF_TIP | NIF_INFO,
            hIcon: icon,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        put(&mut data.szTip, "RemoteSync");
        put(&mut data.szInfoTitle, title);
        put(&mut data.szInfo, body);
        Shell_NotifyIconW(NIM_ADD, &data)
            .ok()
            .context("the taskbar does not answer")?;
        let until = Instant::now() + SHOWN;
        while Instant::now() < until {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        let _ = DestroyWindow(window);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_survives_the_command_line() {
        let body = "Ann's \"MacBook\" & Söhne is viewing this screen.";
        let hex: String = body.bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(from_hex(&hex).as_deref(), Some(body));
        assert_eq!(from_hex("4"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn a_long_text_leaves_the_closing_nul() {
        let mut field = [0u16; 4];
        put(&mut field, "RemoteSync");
        assert_eq!(field, [82, 101, 109, 0]);
    }
}
