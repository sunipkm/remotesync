//! Keeping the display on while someone uses another computer at the same
//! desk (they may be reading this one), and waking it when input arrives
//! from elsewhere.
//!
//! - macOS: a `PreventUserIdleDisplaySleep` assertion; input from elsewhere
//!   declares user activity, which wakes a display gone dark (posted events
//!   alone don't).
//! - Windows: the display-required execution state, held by a thread of
//!   its own (it lasts as long as the thread that set it). Input wakes the
//!   display by itself.
//! - Linux: the session's screensaver inhibitor (`org.freedesktop.
//!   ScreenSaver`, else GNOME's session manager), as video players use.
//!
//! Whatever this holds isn't counted as someone using the computer (see
//! [`crate::idle`]).

/// Keeps the display on (`true`), or lets it sleep on its own timer again.
pub fn set(on: bool) {
    crate::idle::set_own_hold(on);
    imp::set(on);
}

/// Input from elsewhere arrived: someone is using this computer (wakes
/// the display where input alone doesn't).
pub fn user_active() {
    imp::user_active();
}

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::Mutex;

    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};

    /// kIOPMAssertionLevelOn, kIOPMUserActiveLocal.
    const LEVEL_ON: u32 = 255;
    const USER_ACTIVE_LOCAL: u32 = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            kind: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
        fn IOPMAssertionDeclareUserActivity(name: CFStringRef, kind: u32, id: *mut u32) -> i32;
    }

    static HELD: Mutex<Option<u32>> = Mutex::new(None);
    static ACTIVITY: Mutex<u32> = Mutex::new(0);

    pub fn set(on: bool) {
        let mut held = HELD.lock().unwrap_or_else(|p| p.into_inner());
        match (on, *held) {
            (true, None) => {
                let kind = CFString::from_static_string("PreventUserIdleDisplaySleep");
                let name = CFString::from_static_string("RemoteSync: in use at the desk");
                let mut id = 0u32;
                // SAFETY: two valid CFStrings and an out pointer.
                let r = unsafe {
                    IOPMAssertionCreateWithName(
                        kind.as_concrete_TypeRef(),
                        LEVEL_ON,
                        name.as_concrete_TypeRef(),
                        &mut id,
                    )
                };
                if r == 0 {
                    *held = Some(id);
                } else {
                    log::info!("keeping the display on: IOKit said {r:#x}");
                }
            }
            (false, Some(id)) => {
                // SAFETY: an assertion this created.
                unsafe { IOPMAssertionRelease(id) };
                *held = None;
            }
            _ => {}
        }
    }

    pub fn user_active() {
        let name = CFString::from_static_string("RemoteSync: input from another computer");
        let mut id = ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
        // SAFETY: a valid CFString; the ID is kept and passed again, as
        // IOKit asks.
        unsafe {
            IOPMAssertionDeclareUserActivity(
                name.as_concrete_TypeRef(),
                USER_ACTIVE_LOCAL,
                &mut *id,
            )
        };
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };

    fn holder() -> Option<&'static Mutex<Sender<bool>>> {
        static HOLDER: OnceLock<Option<Mutex<Sender<bool>>>> = OnceLock::new();
        HOLDER
            .get_or_init(|| {
                let (tx, rx) = channel::<bool>();
                std::thread::Builder::new()
                    .name("display on".into())
                    .spawn(move || {
                        while let Ok(on) = rx.recv() {
                            let flags = if on {
                                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
                            } else {
                                ES_CONTINUOUS
                            };
                            // SAFETY: flags only; holds for this thread.
                            unsafe { SetThreadExecutionState(flags) };
                        }
                    })
                    .ok()?;
                Some(Mutex::new(tx))
            })
            .as_ref()
    }

    pub fn set(on: bool) {
        if let Some(h) = holder() {
            let _ = h.lock().unwrap_or_else(|p| p.into_inner()).send(on);
        }
    }

    pub fn user_active() {}
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};

    fn holder() -> Option<&'static Mutex<Sender<bool>>> {
        static HOLDER: OnceLock<Option<Mutex<Sender<bool>>>> = OnceLock::new();
        HOLDER
            .get_or_init(|| {
                let (tx, rx) = channel::<bool>();
                std::thread::Builder::new()
                    .name("display on".into())
                    .spawn(move || {
                        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            return;
                        };
                        // The inhibitor lasts as long as this connection.
                        let Ok(conn) = rt.block_on(zbus::Connection::session()) else {
                            return log::info!("keeping the display on: no session bus");
                        };
                        let mut held: Option<Hold> = None;
                        while let Ok(on) = rx.recv() {
                            match (on, held.take()) {
                                (true, None) => {
                                    held = rt.block_on(inhibit(&conn));
                                    if held.is_none() {
                                        log::info!(
                                            "keeping the display on: the desktop does not offer it"
                                        );
                                    }
                                }
                                (false, Some(h)) => rt.block_on(h.release(&conn)),
                                (_, h) => held = h,
                            }
                        }
                    })
                    .ok()?;
                Some(Mutex::new(tx))
            })
            .as_ref()
    }

    enum Hold {
        ScreenSaver(u32),
        Gnome(u32),
    }

    const WHY: &str = "In use at the desk";

    async fn inhibit(conn: &zbus::Connection) -> Option<Hold> {
        if let Ok(p) = zbus::Proxy::new(
            conn,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        )
        .await
            && let Ok(cookie) = p.call::<_, _, u32>("Inhibit", &("RemoteSync", WHY)).await
        {
            return Some(Hold::ScreenSaver(cookie));
        }
        let p = zbus::Proxy::new(
            conn,
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
        )
        .await
        .ok()?;
        // 8: idle (screensaver and display sleep).
        let cookie: u32 = p
            .call("Inhibit", &("RemoteSync", 0u32, WHY, 8u32))
            .await
            .ok()?;
        Some(Hold::Gnome(cookie))
    }

    impl Hold {
        async fn release(self, conn: &zbus::Connection) {
            let (dest, path, iface, method, cookie) = match self {
                Hold::ScreenSaver(c) => (
                    "org.freedesktop.ScreenSaver",
                    "/org/freedesktop/ScreenSaver",
                    "org.freedesktop.ScreenSaver",
                    "UnInhibit",
                    c,
                ),
                Hold::Gnome(c) => (
                    "org.gnome.SessionManager",
                    "/org/gnome/SessionManager",
                    "org.gnome.SessionManager",
                    "Uninhibit",
                    c,
                ),
            };
            if let Ok(p) = zbus::Proxy::new(conn, dest, path, iface).await {
                let _ = p.call::<_, _, ()>(method, &(cookie,)).await;
            }
        }
    }

    pub fn set(on: bool) {
        if let Some(h) = holder() {
            let _ = h.lock().unwrap_or_else(|p| p.into_inner()).send(on);
        }
    }

    pub fn user_active() {}
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn set(_on: bool) {}
    pub fn user_active() {}
}
