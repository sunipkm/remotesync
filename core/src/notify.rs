//! Native OS notifications (macOS Notification Center, Windows toasts,
//! freedesktop notifications on Linux), via `user-notify`.
//!
//! The GUI shows its own in-app pop-ups while the window is in front; these
//! are for when it isn't (hidden to the tray, or another app is focused).
//! Clicking one opens the relevant place in the app: each notification
//! carries an `action` in its user info that the click handler turns into a
//! [`UiEvent`].
//!
//! Platform requirements:
//! - **macOS**: an app bundle (the installed `RemoteSync.app`), and the user's
//!   permission, asked once at first launch. Without a bundle (`cargo run`),
//!   `user-notify` hands back a no-op manager and the in-app pop-ups are used.
//! - **Windows**: an AppUserModelID. Unpackaged apps register one under
//!   `HKCU\Software\Classes\AppUserModelId` (done here), which also sets
//!   the name and icon shown on the toast.
//! - **Linux**: a notification daemon (any desktop environment has one).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use user_notify::{NotificationBuilder, NotificationManager, NotificationResponseAction};

use crate::Locked;
use crate::node::{Node, UiEvent};

pub const APP_ID: &str = "com.sunipkm.remotesync";

static MANAGER: OnceLock<Arc<dyn NotificationManager>> = OnceLock::new();
static ICON: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Cleared if macOS permission is denied; then in-app pop-ups are used.
static ALLOWED: AtomicBool = AtomicBool::new(true);

/// Where clicking a notification takes the user.
#[derive(Debug, Clone)]
pub enum Action {
    Show,
    Chat(String),
    Transfers,
    /// This file or folder, in its folder.
    Reveal(PathBuf),
}

impl Action {
    fn encode(&self) -> HashMap<String, String> {
        let mut m = HashMap::new();
        match self {
            Action::Show => {
                m.insert("action".into(), "show".into());
            }
            Action::Chat(peer) => {
                m.insert("action".into(), "chat".into());
                m.insert("peer".into(), peer.clone());
            }
            Action::Transfers => {
                m.insert("action".into(), "transfers".into());
            }
            Action::Reveal(place) => match place.to_str() {
                Some(p) => {
                    m.insert("action".into(), "reveal".into());
                    m.insert("place".into(), p.into());
                }
                // A name that isn't text: the transfer shows it.
                None => {
                    m.insert("action".into(), "transfers".into());
                }
            },
        }
        m
    }

    fn decode(m: &HashMap<String, String>) -> Action {
        match m.get("action").map(String::as_str) {
            Some("chat") => match m.get("peer") {
                Some(p) => Action::Chat(p.clone()),
                None => Action::Show,
            },
            Some("transfers") => Action::Transfers,
            Some("reveal") => match m.get("place") {
                Some(p) => Action::Reveal(p.into()),
                None => Action::Transfers,
            },
            _ => Action::Show,
        }
    }
}

type PermissionFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Sets up the notification manager and click handler. Must run on the
/// main thread (macOS registers its delegate there), once winit's event
/// loop exists. Returns the macOS permission request, which also has to be
/// driven from the main thread: see [`poll_permission`].
pub fn init(node: &Arc<Node>) -> Option<PermissionFuture> {
    // Outside an app bundle (e.g. `cargo run`), macOS has no notification
    // identity and `user-notify` would silently drop everything: stay with
    // the in-app pop-ups instead.
    #[cfg(target_os = "macos")]
    if objc2_foundation::NSBundle::mainBundle()
        .bundleIdentifier()
        .is_none()
    {
        log::info!("not running from an app bundle: native notifications off");
        return None;
    }
    let icon = write_icon(&node.home);
    #[cfg(windows)]
    register_aumid(icon.as_deref());
    let _ = ICON.set(icon);

    let manager = user_notify::get_notification_manager(APP_ID.to_string(), None);
    let n = node.clone();
    let registered = manager.register(
        Box::new(move |response| {
            if response.action == NotificationResponseAction::Dismiss {
                return;
            }
            let ev = match Action::decode(&response.user_info) {
                Action::Show => UiEvent::Show,
                Action::Chat(peer) => UiEvent::OpenChat(peer),
                Action::Transfers => UiEvent::OpenTransfers,
                Action::Reveal(place) => UiEvent::Reveal(place),
            };
            n.push_ui_event(ev);
        }),
        Vec::new(),
    );
    if let Err(e) = registered {
        log::warn!("native notifications unavailable: {e:?}");
        return None;
    }
    let _ = MANAGER.set(manager);

    if cfg!(target_os = "macos") {
        let m = MANAGER.get()?;
        Some(Box::pin(async move {
            match m.first_time_ask_for_notification_permission().await {
                Ok(granted) => granted,
                Err(e) => {
                    log::warn!("notification permission: {e:?}");
                    false
                }
            }
        }))
    } else {
        None
    }
}

/// Drives the permission request one step (call each frame from the main
/// thread until it returns `true`). No waker needed: the GUI repaints
/// regularly anyway.
pub fn poll_permission(fut: &mut PermissionFuture) -> bool {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(granted) => {
            ALLOWED.store(granted, Ordering::Relaxed);
            log::info!(
                "notifications {}",
                if granted { "allowed" } else { "not allowed" }
            );
            true
        }
        std::task::Poll::Pending => false,
    }
}

/// Whether native notifications can be shown right now.
pub fn available() -> bool {
    MANAGER.get().is_some() && ALLOWED.load(Ordering::Relaxed)
}

/// Shows a native notification. `thread` groups related ones (a chat).
pub fn send(node: &Node, title: &str, body: &str, action: Action, thread: Option<&str>) {
    let Some(manager) = MANAGER.get().cloned() else {
        return;
    };
    let sound = node.config.locked().notifications.sound;
    let mut b = NotificationBuilder::new()
        .title(title)
        .body(body)
        .set_sound(sound)
        .set_user_info(action.encode());
    if let Some(t) = thread {
        b = b.set_thread_id(t);
    }
    if !cfg!(target_os = "macos")
        && let Some(Some(icon)) = ICON.get()
    {
        b = b.set_icon(icon.clone());
    }
    node.rt.spawn(async move {
        if let Err(e) = manager.send_notification(b).await {
            log::warn!("notification failed: {e:?}");
        }
    });
}

/// The app icon as a PNG, for toasts (Windows) and notifications (Linux).
fn write_icon(home: &std::path::Path) -> Option<PathBuf> {
    let path = home.join("notification-icon.png");
    // Rewritten when the icon changed (an update brought a new one).
    if std::fs::read(&path).ok().as_deref() != Some(crate::ICON_256) {
        std::fs::write(&path, crate::ICON_256).ok()?;
    }
    Some(path)
}

/// Unpackaged Win32 apps get toasts by registering an AppUserModelID; the
/// display name and icon here are what the toast shows.
#[cfg(windows)]
fn register_aumid(icon: Option<&std::path::Path>) {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let res = (|| -> std::io::Result<()> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?;
        key.set_value("DisplayName", &"RemoteSync")?;
        if let Some(icon) = icon {
            key.set_value("IconUri", &icon.to_string_lossy().to_string())?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        log::warn!("registering AppUserModelID: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a click does survives the trip through the notification.
    #[test]
    fn a_click_goes_where_it_was_sent() {
        let back = |a: Action| format!("{:?}", Action::decode(&a.encode()));
        for a in [
            Action::Show,
            Action::Chat("peer".into()),
            Action::Transfers,
            Action::Reveal("/home/a/Downloads/One & two.pdf".into()),
        ] {
            assert_eq!(back(a.clone()), format!("{a:?}"));
        }
    }
}
