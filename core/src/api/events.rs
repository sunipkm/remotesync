//! What the engine tells front ends, as it happens: a fresh state when
//! something changed (and steadily while transfers run, so progress moves),
//! the UI events the app acts on (open a URL, show a chat, …), and the
//! prompts to announce. In-process, the app reads the node directly; a
//! daemon hands these to every subscribed front end (see [`Hub`]).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Locked;
use crate::node::{Node, PromptKind, UiEvent};

/// How often the hub looks for changes.
const TICK: Duration = Duration::from_millis(100);
/// UI events kept for a front end that isn't connected yet (e.g. the app
/// starting): the newest, at most this many.
const KEEP: usize = 64;

/// One thing for a front end.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Update {
    /// Everything on screen ([`super::dto::Snapshot`], as JSON).
    State { state: Value },
    /// Something for the app to do.
    Event { event: UiEvent },
    /// A chat message arrived (for a notification).
    Chat {
        peer: String,
        name: String,
        preview: String,
        /// Its conversation (`Config::convo_of`), and whether it is the
        /// account's own devices': for the notification settings.
        #[serde(default)]
        convo: String,
        #[serde(default)]
        own: bool,
    },
    /// A prompt that appeared (an incoming offer): what to notify with.
    Prompt {
        id: u64,
        title: String,
        body: String,
    },
}

/// A prompt's notification: title and body.
pub fn prompt_text(kind: &PromptKind) -> (String, String) {
    match kind {
        PromptKind::IncomingOffer {
            peer_name,
            items,
            total_bytes,
            ..
        } => (
            format!("{peer_name} wants to send you files"),
            format!(
                "{} item{} · {}",
                items.len(),
                if items.len() == 1 { "" } else { "s" },
                crate::fsutil::human_bytes(*total_bytes)
            ),
        ),
    }
}

/// A chat's sender and last message, for a notification.
pub fn chat_text(node: &Node, peer: &str) -> (String, String) {
    let name = node.device_name(peer).unwrap_or_default();
    let preview = node
        .chat
        .locked()
        .last(peer)
        .map(|m| m.preview())
        .unwrap_or_default();
    (name, preview)
}

/// Starts the app in the background (menu bar), to be the daemon's window
/// and notify: macOS's background agent, through LaunchServices (not as
/// its child). Elsewhere the app starts with the session (autostart), and
/// a service can't start it there cleanly.
fn open_app() {
    #[cfg(target_os = "macos")]
    {
        log::info!("something needs the user: starting the app");
        let r = std::process::Command::new("/usr/bin/open")
            .args(["-g", "-b", crate::notify::APP_ID, "--args"])
            .arg(crate::autostart::BACKGROUND_ARG)
            .status();
        if let Err(e) = r {
            log::warn!("starting the app: {e}");
        }
    }
}

/// A daemon's fan-out to its front ends.
pub struct Hub {
    subscribers: Mutex<Vec<mpsc::Sender<Update>>>,
    dirty: AtomicBool,
}

impl Hub {
    /// Starts watching `node` (takes over its change notifier).
    pub fn start(node: Arc<Node>) -> Arc<Hub> {
        let hub = Arc::new(Hub {
            subscribers: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(true),
        });
        {
            let hub = Arc::downgrade(&hub);
            node.set_notifier(move |_| {
                if let Some(h) = hub.upgrade() {
                    h.dirty.store(true, Ordering::Relaxed);
                }
            });
        }
        let h = hub.clone();
        let started = std::thread::Builder::new()
            .name("front-ends".into())
            .spawn(move || h.run(&node));
        if let Err(e) = started {
            log::error!("front ends won't get updates: {e}");
        }
        hub
    }

    /// A front end connecting: what's on screen now, then every update.
    pub fn subscribe(&self) -> mpsc::Receiver<Update> {
        let (tx, rx) = mpsc::channel();
        self.subscribers.locked().push(tx);
        self.dirty.store(true, Ordering::Relaxed);
        rx
    }

    fn send(&self, u: &Update) {
        self.subscribers
            .locked()
            .retain(|s| s.send(u.clone()).is_ok());
    }

    fn run(&self, node: &Arc<Node>) {
        let mut seen: HashSet<u64> = HashSet::new();
        let mut tick: u64 = 0;
        let mut woke: Option<std::time::Instant> = None;
        loop {
            std::thread::sleep(TICK);
            tick += 1;
            let listening = !self.subscribers.locked().is_empty();
            if !listening {
                // Something only the user can answer (a device wants to
                // join, a new one signed in, an offer, a call): the app
                // shows it. A call rings once: the app opens at once.
                let (needs_user, ringing) = {
                    let q = node.ui_events.locked();
                    (
                        q.iter().any(|e| {
                            matches!(e, UiEvent::DeviceWaiting { .. } | UiEvent::NewDevice { .. })
                        }),
                        q.iter().any(|e| matches!(e, UiEvent::IncomingCall { .. })),
                    )
                };
                let needs_user =
                    needs_user || node.prompts.locked().iter().any(|p| !seen.contains(&p.id));
                // Not again while the app starts (a call: after 10 s).
                let since = woke.map(|t| t.elapsed());
                if (ringing && since.is_none_or(|e| e >= Duration::from_secs(10)))
                    || (needs_user && since.is_none_or(|e| e >= Duration::from_secs(60)))
                {
                    woke = Some(std::time::Instant::now());
                    open_app();
                }
                // Kept for whoever connects next (the newest).
                let mut q = node.ui_events.locked();
                let extra = q.len().saturating_sub(KEEP);
                q.drain(..extra);
                continue;
            }
            let busy = node.transfers.locked().iter().any(|t| !t.is_finished());
            if self.dirty.swap(false, Ordering::Relaxed) || (busy && tick.is_multiple_of(2)) {
                match serde_json::to_value(super::dto::snapshot(node)) {
                    Ok(state) => self.send(&Update::State { state }),
                    Err(e) => log::warn!("state for front ends: {e}"),
                }
            }
            let events: Vec<UiEvent> = std::mem::take(&mut *node.ui_events.locked());
            for event in events {
                let u = match event {
                    UiEvent::Chat(peer) => {
                        let (name, preview) = chat_text(node, &peer);
                        let (convo, own) = node.config.locked().convo_of(&peer);
                        Update::Chat {
                            peer,
                            name,
                            preview,
                            convo,
                            own,
                        }
                    }
                    event => Update::Event { event },
                };
                self.send(&u);
            }
            let prompts: Vec<(u64, PromptKind)> = node
                .prompts
                .locked()
                .iter()
                .map(|p| (p.id, p.kind.clone()))
                .collect();
            seen.retain(|id| prompts.iter().any(|(p, _)| p == id));
            for (id, kind) in prompts {
                if seen.insert(id) {
                    let (title, body) = prompt_text(&kind);
                    self.send(&Update::Prompt { id, title, body });
                }
            }
        }
    }
}
