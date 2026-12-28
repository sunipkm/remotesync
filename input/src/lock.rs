//! Whether the screen is locked, where a locked screen takes no input from
//! another computer's keyboard and mouse: Wayland, whose compositors keep
//! injected input from their lock screens (COSMIC does). X11's XTest
//! reaches lock screens, as Windows' input does through the console agent:
//! there input stays, to type the password.
//!
//! Linux: logind's `LockedHint` of the user's active graphical session
//! (GNOME's and KDE's lock screens set it), polled from the background (a
//! daemon started at boot isn't in that session itself); and that
//! session's `Lock` signal, which COSMIC's lock goes through but whose end
//! nothing says (it holds for a while: [`imp`]). Elsewhere: never locked, as far
//! as this knows (Windows' secure desktop takes injected input through the
//! console agent).

/// Whether the user's screen is locked now.
pub fn is_locked() -> bool {
    imp::is_locked()
}

/// As [`is_locked`], but the first call waits for the system's answer, for
/// up to two seconds ([`is_locked`] says no until there is one).
#[cfg(target_os = "linux")]
pub(crate) fn is_locked_for_sure() -> bool {
    imp::wait_for_answer(std::time::Duration::from_secs(2));
    is_locked()
}

/// Locks the user's screen: through logind on Linux (as `loginctl
/// lock-session`: the desktop's own lock screen follows it), as Windows+L on
/// Windows, where the calling process must be on the console, as
/// Control+Command+Q on macOS. Waits for the
/// system to say it is locked, where it does. Blocks: not on an async
/// runtime's thread.
pub fn lock() -> anyhow::Result<()> {
    imp::lock()
}

/// Locks user `uid`'s session on the screen, as [`lock`] does the calling
/// user's: for the login-screen helper (root), which locks a host device's
/// console after remote control.
#[cfg(target_os = "linux")]
pub fn lock_session_of(uid: u32) -> anyhow::Result<()> {
    imp::lock_uid(uid)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use futures_util::StreamExt;

    const EVERY: Duration = Duration::from_millis(700);
    /// A `Lock` signal counts this long where nothing says when the screen
    /// is unlocked again (COSMIC: its lock screen sets no `LockedHint`).
    const LOCK_SIGNAL_HOLDS: Duration = Duration::from_secs(15);

    #[derive(Default)]
    struct Watch {
        hint: AtomicBool,
        /// logind was asked, or cannot be.
        answered: AtomicBool,
        signaled: Mutex<Option<Instant>>,
    }

    fn watch() -> &'static Watch {
        static WATCH: OnceLock<Watch> = OnceLock::new();
        WATCH.get_or_init(|| {
            let spawned = std::thread::Builder::new()
                .name("screen lock".into())
                .spawn(|| {
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            watch().answered.store(true, Ordering::Relaxed);
                            return log::info!("screen lock: not followed ({e})");
                        }
                    };
                    let ended = rt.block_on(run());
                    watch().answered.store(true, Ordering::Relaxed);
                    if let Err(e) = ended {
                        log::info!("screen lock: not followed ({e:#})");
                    }
                });
            if let Err(e) = spawned {
                log::info!("screen lock: not followed ({e})");
            }
            Watch::default()
        })
    }

    pub fn wait_for_answer(limit: Duration) {
        let until = Instant::now() + limit;
        while !watch().answered.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn is_locked() -> bool {
        let w = watch();
        w.hint.load(Ordering::Relaxed)
            || w.signaled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some_and(|t| t.elapsed() < LOCK_SIGNAL_HOLDS)
    }

    async fn logind(conn: &zbus::Connection) -> zbus::Result<zbus::Proxy<'static>> {
        zbus::Proxy::new(
            conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await
    }

    pub fn lock() -> anyhow::Result<()> {
        lock_uid(rustix::process::getuid().as_raw())
    }

    pub fn lock_uid(uid: u32) -> anyhow::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let conn = zbus::Connection::system().await?;
            let manager = logind(&conn).await?;
            let Some((path, locked)) = session_state(&conn, &manager, uid).await? else {
                anyhow::bail!("this user has no session on the screen");
            };
            if locked {
                return Ok(());
            }
            let session = zbus::Proxy::new(
                &conn,
                "org.freedesktop.login1",
                path,
                "org.freedesktop.login1.Session",
            )
            .await?;
            session.call::<_, _, ()>("Lock", &()).await?;
            // A desktop without a lock screen ignores it; COSMIC locks but
            // doesn't say so.
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(Some((_, true))) = session_state(&conn, &manager, uid).await {
                    return Ok(());
                }
            }
            anyhow::bail!("asked the desktop to lock, but it does not say that it did")
        })
    }

    async fn run() -> anyhow::Result<()> {
        let conn = zbus::Connection::system().await?;
        let manager = logind(&conn).await?;
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.login1.Session")
            .build()?;
        let mut signals = zbus::MessageStream::for_match_rule(rule, &conn, None).await?;
        let uid = rustix::process::getuid().as_raw();
        let w = watch();
        loop {
            let session = match session_state(&conn, &manager, uid).await {
                Ok(Some((path, hint))) => {
                    if w.hint.swap(hint, Ordering::Relaxed) != hint {
                        log::info!("screen {}", if hint { "locked" } else { "unlocked" });
                    }
                    Some(path)
                }
                _ => {
                    w.hint.store(false, Ordering::Relaxed);
                    None
                }
            };
            w.answered.store(true, Ordering::Relaxed);
            let deadline = tokio::time::sleep(EVERY);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    m = signals.next() => {
                        let Some(Ok(m)) = m else { continue };
                        let h = m.header();
                        let ours = session
                            .as_deref()
                            .is_some_and(|s| h.path().is_some_and(|p| p.as_str() == s));
                        let member = h.member().map(|m| m.to_string()).unwrap_or_default();
                        if !ours {
                            continue;
                        }
                        let mut signaled = w.signaled.lock().unwrap_or_else(|p| p.into_inner());
                        match member.as_str() {
                            "Lock" => {
                                log::info!("screen locking");
                                *signaled = Some(Instant::now());
                            }
                            "Unlock" => *signaled = None,
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// This user's active graphical session: its path, and its
    /// `LockedHint`.
    async fn session_state(
        conn: &zbus::Connection,
        manager: &zbus::Proxy<'_>,
        uid: u32,
    ) -> anyhow::Result<Option<(String, bool)>> {
        type Listed = (String, u32, String, String, zbus::OwnedObjectPath);
        let sessions: Vec<Listed> = manager.call("ListSessions", &()).await?;
        for (_, _, _, _, path) in sessions.into_iter().filter(|s| s.1 == uid) {
            let s = zbus::Proxy::new(
                conn,
                "org.freedesktop.login1",
                path.clone(),
                "org.freedesktop.login1.Session",
            )
            .await?;
            let active: bool = s.get_property("Active").await.unwrap_or(false);
            let kind: String = s.get_property("Type").await.unwrap_or_default();
            if active && (kind == "wayland" || kind == "x11") {
                let hint = s.get_property("LockedHint").await.unwrap_or(false);
                return Ok(Some((path.as_str().to_string(), hint)));
            }
        }
        Ok(None)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub fn is_locked() -> bool {
        false
    }

    #[cfg(windows)]
    pub fn lock() -> anyhow::Result<()> {
        crate::windows::lock_screen()
    }

    #[cfg(target_os = "macos")]
    pub fn lock() -> anyhow::Result<()> {
        crate::macos::lock_screen()
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn lock() -> anyhow::Result<()> {
        anyhow::bail!("locking the screen is not supported on this system")
    }
}
