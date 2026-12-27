//! Whether both Shift keys are held now: the sharer takes control back.

#[cfg(windows)]
pub fn both_shifts() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LSHIFT, VK_RSHIFT};
    // SAFETY: plain queries of two keys' state.
    unsafe {
        GetAsyncKeyState(i32::from(VK_LSHIFT.0)) < 0 && GetAsyncKeyState(i32::from(VK_RSHIFT.0)) < 0
    }
}

#[cfg(target_os = "macos")]
pub fn both_shifts() -> bool {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};
    // kVK_Shift and kVK_RightShift.
    let down = |key| CGEventSource::key_state(CGEventSourceStateID::CombinedSessionState, key);
    down(0x38) && down(0x3C)
}

/// On X11; Wayland lets no program read the keyboard (the button
/// remains there).
#[cfg(target_os = "linux")]
pub fn both_shifts() -> bool {
    use std::sync::OnceLock;
    use x11rb::protocol::xproto::ConnectionExt;
    use x11rb::rust_connection::RustConnection;
    static X: OnceLock<Option<RustConnection>> = OnceLock::new();
    let conn = X.get_or_init(|| {
        let wayland = std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
        if wayland || std::env::var_os("DISPLAY").is_none() {
            return None;
        }
        x11rb::connect(None).ok().map(|(c, _)| c)
    });
    let Some(conn) = conn.as_ref() else {
        return false;
    };
    let Ok(keys) = conn
        .query_keymap()
        .map_err(drop)
        .and_then(|c| c.reply().map_err(drop))
    else {
        return false;
    };
    // Shift_L and Shift_R's keycodes (evdev's, plus 8).
    let down = |code: usize| {
        keys.keys
            .get(code / 8)
            .is_some_and(|b| (b >> (code % 8)) & 1 == 1)
    };
    down(50) && down(62)
}
