//! Windows: SendInput injects (keys as scan codes, so the layout here
//! applies); capturing installs low-level keyboard and mouse hooks that
//! swallow local input and measure motion against a pointer held still in
//! the middle of a monitor, under an invisible full-desktop window that
//! hides it.
//!
//! Windows doesn't let a program inject into one running as administrator
//! (unless it is one too), or onto the lock screen.

mod capture;
mod input_desktop;
mod monitors;

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    SendInput, VIRTUAL_KEY, VK_NUMLOCK, VK_PAUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetCursorPos, PostThreadMessageW,
    SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED, SetCursorPos, SystemParametersInfoW, WM_QUIT,
    XBUTTON1, XBUTTON2,
};

use crate::{Access, Bounds, Button, Capture, Desktop, Event, Measured, confine, keymap};
pub(crate) use capture::take_keys;
use capture::{HOOK, HookState, KEYS_INJECTED, KEYS_SEEN, capture_thread, foreground};
use input_desktop::on_input_desktop;
use monitors::{monitors, scale, size_mm, virtual_screen};

pub use input_desktop::{
    attach_to_input_desktop, follow_input_desktop, input_desktop_name, lock_screen,
};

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

fn cursor() -> Result<(i32, i32)> {
    on_input_desktop();
    let mut p = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        bail!("no pointer (the lock screen may be shown)");
    }
    Ok((p.x, p.y))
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
