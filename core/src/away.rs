//! Away: this computer's user hasn't used it for the account's away time
//! (5 minutes unless changed; the account server keeps it). The server
//! hears when that changes, and shows the account's devices, and the
//! person to their contacts, as active, away or offline.
//!
//! Used means input (its own, or another computer's keyboard and mouse
//! here), something keeping the display awake (a video playing), or this
//! computer's keyboard and mouse working another computer (see
//! `remotesync_input::idle`). Headless devices never say: there's no
//! one at them to be away.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_coord::proto::{AWAY_MINUTES, AWAY_MINUTES_MAX, ClientMsg};

use crate::Locked;
use crate::node::Node;

/// How often to look.
const CHECK_EVERY: Duration = Duration::from_secs(10);

/// Whether no one has used this computer for `threshold`.
fn idle_for(threshold: Duration) -> bool {
    crate::desktop::part().and_then(|p| p.idle_for(threshold)) == Some(true)
}

impl Node {
    /// Starts following whether this computer is in use (apps only).
    pub fn watch_away(self: &Arc<Self>) {
        if self.cli.load(Ordering::Relaxed) || crate::desktop::part().is_none() {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("away".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(CHECK_EVERY);
                    let Some(node) = me.upgrade() else {
                        return;
                    };
                    if node.is_asleep() {
                        continue;
                    }
                    let threshold = Duration::from_secs(u64::from(node.away_minutes()) * 60);
                    let idle = idle_for(threshold);
                    let sharing = {
                        let s = node.keyboard_mouse_status();
                        s.controlling.is_some() || s.controlled_by.is_some()
                    };
                    node.set_away(idle && !sharing);
                }
            });
        if let Err(e) = spawned {
            log::info!("away: not followed ({e})");
        }
    }

    /// Whether this computer's user is away, as far as RemoteSync knows.
    pub fn is_away(&self) -> bool {
        self.away.load(Ordering::Relaxed)
    }

    /// Away (`true`) or back: tells the server, and so the other devices
    /// and contacts.
    pub fn set_away(&self, away: bool) {
        if self.away.swap(away, Ordering::Relaxed) == away {
            return;
        }
        log::info!("{}", if away { "away" } else { "back" });
        if let Err(e) = self.send_server(ClientMsg::Away { away }) {
            log::debug!("telling the server: {e:#}");
        }
        self.notify();
    }

    /// The account's away time, in minutes.
    pub fn away_minutes(&self) -> u32 {
        self.account.locked().away_minutes.unwrap_or(AWAY_MINUTES)
    }

    /// Sets the account's away time (all its devices), in minutes.
    pub fn set_away_minutes(&self, minutes: u32) -> Result<()> {
        if !(1..=AWAY_MINUTES_MAX).contains(&minutes) {
            bail!("the away time is 1 to {AWAY_MINUTES_MAX} minutes");
        }
        if self.account.locked().away_minutes.is_none() {
            bail!("the server does not support an away time: update it");
        }
        self.send_server(ClientMsg::SetAwayMinutes { minutes })
    }
}

impl Node {
    /// Sets the account's display name, or clears it (`None`, or only
    /// spaces): then its GitHub profile name is shown, or its login.
    pub fn set_display_name(&self, name: Option<String>) -> Result<()> {
        use remotesync_coord::proto::NAME_MAX;
        if self.account.locked().names.is_none() {
            bail!("the server does not support display names: update it");
        }
        let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        if name.as_ref().is_some_and(|n| n.chars().count() > NAME_MAX) {
            bail!("a display name is at most {NAME_MAX} characters");
        }
        self.send_server(ClientMsg::SetName { name })
    }

    /// Do not disturb for `minutes` (others see the account busy), with an
    /// optional reason; or no longer (`None`).
    pub fn set_busy(&self, minutes: Option<u32>, reason: Option<String>) -> Result<()> {
        use remotesync_coord::proto::{BUSY_MAX_MS, BUSY_REASON_MAX};
        if !self.account.locked().busy_kept {
            bail!("the server does not support Do not disturb: update it");
        }
        let until_ms = match minutes {
            Some(m) => {
                let ms = i64::from(m) * 60_000;
                if ms <= 0 || ms > BUSY_MAX_MS {
                    bail!("Do not disturb lasts up to 24 hours");
                }
                Some(crate::chat::now_ms() + ms)
            }
            None => None,
        };
        let reason = reason
            .map(|r| r.trim().chars().take(BUSY_REASON_MAX).collect::<String>())
            .filter(|r| !r.is_empty());
        self.send_server(ClientMsg::SetBusy { until_ms, reason })
    }
}
