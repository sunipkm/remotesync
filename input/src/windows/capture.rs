//! Taking the keyboard and mouse: low-level hooks on a thread of their own,
//! and the window that covers the screen meanwhile.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Result, anyhow};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, VIRTUAL_KEY, VK_LSHIFT, VK_NUMLOCK, VK_PAUSE, VK_RSHIFT, VK_SNAPSHOT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, LLMHF_INJECTED, LWA_ALPHA, MSG, MSLLHOOKSTRUCT,
    PostThreadMessageW, RegisterClassW, SW_SHOW, SW_SHOWNOACTIVATE, SetCursor, SetCursorPos,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowsHookExW, ShowWindow,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CHAR, WM_DEADCHAR,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP, XBUTTON1,
};

use super::monitors::virtual_screen;
use super::{EVDEV_NUMLOCK, EVDEV_PAUSE, EVDEV_SYSRQ, wide};
use crate::keys::KeySink;
use crate::{Button, Capture, Event, keymap};

/// What the hooks need: one capture at a time.
pub(super) struct HookState {
    pub(super) sink: Box<dyn FnMut(Event) + Send>,
    pub(super) centre: POINT,
    pub(super) keys_down: HashSet<u16>,
}

pub(super) static HOOK: Mutex<Option<HookState>> = Mutex::new(None);

/// Keyboard hook calls during a capture: all, and those it let through as
/// injected (logged when the capture ends: which side lost typing).
pub(super) static KEYS_SEEN: AtomicU32 = AtomicU32::new(0);
pub(super) static KEYS_INJECTED: AtomicU32 = AtomicU32::new(0);

/// The program owning the foreground window, and whether it's this one.
pub(super) fn foreground() -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let w = GetForegroundWindow();
        if w.is_null() {
            return "none".into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, &mut pid);
        let mut name = format!("pid {pid}");
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !h.is_null() {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(buf.get(..len as usize).unwrap_or_default());
                name = format!("{} ({name})", path.rsplit('\\').next().unwrap_or(&path));
            }
            CloseHandle(h);
        }
        if pid == std::process::id() {
            name.push_str(", this app");
        }
        name
    }
}

/// Installs the hooks and the cover window, then pumps messages (the hooks
/// run in this thread's message loop) until told to quit.
pub(super) fn capture_thread(centre: POINT, ready: std::sync::mpsc::Sender<Result<u32>>) {
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
        let keyboard_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0);
        if mouse_hook.is_null() || keyboard_hook.is_null() {
            unhook(mouse_hook, keyboard_hook);
            let _ = ready.send(Err(anyhow!("could not hook the keyboard and mouse")));
            return;
        }
        // With this app's own window in front, Windows doesn't run the
        // keyboard hook (its WebView's input path): the cover window takes
        // the keyboard instead, and reads the keys itself.
        let before = GetForegroundWindow();
        let ours = {
            let mut pid = 0u32;
            if !before.is_null() {
                GetWindowThreadProcessId(before, &mut pid);
            }
            pid == std::process::id()
        };
        let cover = cover_window(module, ours);
        if ours && !cover.is_null() {
            SetForegroundWindow(cover);
            SetFocus(cover);
        }
        SetCursorPos(centre.x, centre.y);
        SetCursor(std::ptr::null_mut());
        let _ = ready.send(Ok(GetCurrentThreadId()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        unhook(mouse_hook, keyboard_hook);
        if ours && !before.is_null() {
            SetForegroundWindow(before);
        }
        if !cover.is_null() {
            DestroyWindow(cover);
        }
    }
}

unsafe fn unhook(a: HHOOK, b: HHOOK) {
    unsafe {
        if !a.is_null() {
            UnhookWindowsHookEx(a);
        }
        if !b.is_null() {
            UnhookWindowsHookEx(b);
        }
    }
}

/// A topmost, all but transparent window over the whole desktop with no
/// cursor: the pointer, held under it, disappears. `focus`: it can take
/// the keyboard (else it never becomes the active window).
unsafe fn cover_window(module: *mut core::ffi::c_void, focus: bool) -> HWND {
    unsafe {
        let class = wide("RemoteSyncInputCover");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(cover_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc); // already registered the next time: fine
        let v = virtual_screen();
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_LAYERED
                | if focus { 0 } else { WS_EX_NOACTIVATE },
            class.as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            v.x,
            v.y,
            v.width,
            v.height,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        );
        if !hwnd.is_null() {
            SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
            ShowWindow(hwnd, if focus { SW_SHOW } else { SW_SHOWNOACTIVATE });
        }
        hwnd
    }
}

unsafe extern "system" fn cover_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            unsafe { SetCursor(std::ptr::null_mut()) };
            1
        }
        // With the keyboard (this app was in front): the keys the hook
        // didn't get.
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if let Some(st) = HOOK.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                let scan = ((l >> 16) & 0xFF) as u16;
                let extended = (l >> 24) & 1 != 0;
                let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                if let Some(e) =
                    key_event(&mut st.keys_down, w as VIRTUAL_KEY, scan, extended, down)
                {
                    (st.sink)(e);
                }
            }
            0 // not to the window manager (Alt+F4, the menu key)
        }
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => 0,
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// A key from the hook or the cover window, unless it is unknown or a
/// repeat (the other side repeats on its own).
fn key_event(
    keys_down: &mut HashSet<u16>,
    vk: VIRTUAL_KEY,
    scan: u16,
    extended: bool,
    down: bool,
) -> Option<Event> {
    let usage = match vk {
        VK_PAUSE => keymap::from_evdev(EVDEV_PAUSE),
        VK_NUMLOCK => keymap::from_evdev(EVDEV_NUMLOCK),
        VK_SNAPSHOT => keymap::from_evdev(EVDEV_SYSRQ),
        VK_LSHIFT => Some(0xE1),
        VK_RSHIFT => Some(0xE5),
        _ => keymap::from_pc_scan(scan, extended),
    };
    let usage = usage?;
    let repeat = down && !keys_down.insert(usage);
    if !down {
        keys_down.remove(&usage);
    }
    (!repeat).then_some(Event::Key { usage, down })
}

