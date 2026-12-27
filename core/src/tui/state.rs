//! Following the engine: its state, its updates, and the answers to commands.

use std::time::Instant;

use serde_json::{Value, json};

use super::view::{ChatView, EntryView, View};
use super::{Act, Tab, Then, Ui, call, note};
use crate::api::events::Update;

impl Ui {
    pub(super) fn say(&mut self, ok: bool, s: impl Into<String>) {
        self.note = Some((ok, s.into(), Instant::now()));
    }

    /// A fresh state: what changed that needs doing.
    pub(super) fn on_state(&mut self, state: Value) -> Vec<Act> {
        let view: View = match serde_json::from_value(state) {
            Ok(v) => v,
            Err(e) => {
                self.say(false, format!("state: {e}"));
                return Vec::new();
            }
        };
        self.linked = true;
        for p in &view.prompts {
            if self.prompts_seen.insert(p.id) {
                self.bell = true;
                self.note = Some((
                    true,
                    format!("{} offers files. See Offers (3).", p.peer_name),
                    Instant::now(),
                ));
            }
        }
        self.prompts_seen
            .retain(|id| view.prompts.iter().any(|p| p.id == *id));
        self.view = view;
        // The open conversation moved on: fetch it again (and it's read).
        let mut acts = Vec::new();
        if let Some(conv) = self.open.clone() {
            let last = self
                .view
                .chats
                .iter()
                .find(|c| c.peer == conv)
                .and_then(|c| c.last.clone());
            if last != self.seen_last {
                self.seen_last = last;
                acts.extend(self.fetch_chat(&conv));
            }
        }
        self.clamp();
        acts
    }

    pub(super) fn on_update(&mut self, u: Update) -> Vec<Act> {
        match u {
            Update::State { state } => self.on_state(state),
            Update::Chat {
                peer,
                name,
                preview,
                ..
            } => {
                let open = self.open.as_deref() == Some(peer.as_str())
                    || self.open.as_deref().is_some_and(|o| {
                        o.strip_prefix("person:").is_some_and(|id| {
                            self.view
                                .people
                                .iter()
                                .any(|p| p.id == id && p.devices.contains(&peer))
                        })
                    });
                if !open {
                    self.say(true, format!("{name}: {preview}"));
                }
                Vec::new()
            }
            Update::Event { .. } | Update::Prompt { .. } => Vec::new(),
        }
    }

    pub(super) fn on_done(&mut self, then: Then, r: Result<Value, String>) {
        match (then, r) {
            (_, Err(e)) => self.say(false, e),
            (Then::Note(s), Ok(_)) => {
                if !s.is_empty() {
                    self.say(true, s)
                }
            }
            (Then::Listing { peer, path }, Ok(v)) => {
                if let Some(b) = self.browse.as_mut()
                    && b.peer == peer
                    && b.path == path
                {
                    let mut entries: Vec<EntryView> = serde_json::from_value(v).unwrap_or_default();
                    entries.retain(|e| !e.hidden);
                    entries.sort_by_key(|e| (!e.is_dir, e.name.to_lowercase()));
                    b.entries = Some(Ok(entries));
                    b.sel = 0;
                }
            }
            (Then::Messages(conv), Ok(v)) => {
                if self.open.as_deref() == Some(conv.as_str()) {
                    self.messages = serde_json::from_value(v).unwrap_or_default();
                }
            }
        }
    }

    /// A listing failed: shown in the browser rather than as a note.
    pub(super) fn on_failed_listing(&mut self, peer: &str, path: &str, e: String) {
        if let Some(b) = self.browse.as_mut()
            && b.peer == peer
            && b.path == path
        {
            b.entries = Some(Err(e));
        }
    }

    fn clamp(&mut self) {
        let n = self.view.peers.len();
        self.dev = self.dev.min(n.saturating_sub(1));
        self.xfer = self.xfer.min(self.view.transfers.len().saturating_sub(1));
        self.offer = self.offer.min(self.view.prompts.len().saturating_sub(1));
        self.chat = self.chat.min(self.chats().len().saturating_sub(1));
    }

    /// Conversations in the order shown: newest first.
    pub(super) fn chats(&self) -> Vec<&ChatView> {
        let mut c: Vec<&ChatView> = self.view.chats.iter().collect();
        c.sort_by_key(|c| std::cmp::Reverse(c.last.as_ref().map(|l| l.ts).unwrap_or(0)));
        c
    }

    fn fetch_chat(&self, conv: &str) -> Vec<Act> {
        vec![
            call(
                "chat_messages",
                json!({ "peer": conv }),
                Then::Messages(conv.to_string()),
            ),
            call("chat_mark_read", json!({ "peer": conv }), note("")),
        ]
    }

    pub(super) fn open_chat(&mut self, conv: String) -> Vec<Act> {
        self.tab = Tab::Chats;
        self.messages.clear();
        self.line.clear();
        self.seen_last = self
            .view
            .chats
            .iter()
            .find(|c| c.peer == conv)
            .and_then(|c| c.last.clone());
        let acts = self.fetch_chat(&conv);
        self.open = Some(conv);
        acts
    }

    pub(super) fn list(&mut self) -> Vec<Act> {
        let Some(b) = self.browse.as_mut() else {
            return Vec::new();
        };
        b.entries = None;
        vec![call(
            "list_dir",
            json!({ "peer": b.peer, "path": b.path }),
            Then::Listing {
                peer: b.peer.clone(),
                path: b.path.clone(),
            },
        )]
    }
}
