//! Screens on while the desk is in use: someone working on one of a desk's
//! devices may be reading another's screen, so while any of them is used,
//! the others keep their displays on (see `remotesync_input::awake`).
//!
//! A device in use (its own input within the account's away time, 5
//! minutes unless changed: someone reading another screen touches
//! nothing for a while; or input crossing to or from it) says so to the desk's devices it's linked to
//! (local ones) every [`SAY_EVERY`], as a request of its own
//! ([`SERVICE`]): older devices just decline it. A device that heard so
//! within [`HOLD`] keeps its display on, unless *Let screens sleep* is on
//! there. A device kept on this way doesn't say it's in use itself.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use remotesync_core::Locked;
use remotesync_core::service::{Flow, Who};
use remotesync_core::transport::Reach;

use super::Kvm;

pub const SERVICE: &str = "remotesync.desk-in-use/1";
const SAY_EVERY: Duration = Duration::from_secs(30);
/// Heard this recently: the display stays on.
const HOLD: Duration = Duration::from_secs(75);
const CHECK_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct State {
    /// When a desk device last said it's in use.
    heard: std::sync::Mutex<Option<Instant>>,
    /// The display is held on now.
    held: AtomicBool,
}

impl Kvm {
    /// Answers the desk's "in use", and says it while this device is used.
    pub(crate) fn start_desk_awake(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.node
            .register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
                let me = me.clone();
                async move {
                    if let Some(node) = me.upgrade()
                        && node.desk_members().contains(&conn.peer_id)
                        && !node.disconnected_from(&conn.peer_id)
                    {
                        *node.kvm.awake.heard.locked() = Some(Instant::now());
                    }
                    drop(conn);
                }
            });
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("desk in use".into())
            .spawn(move || {
                let mut said: Option<Instant> = None;
                loop {
                    std::thread::sleep(CHECK_EVERY);
                    let Some(node) = me.upgrade() else { return };
                    node.desk_awake_tick(&mut said);
                }
            });
        if let Err(e) = spawned {
            log::info!("screens on at the desk: not followed ({e})");
        }
    }

    fn desk_awake_tick(self: &Arc<Self>, said: &mut Option<Instant>) {
        if self.node.is_asleep() {
            self.hold_display(false);
            return;
        }
        let crossing = {
            let s = self.kvm.status.locked();
            s.controlling.is_some() || s.controlled_by.is_some()
        };
        // Used within the away time: in use (until it would be away).
        let recent = Duration::from_secs(u64::from(self.node.away_minutes()) * 60);
        let used = crossing || crate::console::idle_for(recent) == Some(false);
        // In use, and not only because this holds the display on.
        let in_use = crossing || (used && !self.kvm.awake.held.load(Ordering::Relaxed));
        if in_use && said.is_none_or(|t| t.elapsed() >= SAY_EVERY) {
            *said = Some(Instant::now());
            let linked: Vec<String> = self
                .kvm
                .links
                .locked()
                .iter()
                .filter(|(_, l)| !l.tx.is_closed() && l.probe.reach() == Reach::Local)
                .map(|(d, _)| d.clone())
                .collect();
            for device in linked {
                if self.disconnected_from(&device) {
                    continue;
                }
                let node = self.clone();
                self.node.rt.spawn(async move {
                    if let Err(e) = node.node.open_service(&device, SERVICE, Flow::Any).await {
                        log::debug!("desk in use, to {device}: {e:#}");
                    }
                });
            }
        }
        let let_sleep = self.node.config.locked().keyboard_mouse.let_screens_sleep;
        let heard = self
            .kvm
            .awake
            .heard
            .locked()
            .is_some_and(|t| t.elapsed() < HOLD);
        self.hold_display(heard && !let_sleep);
    }

    /// The desk was disconnected: what was heard of it no longer holds the
    /// display on.
    pub(crate) fn release_desk_awake(&self) {
        *self.kvm.awake.heard.locked() = None;
        self.hold_display(false);
    }

    fn hold_display(&self, on: bool) {
        if self.kvm.awake.held.swap(on, Ordering::Relaxed) == on {
            return;
        }
        log::info!(
            "{}",
            if on {
                "screen on: the desk is in use"
            } else {
                "screen back on its own timer"
            }
        );
        crate::console::keep_awake(on);
    }
}
