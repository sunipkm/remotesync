//! Windows: SendInput injects (keys as scan codes, so the layout here
//! applies); capturing installs low-level keyboard and mouse hooks that
//! swallow local input and measure motion against a pointer held still in
//! the middle of a monitor, under an invisible full-desktop window that
//! hides it.
//!
//! Windows doesn't let a program inject into one running as administrator
//! (unless it is one too), or onto the lock screen.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RegGetValueW};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    SendInput, SetFocus, VIRTUAL_KEY, VK_LSHIFT, VK_NUMLOCK, VK_PAUSE, VK_RSHIFT, VK_SNAPSHOT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, EDD_GET_DEVICE_INTERFACE_NAME, GetCursorInfo, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, HC_ACTION, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, LLMHF_INJECTED, LWA_ALPHA, MSG,
    MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED, SW_SHOW,
    SW_SHOWNOACTIVATE, SetCursor, SetCursorPos, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowsHookExW, ShowWindow, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, XBUTTON1, XBUTTON2,
};

use crate::{Access, Bounds, Button, Capture, Desktop, Event, Measured, confine, keymap};

// evdev codes of keys handled by virtual key (their scan codes are odd).
const EVDEV_NUMLOCK: u16 = 69;
const EVDEV_PAUSE: u16 = 119;
const EVDEV_SYSRQ: u16 = 99;

pub struct WindowsDesktop {
    held: Mutex<Held>,
    /// Windows doesn't repeat injected keys: this does.
    repeat: crate::repeat::Repeater,
}

#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<Button>,
}

impl WindowsDesktop {
    pub fn open() -> Result<WindowsDesktop> {
        // Physical pixels on every monitor (fails harmlessly if the app's
        // manifest already said so).
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        // The user's key repeat settings: delay 0 to 3 (250 ms to 1 s),
        // speed 0 to 31 (about 2.5 to 30 a second).
        let setting = |what: u32, default: u32| {
            let mut v: u32 = default;
            let ok = unsafe { SystemParametersInfoW(what, 0, (&mut v as *mut u32).cast(), 0) };
            if ok == 0 { default } else { v }
        };
        let delay =
            Duration::from_millis(250 * (setting(SPI_GETKEYBOARDDELAY, 1).min(3) as u64 + 1));
        let rate = 2.5 + setting(SPI_GETKEYBOARDSPEED, 31).min(31) as f64 * 27.5 / 31.0;
        let every = Duration::from_secs_f64(1.0 / rate);
        let repeat = crate::repeat::Repeater::new(delay, every, |usage| {
            if let Some(input) = key_input(usage, true) {
                let _ = send(&[input]);
            }
        });
        Ok(WindowsDesktop {
            held: Mutex::new(Held::default()),
            repeat,
        })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    on_input_desktop();
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if n as usize != inputs.len() {
        bail!(
            "Windows rejected the input (the lock screen, or a program running as administrator, may be in front)"
        );
    }
    Ok(())
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The pointer's state (`CURSOR_SHOWING`, `CURSOR_SUPPRESSED`).
fn cursor_flags() -> Option<u32> {
    let mut info: CURSORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
    (unsafe { GetCursorInfo(&mut info) } != 0).then_some(info.flags)
}

/// Windows hides ("suppresses") the pointer after some changes, coming back
/// from the lock screen among them, until mouse input arrives; moving it
/// with SetCursorPos isn't that. When it's hidden: a mouse move to where it
/// is, and if that's not enough, a pixel there and back.
fn show_pointer() {
    static SAID: AtomicBool = AtomicBool::new(false);
    let Some(flags) = cursor_flags() else { return };
    if flags & CURSOR_SHOWING != 0 {
        SAID.store(false, Ordering::Relaxed);
        return;
    }
    if let Ok((x, y)) = cursor() {
        let vs = virtual_screen();
        let nx = ((x - vs.x) as i64 * 65535 / (vs.width - 1).max(1) as i64) as i32;
        let ny = ((y - vs.y) as i64 * 65535 / (vs.height - 1).max(1) as i64) as i32;
        let _ = send(&[mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            nx,
            ny,
            0,
        )]);
    }
    let after = cursor_flags().unwrap_or(0);
    if after & CURSOR_SHOWING == 0 {
        let _ = send(&[
            mouse(MOUSEEVENTF_MOVE, 1, 0, 0),
            mouse(MOUSEEVENTF_MOVE, -1, 0, 0),
        ]);
    }
    if !SAID.swap(true, Ordering::Relaxed) {
        log::info!(
            "windows: the pointer was hidden (flags {flags:#x}); after a move {after:#x}, now {:#x}",
            cursor_flags().unwrap_or(0)
        );
    }
}

fn key(vk: VIRTUAL_KEY, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn virtual_screen() -> Bounds {
    unsafe {
        Bounds {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        }
    }
}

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
fn on_input_desktop() {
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

fn cursor() -> Result<(i32, i32)> {
    on_input_desktop();
    let mut p = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        bail!("no pointer (the lock screen may be shown)");
    }
    Ok((p.x, p.y))
}

unsafe extern "system" fn monitor(m: HMONITOR, _: HDC, r: *mut RECT, data: LPARAM) -> i32 {
    let list = unsafe { &mut *(data as *mut Vec<(HMONITOR, Bounds)>) };
    let r = unsafe { &*r };
    let bounds = Bounds {
        x: r.left,
        y: r.top,
        width: r.right - r.left,
        height: r.bottom - r.top,
    };
    list.push((m, bounds));
    1
}

/// The monitors, in physical pixels.
fn monitors() -> Vec<(HMONITOR, Bounds)> {
    let mut list: Vec<(HMONITOR, Bounds)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(monitor),
            &mut list as *mut Vec<(HMONITOR, Bounds)> as LPARAM,
        )
    };
    list
}

