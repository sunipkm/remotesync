//! The app's icons in the chosen accent. The UI draws the mark (PNGs) and
//! hands it here:
//! - tray and window icons (Windows, Linux); the window's title bar and
//!   Alt+Tab icon on Windows;
//! - Windows' taskbar button and Start menu, which draw the icon of the app's
//!   shortcut, not the window's: the shortcuts (Start menu, desktop, taskbar
//!   pins) are pointed at an `.ico` in the accent, the way Chrome gives each
//!   profile its own taskbar icon;
//! - the macOS Dock icon, while the app runs;
//! - the remote desktop viewer's icon, as a file: it is a process of its own.
//!
//! The menu bar icon on macOS is a template image macOS tints itself.

use tauri::AppHandle;

type Res<T> = Result<T, String>;

/// `tray` and `window` are empty on macOS. `app_icon` is empty for the
/// default accent (the installed icon is used); otherwise the `.ico` images
/// on Windows (PNGs, any sizes) or the Dock image on macOS.
pub fn set(
    app: &AppHandle,
    accent: &str,
    tray: Vec<u8>,
    window: Vec<u8>,
    app_icon: Vec<Vec<u8>>,
) -> Res<()> {
    #[cfg(target_os = "macos")]
    let viewer = app_icon.first().map(Vec::as_slice).unwrap_or_default();
    #[cfg(not(target_os = "macos"))]
    let viewer = window.as_slice();
    if let Err(e) = leave_for_viewer(viewer) {
        log::warn!("the viewer's icon: {e}");
    }
    #[cfg(not(target_os = "macos"))]
    {
        use tauri::Manager;
        if let (Some(t), false) = (app.tray_by_id("main"), tray.is_empty()) {
            let icon = tauri::image::Image::from_bytes(&tray).map_err(|e| e.to_string())?;
            t.set_icon(Some(icon)).map_err(|e| e.to_string())?;
        }
        if let (Some(w), false) = (app.get_webview_window("main"), window.is_empty()) {
            let icon = tauri::image::Image::from_bytes(&window).map_err(|e| e.to_string())?;
            w.set_icon(icon).map_err(|e| e.to_string())?;
            #[cfg(windows)]
            windows_icons::set_big_icon(&w, &window)?;
        }
    }
    #[cfg(windows)]
    windows_icons::recolour_shortcuts(app, accent, app_icon);
    #[cfg(target_os = "macos")]
    set_dock_icon(app, app_icon.into_iter().next());
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (accent, app_icon);
    #[cfg(target_os = "macos")]
    let _ = (accent, tray, window);
    Ok(())
}

/// Leaves the icon where the viewer takes it from; an empty one removes it.
fn leave_for_viewer(png: &[u8]) -> std::io::Result<()> {
    let file = remotesync_desktop::remote::icon_file(&remotesync_core::config::home_dir());
    if !png.is_empty() {
        return std::fs::write(file, png);
    }
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The accent's Dock image, set last: macOS puts back the bundle's icon
/// when the app leaves the Dock and returns (see `app::set_in_dock`).
#[cfg(target_os = "macos")]
static DOCK_IMAGE: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

/// Sets the accent's Dock icon again (the app is back in the Dock).
#[cfg(target_os = "macos")]
pub fn restore_dock_icon(app: &AppHandle) {
    let png = DOCK_IMAGE.lock().ok().and_then(|g| g.clone());
    if png.is_some() {
        set_dock_icon(app, png);
    }
}

/// The Dock icon while the app runs; `None` puts back the bundle's.
#[cfg(target_os = "macos")]
fn set_dock_icon(app: &AppHandle, png: Option<Vec<u8>>) {
    if let Ok(mut last) = DOCK_IMAGE.lock() {
        last.clone_from(&png);
    }
    let _ = app.run_on_main_thread(move || {
        use objc2::{AllocAnyThread, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::NSData;
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let image =
            png.and_then(|p| NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&p)));
        let ns = NSApplication::sharedApplication(mtm);
        unsafe { ns.setApplicationIconImage(image.as_deref()) };
    });
}

#[cfg(windows)]
mod windows_icons {
    use super::Res;
    use std::path::{Path, PathBuf};
    use tauri::{AppHandle, Manager};

