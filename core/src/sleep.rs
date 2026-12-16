//! This computer going to sleep and waking up (see
//! `remotesync_input::power`): the other devices are told, so they show it
//! asleep rather than online-but-unreachable, don't hand it the keyboard
//! and mouse, and don't wait on connections to it. Asleep, it also gives
//! back any keyboard and mouse input that's on it and drops its links; a
//! dark wake (macOS) reconnecting to the server keeps saying "asleep".

use std::sync::Arc;
use std::sync::atomic::Ordering;

use remotesync_coord::proto::ClientMsg;
use remotesync_input::power::Power;

use crate::node::Node;

impl Node {
    /// Starts following sleep and wake (the app and the daemon).
    pub fn watch_power(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let on = Arc::new(move |p: Power| {
            if let Some(node) = me.upgrade() {
                node.set_asleep(p == Power::Sleep);
            }
        });
        if let Err(e) = remotesync_input::power::watch(on) {
            log::info!("sleep and wake not followed: {e:#}");
        }
    }

    /// Whether this computer is asleep, as far as RemoteSync knows.
    pub fn is_asleep(&self) -> bool {
        self.asleep.load(Ordering::Relaxed)
    }

    /// Going to sleep (`true`) or awake again: tells the server (and so
    /// the other devices), and pauses or resumes keyboard and mouse
    /// sharing.
    pub fn set_asleep(&self, asleep: bool) {
        if self.asleep.swap(asleep, Ordering::Relaxed) == asleep {
            return;
        }
        log::info!("{}", if asleep { "going to sleep" } else { "awake" });
        if let Err(e) = self.send_server(ClientMsg::Sleeping { asleep }) {
            log::debug!("telling the server: {e:#}");
        }
        self.pause_keyboard_mouse(asleep);
        if asleep {
            self.drop_punched();
        } else if let Some(node) = self.me.upgrade() {
            // Awake: a fresh UDP socket (a Mac's stopped answering new
            // connections after sleep), and found and findable on the LAN
            // again at once.
            node.reopen_quic();
            crate::discovery::refresh(&node);
        }
        self.notify();
    }
}
