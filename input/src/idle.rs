//! Whether anyone is using this computer: for "away" (the account's
//! devices and contacts see it). Used means keyboard or mouse input, its
//! own or injected (another computer's keyboard and mouse on this one), or
//! something keeping the display awake (a video playing).
//!
//! - Linux: Wayland's idle notifications (ext-idle-notify, which honours
//!   what keeps the display awake: COSMIC, KDE, wlroots desktops); else
//!   GNOME's idle monitor and its session's inhibitors; else X11's
//!   screensaver extension (input only).
//! - macOS: time since the last input, and the display-sleep assertions.
//! - Windows: time since the last input, and whether a program asks for
//!   the display (from the user's session: the console agent asks there).

use std::time::Duration;

/// Whether no one has used this computer for `threshold`. `None`: it
/// can't be told here (yet). Any number of thresholds can be asked about.
pub fn idle_for(threshold: Duration) -> Option<bool> {
    imp::idle_for(threshold)
}

static OWN_HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This program keeps the display awake itself (see [`crate::awake`]):
/// that isn't someone using the computer, so it's left out where the
/// system tells requests apart only by count (all but Wayland, whose idle
/// notifications honour it: a computer kept awake doesn't look idle there).
pub(crate) fn set_own_hold(on: bool) {
    OWN_HOLD.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn own_hold() -> bool {
    OWN_HOLD.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    /// What's known: from a polled monitor, the time since input and
    /// whether something keeps the display awake; from notifications (one
    /// per threshold asked for), idle or not at each.
    #[derive(Default)]
    struct Watch {
        polled: Option<(Duration, bool)>,
        thresholds: BTreeMap<Duration, Option<bool>>,
    }

    fn watch() -> &'static Mutex<Watch> {
        static WATCH: OnceLock<Mutex<Watch>> = OnceLock::new();
        WATCH.get_or_init(|| {
            if let Err(e) = std::thread::Builder::new().name("idle".into()).spawn(run) {
                log::info!("idle: not followed ({e})");
            }
            Mutex::default()
        })
    }

    fn lock() -> std::sync::MutexGuard<'static, Watch> {
        watch().lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn idle_for(threshold: Duration) -> Option<bool> {
        let mut w = lock();
        let at = *w.thresholds.entry(threshold).or_insert(None);
        match w.polled {
            Some((since, kept_awake)) => {
                // This program's own request isn't someone using it.
                let kept_awake = kept_awake && !super::own_hold();
                Some(since >= threshold && !kept_awake)
            }
            None => at,
        }
    }

    fn thresholds() -> Vec<Duration> {
        lock().thresholds.keys().copied().collect()
    }

    fn set_polled(p: Option<(Duration, bool)>) {
        lock().polled = p;
    }

    fn set_at(threshold: Duration, idle: bool) {
        lock().thresholds.insert(threshold, Some(idle));
    }

    fn run() {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match wayland::run() {
                Ok(()) => return,
                Err(e) => log::debug!("idle: no Wayland idle notifications ({e:#})"),
            }
        }
        let gnome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|rt| rt.block_on(gnome()));
        if let Err(e) = gnome {
            log::debug!("idle: no GNOME idle monitor ({e:#})");
        }
        if std::env::var_os("DISPLAY").is_some()
            && let Err(e) = x11()
        {
            log::debug!("idle: no X11 screensaver extension ({e:#})");
        }
        log::info!("idle: cannot tell here");
        set_polled(None);
    }

    const EVERY: Duration = Duration::from_secs(5);

    /// GNOME (Wayland or X11): the idle monitor, and its session's "idle"
    /// inhibitors (a video playing).
    async fn gnome() -> anyhow::Result<()> {
        let conn = zbus::Connection::session().await?;
        let monitor = zbus::Proxy::new(
            &conn,
            "org.gnome.Mutter.IdleMonitor",
            "/org/gnome/Mutter/IdleMonitor/Core",
            "org.gnome.Mutter.IdleMonitor",
        )
        .await?;
        let session = zbus::Proxy::new(
            &conn,
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
        )
        .await?;
        let _: u64 = monitor.call("GetIdletime", &()).await?;
        log::info!("idle: GNOME's idle monitor");
        loop {
            let ms: u64 = monitor.call("GetIdletime", &()).await?;
            // 8: idle (screensaver) inhibitors.
            let inhibited: bool = session.call("IsInhibited", &(8u32,)).await.unwrap_or(false);
            set_polled(Some((Duration::from_millis(ms), inhibited)));
            tokio::time::sleep(EVERY).await;
        }
    }

    fn x11() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::screensaver::ConnectionExt as _;
        let (conn, screen) = x11rb::connect(None)?;
        let screens = &conn.setup().roots;
        let root = screens.get(screen).context("no such X screen")?.root;
        conn.screensaver_query_info(root)?.reply()?;
        log::info!("idle: X11 screensaver extension");
        loop {
            let info = conn.screensaver_query_info(root)?.reply()?;
            set_polled(Some((
                Duration::from_millis(info.ms_since_user_input.into()),
                false,
            )));
            std::thread::sleep(EVERY);
        }
    }

    /// ext-idle-notify: a notification at each threshold asked for. It
    /// honours what keeps the display awake, this program's own request
    /// included: while that's held, this computer doesn't look idle.
    mod wayland {
        use std::collections::BTreeMap;
        use std::time::Duration;

        use anyhow::{Context, Result, bail};
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
        use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
        use wayland_protocols::ext::idle_notify::v1::client::{
            ext_idle_notification_v1::{self, ExtIdleNotificationV1},
            ext_idle_notifier_v1::ExtIdleNotifierV1,
        };

        #[derive(Default)]
        struct State {
            notifier: Option<ExtIdleNotifierV1>,
            seat: Option<WlSeat>,
        }

        pub fn run() -> Result<()> {
            let conn = Connection::connect_to_env().context("connecting to the compositor")?;
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut state = State::default();
            queue.roundtrip(&mut state)?;
            let (Some(notifier), Some(seat)) = (state.notifier.clone(), state.seat.clone()) else {
                bail!("the compositor has no idle notifications");
            };
            log::info!("idle: Wayland idle notifications");
            let mut made: BTreeMap<Duration, ExtIdleNotificationV1> = BTreeMap::new();
            loop {
                for t in super::thresholds() {
                    made.entry(t).or_insert_with(|| {
                        super::set_at(t, false);
                        let ms = u32::try_from(t.as_millis()).unwrap_or(u32::MAX);
                        notifier.get_idle_notification(ms, &seat, &qh, t)
                    });
                }
                queue.dispatch_pending(&mut state)?;
                conn.flush()?;
                let Some(guard) = queue.prepare_read() else {
                    continue;
                };
                let fd = guard.connection_fd();
                let mut fds = [PollFd::new(&fd, PollFlags::IN)];
                let timeout = Timespec {
                    tv_sec: 2,
                    tv_nsec: 0,
                };
                let n = poll(&mut fds, Some(&timeout)).unwrap_or(0);
                let revents = fds[0].revents();
                if n > 0 && revents.contains(PollFlags::IN) {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e.into()),
                    }
                } else if n > 0 && revents.intersects(PollFlags::HUP | PollFlags::ERR) {
                    bail!("the connection to the compositor closed");
                } else {
                    drop(guard);
                }
                queue.dispatch_pending(&mut state)?;
            }
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for State {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name, interface, ..
                } = event
                {
                    match interface.as_str() {
                        "ext_idle_notifier_v1" => {
                            state.notifier = Some(registry.bind(name, 1, qh, ()))
                        }
                        "wl_seat" if state.seat.is_none() => {
                            state.seat = Some(registry.bind(name, 1, qh, ()))
                        }
                        _ => {}
                    }
                }
            }
        }

        impl Dispatch<ExtIdleNotificationV1, Duration> for State {
            fn event(
                _: &mut Self,
                _: &ExtIdleNotificationV1,
                event: ext_idle_notification_v1::Event,
                threshold: &Duration,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    ext_idle_notification_v1::Event::Idled => super::set_at(*threshold, true),
                    ext_idle_notification_v1::Event::Resumed => super::set_at(*threshold, false),
                    _ => {}
                }
            }
        }

        delegate_noop!(State: ignore ExtIdleNotifierV1);
        delegate_noop!(State: ignore WlSeat);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::time::Duration;

    use core_foundation::base::TCFType;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;

    /// kCGEventSourceStateCombinedSessionState, kCGAnyInputEventType.
    const COMBINED_SESSION: i32 = 0;
    const ANY_INPUT: u32 = !0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMCopyAssertionsStatus(status: *mut CFDictionaryRef) -> i32;
    }

    /// Something keeps the display awake (a video playing).
    fn display_kept_awake() -> bool {
        let mut d: CFDictionaryRef = std::ptr::null();
        // SAFETY: an out pointer; the dictionary returned is ours (create
        // rule).
        if unsafe { IOPMCopyAssertionsStatus(&mut d) } != 0 || d.is_null() {
            return false;
        }
        let dict: CFDictionary<CFString, CFNumber> =
            unsafe { CFDictionary::wrap_under_create_rule(d) };
        dict.find(CFString::from_static_string("PreventUserIdleDisplaySleep"))
            .and_then(|n| n.to_i64())
            .is_some_and(|n| n > 0)
    }

    pub fn idle_for(threshold: Duration) -> Option<bool> {
        // SAFETY: plain values in and out.
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION, ANY_INPUT) };
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        Some(
            Duration::from_secs_f64(secs) >= threshold
                && (super::own_hold() || !display_kept_awake()),
        )
    }
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use windows_sys::Win32::System::Power::{
        CallNtPowerInformation, ES_DISPLAY_REQUIRED, SystemExecutionState,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    /// A program asks for the display (a video playing).
    fn display_kept_awake() -> bool {
        let mut state: u32 = 0;
        // SAFETY: no input; the output is a u32 of the size given.
        let status = unsafe {
            CallNtPowerInformation(
                SystemExecutionState,
                std::ptr::null(),
                0,
                (&mut state as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        status == 0 && state & ES_DISPLAY_REQUIRED != 0
    }

    pub fn idle_for(threshold: Duration) -> Option<bool> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: a sized LASTINPUTINFO.
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return None;
        }
        // SAFETY: no arguments. Both wrap every 49.7 days: the difference
        // still holds.
        let idle_ms = unsafe { GetTickCount() }.wrapping_sub(info.dwTime);
        Some(
            Duration::from_millis(idle_ms.into()) >= threshold
                && (super::own_hold() || !display_kept_awake()),
        )
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn idle_for(_threshold: std::time::Duration) -> Option<bool> {
        None
    }
}