/// The key a low-level hook was called for.
fn hooked_key(k: &KBDLLHOOKSTRUCT, keys_down: &mut HashSet<u16>) -> Option<Event> {
    key_event(
        keys_down,
        k.vkCode as VIRTUAL_KEY,
        k.scanCode as u16,
        k.flags & LLKHF_EXTENDED != 0,
        k.flags & LLKHF_UP == 0,
    )
}

/// Where the keyboard goes while it alone is taken, and the keys held.
static KEYS: Mutex<Option<(KeySink, HashSet<u16>)>> = Mutex::new(None);

/// Takes the keyboard alone (see [`crate::take_keys`]): a low-level hook on
/// a thread of its own. The process must not read raw input in its own
/// window, for which Windows skips its hook.
pub(crate) fn take_keys(sink: KeySink) -> Result<Box<dyn Capture>> {
    {
        let mut keys = KEYS.lock().unwrap_or_else(|p| p.into_inner());
        if keys.is_some() {
            return Err(anyhow!("already taking the keyboard"));
        }
        *keys = Some((sink, HashSet::new()));
    }
    // Lets go of the keyboard also if the hook does not start.
    let mut taking = WindowsKeys(None);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("windows-keys".into())
        .spawn(move || {
            // SAFETY: the hook runs in this thread's message loop, and is
            // removed before the thread ends.
            unsafe {
                let module = GetModuleHandleW(std::ptr::null());
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keys_proc), module, 0);
                let started = (!hook.is_null()).then(|| GetCurrentThreadId());
                let _ = ready_tx.send(started);
                if started.is_none() {
                    return;
                }
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&msg);
                }
                UnhookWindowsHookEx(hook);
            }
        })?;
    let Ok(Some(id)) = ready_rx.recv_timeout(std::time::Duration::from_secs(2)) else {
        return Err(anyhow!("could not hook the keyboard"));
    };
    taking.0 = Some((id, thread));
    Ok(Box::new(taking))
}

struct WindowsKeys(Option<(u32, std::thread::JoinHandle<()>)>);

impl Capture for WindowsKeys {}

impl Drop for WindowsKeys {
    fn drop(&mut self) {
        if let Some((id, thread)) = self.0.take() {
            // SAFETY: only posts a message to the thread.
            unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
            let _ = thread.join();
        }
        *KEYS.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

unsafe extern "system" fn keys_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows gives a keyboard hook this structure.
        let k = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        let mut keys = KEYS.lock().unwrap_or_else(|p| p.into_inner());
        if k.flags & LLKHF_INJECTED == 0
            && let Some((sink, down)) = keys.as_mut()
        {
            let taking = hooked_key(k, down).is_none_or(sink);
            if taking {
                return 1;
            }
            // Given back: this key and what follows are the system's.
            *keys = None;
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, w, l) }
}

unsafe extern "system" fn mouse_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = unsafe { &*(l as *const MSLLHOOKSTRUCT) };
        if m.flags & LLMHF_INJECTED == 0
            && let Some(st) = HOOK.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        {
            let high = (m.mouseData >> 16) as u16;
            let e = match w as u32 {
                WM_MOUSEMOVE => {
                    let (dx, dy) = (m.pt.x - st.centre.x, m.pt.y - st.centre.y);
                    ((dx, dy) != (0, 0)).then_some(Event::Motion { dx, dy })
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP => Some(Event::Button {
                    button: Button::Left,
                    down: w as u32 == WM_LBUTTONDOWN,
                }),
                WM_RBUTTONDOWN | WM_RBUTTONUP => Some(Event::Button {
                    button: Button::Right,
                    down: w as u32 == WM_RBUTTONDOWN,
                }),
                WM_MBUTTONDOWN | WM_MBUTTONUP => Some(Event::Button {
                    button: Button::Middle,
                    down: w as u32 == WM_MBUTTONDOWN,
                }),
                WM_XBUTTONDOWN | WM_XBUTTONUP => Some(Event::Button {
                    button: if high == XBUTTON1 {
                        Button::Back
                    } else {
                        Button::Forward
                    },
                    down: w as u32 == WM_XBUTTONDOWN,
                }),
                WM_MOUSEWHEEL => Some(Event::Wheel {
                    dx: 0,
                    dy: high as i16 as i32,
                    trackpad: false,
                }),
                WM_MOUSEHWHEEL => Some(Event::Wheel {
                    dx: high as i16 as i32,
                    dy: 0,
                    trackpad: false,
                }),
                _ => None,
            };
            if let Some(e) = e {
                (st.sink)(e);
            }
            // Swallowed: the pointer stays put, and nothing here sees it.
            return 1;
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, w, l) }
}

unsafe extern "system" fn keyboard_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        KEYS_SEEN.fetch_add(1, Ordering::Relaxed);
        if k.flags & LLKHF_INJECTED != 0 {
            KEYS_INJECTED.fetch_add(1, Ordering::Relaxed);
        }
        if k.flags & LLKHF_INJECTED == 0
            && let Some(st) = HOOK.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        {
            if let Some(e) = hooked_key(k, &mut st.keys_down) {
                (st.sink)(e);
            }
            return 1;
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, w, l) }
}
