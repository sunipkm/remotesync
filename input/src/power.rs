//! The computer going to sleep and waking up, as the system says.
//!
//! [`watch`] calls back with [`Power::Sleep`] just before the computer
//! sleeps (the system waits about [`GRACE`] for it, so the other devices
//! can be told), and [`Power::Wake`] once it's really awake: someone is
//! there. Brief wakes for the network or maintenance (macOS's "dark wakes",
//! Windows' automatic wakes) don't count, unless the computer stays up.
//!
//! - macOS: IOKit's system power notifications; awake once the main
//!   display is.
//! - Windows: `PowerRegisterSuspendResumeNotification` (no window needed,
//!   so a background process in session 0 gets it too); awake on a resume
//!   with someone there.
//! - Linux: logind's `PrepareForSleep`, holding a "delay" inhibitor so
//!   sleep waits for the callback.

use std::sync::Arc;
use std::time::Duration;

/// What the computer is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    Sleep,
    Wake,
}

pub type Callback = Arc<dyn Fn(Power) + Send + Sync>;

/// How long sleep waits after [`Power::Sleep`] (for messages to go out).
pub const GRACE: Duration = Duration::from_millis(700);
/// A wake no one comes to still counts after this long awake.
#[cfg_attr(target_os = "linux", allow(dead_code))]
const STAYS_UP: Duration = Duration::from_secs(120);