/// The scaling chosen for a monitor: 1.5 at 150%.
fn scale(m: HMONITOR) -> f64 {
    let (mut x, mut y) = (0u32, 0u32);
    let r = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    if r == 0 && x > 0 {
        f64::from(x) / 96.0
    } else {
        1.0
    }
}

/// A monitor's size in millimetres, from the EDID Windows keeps for it.
fn size_mm(m: HMONITOR) -> Option<(u32, u32)> {
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let info_ptr = (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>();
    if unsafe { GetMonitorInfoW(m, info_ptr) } == 0 {
        return None;
    }
    let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
    device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
    let name = info.szDevice.as_ptr();
    if unsafe { EnumDisplayDevicesW(name, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME) } == 0 {
        return None;
    }
    let id = String::from_utf16_lossy(
        device
            .DeviceID
            .split(|c| *c == 0)
            .next()
            .unwrap_or_default(),
    );
    let key = wide(&crate::edid::registry_key(&id)?);
    let value = wide("EDID");
    let mut edid = vec![0u8; 1024];
    let mut len = edid.len() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            edid.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (r == 0).then(|| crate::edid::size_mm(edid.get(..len as usize)?))?
}

fn button_flags(b: Button, down: bool) -> (MOUSE_EVENT_FLAGS, i32) {
    match (b, down) {
        (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (Button::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
        (Button::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
        (Button::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
        (Button::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
    }
}

/// The input for a key (HID usage) going down or up.
fn key_input(usage: u16, down: bool) -> Option<INPUT> {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    match keymap::to_evdev(usage)? {
        EVDEV_PAUSE => return Some(key(VK_PAUSE, 0, up)),
        EVDEV_NUMLOCK => return Some(key(VK_NUMLOCK, 0, up)),
        _ => {}
    }
    let (scan, extended) = keymap::to_pc_scan(usage)?;
    let ext = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
    Some(key(0, scan, KEYEVENTF_SCANCODE | ext | up))
}

impl Desktop for WindowsDesktop {
    fn bounds(&self) -> Result<Bounds> {
        Ok(virtual_screen())
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        let list: Vec<Bounds> = monitors().into_iter().map(|(_, b)| b).collect();
        if list.is_empty() {
            return Ok(vec![virtual_screen()]);
        }
        Ok(list)
    }

    fn measured(&self) -> Result<Vec<Measured>> {
        let list = monitors();
        if list.is_empty() {
            return Ok(vec![Measured::unknown(virtual_screen())]);
        }
        Ok(list
            .into_iter()
            .map(|(m, bounds)| Measured {
                bounds,
                mm: size_mm(m),
                scale: scale(m),
            })
            .collect())
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        cursor()
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        on_input_desktop();
        if unsafe { SetCursorPos(x, y) } == 0 {
            bail!("could not move the pointer");
        }
        show_pointer();
        Ok(())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        match *event {
            Event::Motion { dx, dy } => {
                let here = cursor()?;
                let to = confine(&self.displays()?, here, (here.0 + dx, here.1 + dy));
                // SetCursorPos: exact and done when it returns (SendInput's
                // absolute moves are queued and rounded, so the pointer
                // read back a moment later looked moved by a hand, and
                // took input back).
                if unsafe { SetCursorPos(to.0, to.1) } == 0 {
                    bail!("could not move the pointer");
                }
                show_pointer();
                return Ok(to);
            }
            Event::Button { button, down } => {
                {
                    let mut held = self.held();
                    if down {
                        held.buttons.insert(button);
                    } else {
                        held.buttons.remove(&button);
                    }
                }
                let (flags, data) = button_flags(button, down);
                send(&[mouse(flags, 0, 0, data)])?;
            }
            Event::Wheel { dx, dy, .. } => {
                // Windows' wheel: 120 a notch, positive away from the user
                // and to the right, as here.
                if dy != 0 {
                    send(&[mouse(MOUSEEVENTF_WHEEL, 0, 0, dy)])?;
                }
                if dx != 0 {
                    send(&[mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx)])?;
                }
            }
            Event::Key { usage, down } => {
                if let Some(input) = key_input(usage, down) {
                    {
                        let mut held = self.held();
                        if down {
                            held.keys.insert(usage);
                        } else {
                            held.keys.remove(&usage);
                        }
                    }
                    send(&[input])?;
                    if !keymap::is_modifier(usage) {
                        if down {
                            self.repeat.press(usage);
                        } else {
                            self.repeat.release(usage);
                        }
                    }
                }
            }
        }
        cursor()
    }

    fn release_all(&self) {
        self.repeat.stop();
        let held = std::mem::take(&mut *self.held());
        for usage in held.keys {
            if let Some(input) = key_input(usage, false) {
                let _ = send(&[input]);
            }
        }
        for b in held.buttons {
            let (flags, data) = button_flags(b, false);
            let _ = send(&[mouse(flags, 0, 0, data)]);
        }
    }

    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        let here = cursor()?;
        let displays = self.displays()?;
        let on = displays
            .iter()
            .find(|d| d.contains(here.0, here.1))
            .or(displays.first())
            .copied()
            .ok_or_else(|| anyhow!("no monitors"))?;
        let centre = POINT {
            x: on.x + on.width / 2,
            y: on.y + on.height / 2,
        };
        {
            let mut hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
            if hook.is_some() {
                bail!("already taking the keyboard and mouse");
            }
            *hook = Some(HookState {
                sink,
                centre,
                keys_down: HashSet::new(),
            });
        }
        KEYS_SEEN.store(0, Ordering::Relaxed);
        KEYS_INJECTED.store(0, Ordering::Relaxed);
        log::info!("windows capture: foreground {}", foreground());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("windows-capture".into())
            .spawn(move || capture_thread(centre, ready_tx))?;
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(thread_id)) => Ok(Box::new(WindowsCapture {
                thread_id,
                thread: Some(thread),
            })),
            other => {
                *HOOK.lock().unwrap_or_else(|p| p.into_inner()) = None;
                match other {
                    Ok(Err(e)) => Err(e),
                    _ => bail!("could not take the keyboard and mouse"),
                }
            }
        }
    }

    fn access(&self) -> Access {
        Access {
            inject: true,
            capture: true,
        }
    }

    fn request_access(&self) {}
}

/// What the hooks need: one capture at a time.
struct HookState {
    sink: Box<dyn FnMut(Event) + Send>,
    centre: POINT,
    keys_down: HashSet<u16>,
}

static HOOK: Mutex<Option<HookState>> = Mutex::new(None);

/// Keyboard hook calls during a capture: all, and those it let through as
/// injected (logged when the capture ends: which side lost typing).
static KEYS_SEEN: AtomicU32 = AtomicU32::new(0);
static KEYS_INJECTED: AtomicU32 = AtomicU32::new(0);

/// The program owning the foreground window, and whether it's this one.
fn foreground() -> String {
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
                let path = String::from_utf16_lossy(&buf[..len as usize]);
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

struct WindowsCapture {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Capture for WindowsCapture {}

impl Drop for WindowsCapture {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *HOOK.lock().unwrap_or_else(|p| p.into_inner()) = None;
        log::info!(
            "windows capture: keyboard hook saw {} key events ({} injected, let through)",
            KEYS_SEEN.load(Ordering::Relaxed),
            KEYS_INJECTED.load(Ordering::Relaxed)
        );
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Installs the hooks and the cover window, then pumps messages (the hooks
/// run in this thread's message loop) until told to quit.
fn capture_thread(centre: POINT, ready: std::sync::mpsc::Sender<Result<u32>>) {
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
                captured_key(st, w as VIRTUAL_KEY, scan, extended, down);
            }
            0 // not to the window manager (Alt+F4, the menu key)
        }
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => 0,
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// A key from the hook or the cover window, to the sink (repeats dropped:
/// the other side repeats on its own).
fn captured_key(st: &mut HookState, vk: VIRTUAL_KEY, scan: u16, extended: bool, down: bool) {
    let usage = match vk {
        VK_PAUSE => keymap::from_evdev(EVDEV_PAUSE),
        VK_NUMLOCK => keymap::from_evdev(EVDEV_NUMLOCK),
        VK_SNAPSHOT => keymap::from_evdev(EVDEV_SYSRQ),
        VK_LSHIFT => Some(0xE1),
        VK_RSHIFT => Some(0xE5),
        _ => keymap::from_pc_scan(scan, extended),
    };
    let Some(usage) = usage else {
        return;
    };
    let repeat = down && !st.keys_down.insert(usage);
    if !down {
        st.keys_down.remove(&usage);
    }
    if !repeat {
        (st.sink)(Event::Key { usage, down });
    }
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
            captured_key(
                st,
                k.vkCode as VIRTUAL_KEY,
                k.scanCode as u16,
                k.flags & LLKHF_EXTENDED != 0,
                k.flags & LLKHF_UP == 0,
            );
            return 1;
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, w, l) }
}