    /// Windows draws Alt+Tab (and, with taskbar buttons never combined, the
    /// button) from the window's big icon, which Tauri's `set_icon` (the
    /// small, title bar one) doesn't touch.
    pub fn set_big_icon(w: &tauri::WebviewWindow, png: &[u8]) -> Res<()> {
        use std::sync::atomic::{AtomicIsize, Ordering};
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, DestroyIcon, HICON, ICON_BIG, LR_DEFAULTCOLOR, SendMessageW,
            WM_SETICON,
        };
        // The icon set last, to free when it's replaced.
        static LAST: AtomicIsize = AtomicIsize::new(0);
        let hwnd = w.hwnd().map_err(|e| e.to_string())?;
        // A PNG is a valid icon resource (Vista on); 0×0 keeps its own size.
        let icon =
            unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, 0, 0, LR_DEFAULTCOLOR) }
                .map_err(|e| e.to_string())?;
        unsafe {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
        let old = LAST.swap(icon.0 as isize, Ordering::SeqCst);
        if old != 0 {
            let _ = unsafe { DestroyIcon(HICON(old as *mut _)) };
        }
        Ok(())
    }

    /// Points the app's shortcuts at an `.ico` in the accent, or back at the
    /// app itself for the default accent (`pngs` empty). On a thread of its
    /// own: COM, and file work the UI needn't wait for.
    pub fn recolour_shortcuts(app: &AppHandle, accent: &str, pngs: Vec<Vec<u8>>) {
        let Ok(exe) = remotesync_core::fsutil::current_exe() else {
            return;
        };
        let dir = app.path().app_local_data_dir().map(|d| d.join("icons"));
        let accent = accent.trim_start_matches('#').to_ascii_lowercase();
        std::thread::spawn(move || {
            let res = (|| -> Res<()> {
                let icon = if pngs.is_empty() {
                    exe.clone()
                } else {
                    let dir = dir.map_err(|e| e.to_string())?;
                    write_ico(&dir, &accent, &pngs)?
                };
                let changed = with_com(|| {
                    let mut changed = 0;
                    for lnk in shortcuts() {
                        match point_at(&lnk, &exe, &icon) {
                            Ok(true) => changed += 1,
                            Ok(false) => {}
                            Err(e) => log::warn!("shortcut icon {}: {e}", lnk.display()),
                        }
                    }
                    changed
                })?;
                if changed > 0 {
                    log::info!("shortcut icons in the accent: {changed} updated");
                }
                Ok(())
            })();
            if let Err(e) = res {
                log::warn!("shortcut icons: {e}");
            }
        });
    }

    /// `remotesync-<accent>.ico`, a new name for each accent so Windows'
    /// icon cache (by path) can't show an old colour. Others are removed.
    fn write_ico(dir: &Path, accent: &str, pngs: &[Vec<u8>]) -> Res<PathBuf> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("remotesync-{accent}.ico"));
        if !path.exists() {
            std::fs::write(&path, ico(pngs)?).map_err(|e| e.to_string())?;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p != path && p.extension().is_some_and(|x| x == "ico") {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        Ok(path)
    }

    /// An `.ico` of PNG-compressed images.
    fn ico(pngs: &[Vec<u8>]) -> Res<Vec<u8>> {
        let n = u16::try_from(pngs.len()).map_err(|e| e.to_string())?;
        let mut head = vec![0, 0, 1, 0];
        head.extend(n.to_le_bytes());
        let mut offset = 6 + 16 * pngs.len() as u32;
        let mut body = Vec::new();
        for png in pngs {
            // IHDR width and height, big-endian, at 16 and 20.
            let dim = |at: usize| -> Res<u32> {
                let b = png.get(at..).and_then(|b| b.first_chunk::<4>());
                Ok(u32::from_be_bytes(*b.ok_or("not a PNG")?))
            };
            let (w, h) = (dim(16)?, dim(20)?);
            // 256 is stored as 0.
            head.extend([(w % 256) as u8, (h % 256) as u8, 0, 0]);
            head.extend(1u16.to_le_bytes());
            head.extend(32u16.to_le_bytes());
            head.extend((png.len() as u32).to_le_bytes());
            head.extend(offset.to_le_bytes());
            offset += png.len() as u32;
            body.extend_from_slice(png);
        }
        head.extend(body);
        Ok(head)
    }

    /// Where the installer and the user put the app's shortcuts: the Start
    /// menu (top level, or the app's folder), the desktop, and taskbar pins.
    /// Which of them are the app's is told by their target.
    fn shortcuts() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(roaming) = dirs::data_dir() {
            let ms = roaming.join("Microsoft");
            let programs = ms.join(r"Windows\Start Menu\Programs");
            dirs.push(programs.join("RemoteSync"));
            dirs.push(programs);
            dirs.push(ms.join(r"Internet Explorer\Quick Launch\User Pinned\TaskBar"));
        }
        if let Some(desktop) = dirs::desktop_dir() {
            dirs.push(desktop);
        }
        dirs.iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flat_map(|entries| entries.flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
            .collect()
    }

    fn with_com<T>(f: impl FnOnce() -> T) -> Res<T> {
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|e| e.to_string())?;
        let out = f();
        unsafe { CoUninitialize() };
        Ok(out)
    }

    /// Sets `lnk`'s icon to `icon` if it's a shortcut to `exe` with another
    /// icon; true if it changed it.
    fn point_at(lnk: &Path, exe: &Path, icon: &Path) -> Res<bool> {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READWRITE,
        };
        use windows::Win32::UI::Shell::{
            IShellLinkW, SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify, ShellLink,
        };
        use windows::core::{HSTRING, Interface, PCWSTR};
        let wide = |b: &[u16]| {
            let text: Vec<u16> = b.iter().copied().take_while(|&c| c != 0).collect();
            String::from_utf16_lossy(&text)
        };
        let same = |a: &str, b: &Path| a.eq_ignore_ascii_case(&b.to_string_lossy());
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let file: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let lnk_w = HSTRING::from(lnk.as_os_str());
            file.Load(&lnk_w, STGM_READWRITE)
                .map_err(|e| e.to_string())?;
            let mut target = [0u16; 1024];
            link.GetPath(&mut target, std::ptr::null_mut(), 0)
                .map_err(|e| e.to_string())?;
            if !same(&wide(&target), exe) {
                return Ok(false);
            }
            let mut current = [0u16; 1024];
            let mut index = 0;
            // Fails or is empty for a shortcut that uses its target's icon.
            let _ = link.GetIconLocation(&mut current, &mut index);
            let current = wide(&current);
            let uses_exe = current.is_empty() || same(&current, exe);
            if (icon == exe && uses_exe) || (icon != exe && same(&current, icon)) {
                return Ok(false);
            }
            link.SetIconLocation(&HSTRING::from(icon.as_os_str()), 0)
                .map_err(|e| e.to_string())?;
            file.Save(PCWSTR::null(), true).map_err(|e| e.to_string())?;
            // Tells Explorer (Start menu, taskbar) to redraw it.
            SHChangeNotify(
                SHCNE_UPDATEITEM,
                SHCNF_PATHW,
                Some(lnk_w.as_ptr().cast()),
                None,
            );
        }
        Ok(true)
    }
}