/// Starts watching (in the background); `on` is called from there.
pub fn watch(on: Callback) -> anyhow::Result<()> {
    imp::watch(on)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use futures_util::StreamExt;

    pub fn watch(on: Callback) -> anyhow::Result<()> {
        std::thread::Builder::new()
            .name("sleep and wake".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => return log::info!("sleep and wake: {e}"),
                };
                if let Err(e) = rt.block_on(run(on)) {
                    log::info!("sleep and wake: not watched ({e:#})");
                }
            })?;
        Ok(())
    }

    async fn run(on: Callback) -> anyhow::Result<()> {
        let conn = zbus::Connection::system().await?;
        let logind = zbus::Proxy::new(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let mut signals = logind.receive_signal("PrepareForSleep").await?;
        let mut lock = inhibit(&logind).await;
        while let Some(m) = signals.next().await {
            let going: bool = m.body().deserialize()?;
            if going {
                on(Power::Sleep);
                tokio::time::sleep(GRACE).await;
                // Sleep goes ahead once the lock is let go.
                drop(lock.take());
            } else {
                on(Power::Wake);
                lock = inhibit(&logind).await;
            }
        }
        Ok(())
    }

    /// A "delay" lock: sleep waits for it (up to logind's limit).
    async fn inhibit(logind: &zbus::Proxy<'_>) -> Option<zbus::OwnedFd> {
        match logind
            .call(
                "Inhibit",
                &("sleep", "RemoteSync", "Telling your other devices", "delay"),
            )
            .await
        {
            Ok(fd) => Some(fd),
            Err(e) => {
                log::debug!("sleep and wake: no delay lock ({e})");
                None
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    use core_foundation::base::TCFType;
    use core_foundation::runloop::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};
    use core_foundation_sys::runloop::CFRunLoopSourceRef;

    type IONotificationPortRef = *mut c_void;
    type Callback = extern "C" fn(*mut c_void, u32, u32, *mut c_void);

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            port: *mut IONotificationPortRef,
            callback: Callback,
            notifier: *mut u32,
        ) -> u32;
        fn IONotificationPortGetRunLoopSource(port: IONotificationPortRef) -> CFRunLoopSourceRef;
        fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> i32;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
    }

    const CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
    const SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
    const SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

    static ON: OnceLock<super::Callback> = OnceLock::new();
    static ROOT: AtomicU32 = AtomicU32::new(0);
    /// Counts sleeps: a wake still being confirmed gives up at the next.
    static SLEEPS: AtomicU64 = AtomicU64::new(0);

    pub fn watch(on: super::Callback) -> anyhow::Result<()> {
        if ON.set(on).is_err() {
            anyhow::bail!("already watched");
        }
        std::thread::Builder::new()
            .name("sleep and wake".into())
            .spawn(|| unsafe {
                let mut port: IONotificationPortRef = std::ptr::null_mut();
                let mut notifier = 0u32;
                let root = IORegisterForSystemPower(
                    std::ptr::null_mut(),
                    &mut port,
                    changed,
                    &mut notifier,
                );
                if root == 0 {
                    return log::info!("sleep and wake: not watched (IOKit refused)");
                }
                ROOT.store(root, Ordering::Relaxed);
                let source =
                    CFRunLoopSource::wrap_under_get_rule(IONotificationPortGetRunLoopSource(port));
                CFRunLoop::get_current().add_source(&source, kCFRunLoopCommonModes);
                CFRunLoop::run_current();
            })?;
        Ok(())
    }

    extern "C" fn changed(_refcon: *mut c_void, _service: u32, kind: u32, arg: *mut c_void) {
        let allow = || unsafe {
            IOAllowPowerChange(ROOT.load(Ordering::Relaxed), arg as isize);
        };
        match kind {
            CAN_SYSTEM_SLEEP => allow(),
            SYSTEM_WILL_SLEEP => {
                SLEEPS.fetch_add(1, Ordering::Relaxed);
                if let Some(on) = ON.get() {
                    on(Power::Sleep);
                }
                std::thread::sleep(GRACE);
                allow();
            }
            SYSTEM_HAS_POWERED_ON => {
                // Awake for someone once the display is (a dark wake keeps
                // it off), or after staying up a while.
                let sleeps = SLEEPS.load(Ordering::Relaxed);
                let _ = std::thread::Builder::new()
                    .name("wake".into())
                    .spawn(move || {
                        let start = std::time::Instant::now();
                        loop {
                            if SLEEPS.load(Ordering::Relaxed) != sleeps {
                                return;
                            }
                            let display_on = unsafe { CGDisplayIsAsleep(CGMainDisplayID()) } == 0;
                            if display_on || start.elapsed() >= STAYS_UP {
                                if let Some(on) = ON.get() {
                                    on(Power::Wake);
                                }
                                return;
                            }
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    });
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    };

    static ON: OnceLock<super::Callback> = OnceLock::new();
    static SLEEPS: AtomicU64 = AtomicU64::new(0);

    pub fn watch(on: super::Callback) -> anyhow::Result<()> {
        if ON.set(on).is_err() {
            anyhow::bail!("already watched");
        }
        // Lives as long as the registration: for good.
        let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
            Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(changed),
                Context: std::ptr::null_mut(),
            }));
        let mut handle = std::ptr::null_mut();
        let r = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as *mut c_void,
                &mut handle,
            )
        };
        if r != 0 {
            anyhow::bail!("PowerRegisterSuspendResumeNotification: error {r}");
        }
        Ok(())
    }

    unsafe extern "system" fn changed(
        _ctx: *const c_void,
        kind: u32,
        _setting: *const c_void,
    ) -> u32 {
        let on = |p| {
            if let Some(on) = ON.get() {
                on(p);
            }
        };
        match kind {
            PBT_APMSUSPEND => {
                SLEEPS.fetch_add(1, Ordering::Relaxed);
                on(Power::Sleep);
                std::thread::sleep(GRACE);
            }
            // Someone is there.
            PBT_APMRESUMESUSPEND => on(Power::Wake),
            // Woken by itself (a timer, the network): awake if it stays up.
            PBT_APMRESUMEAUTOMATIC => {
                let sleeps = SLEEPS.load(Ordering::Relaxed);
                let _ = std::thread::Builder::new()
                    .name("wake".into())
                    .spawn(move || {
                        std::thread::sleep(STAYS_UP);
                        if SLEEPS.load(Ordering::Relaxed) == sleeps
                            && let Some(on) = ON.get()
                        {
                            on(Power::Wake);
                        }
                    });
            }
            _ => {}
        }
        0
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn watch(_on: super::Callback) -> anyhow::Result<()> {
        Ok(())
    }
}
