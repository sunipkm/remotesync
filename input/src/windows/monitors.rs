//! The monitors: where they are, their scale and size.

use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::wide;
use crate::Bounds;

pub(super) fn virtual_screen() -> Bounds {
    unsafe {
        Bounds {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        }
    }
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
pub(super) fn monitors() -> Vec<(HMONITOR, Bounds)> {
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
pub(super) fn scale(m: HMONITOR) -> f64 {
    let (mut x, mut y) = (0u32, 0u32);
    let r = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    if r == 0 && x > 0 {
        f64::from(x) / 96.0
    } else {
        1.0
    }
}

/// A monitor's size in millimetres, from the EDID Windows keeps for it.
pub(super) fn size_mm(m: HMONITOR) -> Option<(u32, u32)> {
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
