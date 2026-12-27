//! What keys and clicks do.

use std::collections::BTreeSet;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};

use super::view::PeerView;
use super::{Act, Browse, DOUBLE_CLICK, For, Input, TABS, Tab, Ui, call, note};

impl Ui {
    pub(super) fn on_key(&mut self, k: KeyEvent) -> Vec<Act> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return vec![Act::Quit];
        }
        if let Some((_, act)) = self.confirm.take() {
            return match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => vec![act],
                _ => Vec::new(),
            };
        }
        if self.input.is_some() {
            return self.on_input_key(k);
        }
        // Typing in an open conversation.
        if self.tab == Tab::Chats && self.open.is_some() {
            return self.on_chat_key(k);
        }
        match k.code {
            KeyCode::Char('q') => return vec![Act::Quit],
            KeyCode::Char('1') => self.tab = Tab::Devices,
            KeyCode::Char('2') => self.tab = Tab::Transfers,
            KeyCode::Char('3') => self.tab = Tab::Offers,
            KeyCode::Char('4') => self.tab = Tab::Chats,
            KeyCode::Tab => self.tab = next_tab(self.tab, 1),
            KeyCode::BackTab => self.tab = next_tab(self.tab, 3),
            _ => {
                return match self.tab {
                    Tab::Devices if self.browse.is_some() => self.on_browse_key(k),
                    Tab::Devices => self.on_devices_key(k),
                    Tab::Transfers => self.on_transfers_key(k),
                    Tab::Offers => self.on_offers_key(k),
                    Tab::Chats => self.on_chats_key(k),
                };
            }
        }
        Vec::new()
    }

    /// The selected row of the list shown.
    fn set_sel(&mut self, i: usize) {
        match self.tab {
            Tab::Devices => match self.browse.as_mut() {
                Some(b) => b.sel = i,
                None => self.dev = i,
            },
            Tab::Transfers => self.xfer = i,
            Tab::Offers => self.offer = i,
            Tab::Chats => self.chat = i,
        }
    }

    /// Clicks: a tab switches to it; a row selects it, twice opens it (as
    /// Enter); the wheel moves; the right button goes back (as Esc).
    pub(super) fn on_mouse(&mut self, m: MouseEvent) -> Vec<Act> {
        // A question or a line being typed: the keyboard's.
        if self.input.is_some() || self.confirm.is_some() {
            return Vec::new();
        }
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match m.kind {
            MouseEventKind::ScrollUp if self.open.is_none() => self.on_key(press(KeyCode::Up)),
            MouseEventKind::ScrollDown if self.open.is_none() => self.on_key(press(KeyCode::Down)),
            MouseEventKind::Down(MouseButton::Right) => {
                if self.tab == Tab::Devices && self.browse.is_some() {
                    self.on_key(press(KeyCode::Backspace))
                } else {
                    self.on_key(press(KeyCode::Esc))
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let (tab, list) = {
                    let hits = self.hits.borrow();
                    let tab = (m.row == 0)
                        .then(|| {
                            hits.tabs
                                .iter()
                                .find(|(a, b, _)| (*a..*b).contains(&m.column))
                                .map(|(_, _, t)| *t)
                        })
                        .flatten();
                    (tab, hits.list)
                };
                if let Some(t) = tab {
                    self.tab = t;
                    self.clicked = None;
                    return Vec::new();
                }
                let Some(l) = list.filter(|l| (l.top..l.bottom).contains(&m.row)) else {
                    return Vec::new();
                };
                let i = l.offset + ((m.row - l.top) / l.row.max(1)) as usize;
                if i >= l.len {
                    return Vec::new();
                }
                self.set_sel(i);
                let double = self.clicked.is_some_and(|(t, j, at)| {
                    t == self.tab && j == i && at.elapsed() < DOUBLE_CLICK
                });
                if double {
                    self.clicked = None;
                    return self.on_key(press(KeyCode::Enter));
                }
                self.clicked = Some((self.tab, i, Instant::now()));
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn on_input_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let Some(input) = self.input.as_mut() else {
            return Vec::new();
        };
        match k.code {
            KeyCode::Esc => self.input = None,
            KeyCode::Backspace => {
                input.text.pop();
            }
            KeyCode::Char(c)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                input.text.push(c)
            }
            KeyCode::Enter => {
                let Some(input) = self.input.take() else {
                    return Vec::new();
                };
                let text = input.text.trim().to_string();
                if text.is_empty() {
                    return Vec::new();
                }
                return match input.what {
                    For::Send(device) => {
                        let path = local_path(&text);
                        let name = self.view.chat_name(&device);
                        vec![call(
                            "send_files",
                            json!({ "target": { "device": device }, "paths": [path], "dest": null,
                                    "delete": false, "includeIgnored": false }),
                            note(format!("Sending to {name}. See Transfers (2).")),
                        )]
                    }
                    For::Pull { peer, paths } => {
                        let dest = local_path(&text);
                        if let Some(b) = self.browse.as_mut() {
                            b.picked.clear();
                        }
                        vec![call(
                            "pull",
                            json!({ "peer": peer, "paths": paths, "dest": dest,
                                    "delete": false, "includeIgnored": false }),
                            note("Getting the files. See Transfers (2)."),
                        )]
                    }
                    For::Accept(id) => {
                        let dest = local_path(&text);
                        vec![call(
                            "answer_prompt",
                            json!({ "id": id, "accept": true, "dest": dest }),
                            note("Accepted. See Transfers (2)."),
                        )]
                    }
                };
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_devices_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let devices: Vec<PeerView> = self.view.devices().into_iter().cloned().collect();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.dev = self.dev.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.dev = (self.dev + 1).min(devices.len().saturating_sub(1))
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(p) = devices.get(self.dev) else {
                    return Vec::new();
                };
                if p.contact {
                    self.say(
                        false,
                        "A collaborator's device supports only sending files and chat (s, m)",
                    );
                    return Vec::new();
                }
                self.browse = Some(Browse {
                    peer: p.id.clone(),
                    name: p.name.clone(),
                    path: String::new(),
                    entries: None,
                    sel: 0,
                    picked: BTreeSet::new(),
                });
                return self.list();
            }
            KeyCode::Char('s') => {
                if let Some(p) = devices.get(self.dev) {
                    self.input = Some(Input {
                        what: For::Send(p.id.clone()),
                        label: format!(
                            "Send to {}: a file or folder here",
                            match (&p.person, p.name.is_empty()) {
                                (Some(id), true) =>
                                    format!("@{}", self.view.person_name(id).unwrap_or("?")),
                                _ => p.name.clone(),
                            }
                        ),
                        text: String::new(),
                    });
                }
            }
            KeyCode::Char('m') => {
                if let Some(p) = devices.get(self.dev) {
                    // A collaborator's chat is with them, not one device.
                    let conv = match (&p.person, p.contact) {
                        (Some(person), true) => format!("person:{person}"),
                        _ => p.id.clone(),
                    };
                    return self.open_chat(conv);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_browse_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let download = self.view.settings.download_dir.clone();
        let Some(b) = self.browse.as_mut() else {
            return Vec::new();
        };
        let entries = match &b.entries {
            Some(Ok(e)) => e.clone(),
            _ => Vec::new(),
        };
        let full = |name: &str| {
            if b.path.is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", b.path)
            }
        };
        match k.code {
            KeyCode::Esc => self.browse = None,
            KeyCode::Up | KeyCode::Char('k') => b.sel = b.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                b.sel = (b.sel + 1).min(entries.len().saturating_sub(1))
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                if b.path.is_empty() {
                    self.browse = None;
                } else {
                    b.path = b
                        .path
                        .rsplit_once('/')
                        .map(|(up, _)| up.to_string())
                        .unwrap_or_default();
                    return self.list();
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(e) = entries.get(b.sel)
                    && e.is_dir
                {
                    b.path = full(&e.name);
                    return self.list();
                }
            }
            KeyCode::Char(' ') => {
                if let Some(e) = entries.get(b.sel) {
                    let p = full(&e.name);
                    if !b.picked.remove(&p) {
                        b.picked.insert(p);
                    }
                    b.sel = (b.sel + 1).min(entries.len().saturating_sub(1));
                }
            }
            KeyCode::Char('p') => {
                let paths: Vec<String> = if b.picked.is_empty() {
                    entries
                        .get(b.sel)
                        .map(|e| full(&e.name))
                        .into_iter()
                        .collect()
                } else {
                    b.picked.iter().cloned().collect()
                };
                if paths.is_empty() {
                    return Vec::new();
                }
                let what = if let [path] = paths.as_slice() {
                    path.rsplit('/').next().unwrap_or_default().to_string()
                } else {
                    format!("{} items", paths.len())
                };
                self.input = Some(Input {
                    what: For::Pull {
                        peer: b.peer.clone(),
                        paths,
                    },
                    label: format!("Get {what} from {} into", b.name),
                    text: download,
                });
            }
            KeyCode::Char('r') => return self.list(),
            _ => {}
        }
        Vec::new()
    }

    fn on_transfers_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let t = self.view.transfers.get(self.xfer).cloned();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.xfer = self.xfer.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.xfer = (self.xfer + 1).min(self.view.transfers.len().saturating_sub(1))
            }
            KeyCode::Char('c') => {
                if let Some(t) = t.filter(|t| t.state == "running" || t.state == "waiting") {
                    return vec![call(
                        "cancel_transfer",
                        json!({ "id": t.id }),
                        note("Cancelling"),
                    )];
                }
            }
            KeyCode::Char('r') => {
                if let Some(t) = t.filter(|t| t.can_resume) {
                    return vec![call(
                        "resume_transfer",
                        json!({ "id": t.id }),
                        note("Resuming"),
                    )];
                }
            }
            KeyCode::Char('d') => {
                if let Some(t) = t.filter(|t| t.can_discard) {
                    self.confirm = Some((
                        format!("Delete what arrived of {}?", t.label),
                        call("discard_transfer", json!({ "id": t.id }), note("Deleted")),
                    ));
                }
            }
            KeyCode::Char('x') => {
                return vec![call("clear_finished", Value::Null, note(""))];
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_offers_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let p = self.view.prompts.get(self.offer).cloned();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.offer = self.offer.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.offer = (self.offer + 1).min(self.view.prompts.len().saturating_sub(1))
            }
            KeyCode::Char('a') | KeyCode::Enter => {
                if let Some(p) = p {
                    return vec![call(
                        "answer_prompt",
                        json!({ "id": p.id, "accept": true, "dest": null }),
                        note(format!("Accepted, into {}", p.default_dest)),
                    )];
                }
            }
            KeyCode::Char('t') => {
                if let Some(p) = p {
                    self.input = Some(Input {
                        what: For::Accept(p.id),
                        label: format!("Accept from {} into", p.peer_name),
                        text: p.default_dest,
                    });
                }
            }
            KeyCode::Char('r') | KeyCode::Char('n') => {
                if let Some(p) = p {
                    return vec![call(
                        "answer_prompt",
                        json!({ "id": p.id, "accept": false, "dest": null }),
                        note("Declined"),
                    )];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_chats_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let n = self.chats().len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.chat = self.chat.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.chat = (self.chat + 1).min(n.saturating_sub(1))
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(c) = self.chats().get(self.chat).map(|c| c.peer.clone()) {
                    return self.open_chat(c);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// In an open conversation: a line to send; `/file PATH`, `/accept`,
    /// `/decline` (the newest file offered).
    fn on_chat_key(&mut self, k: KeyEvent) -> Vec<Act> {
        let Some(conv) = self.open.clone() else {
            return Vec::new();
        };
        match k.code {
            KeyCode::Esc => {
                self.open = None;
                self.messages.clear();
                self.line.clear();
            }
            KeyCode::Backspace => {
                self.line.pop();
            }
            KeyCode::Char(c)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.line.push(c)
            }
            KeyCode::Enter => {
                let line = std::mem::take(&mut self.line);
                let line = line.trim();
                if line.is_empty() {
                    return Vec::new();
                }
                if let Some(path) = line.strip_prefix("/file ") {
                    let path = local_path(path.trim());
                    return vec![call(
                        "chat_send_files",
                        json!({ "peer": conv, "paths": [path] }),
                        note(""),
                    )];
                }
                if line == "/accept" || line == "/decline" {
                    let accept = line == "/accept";
                    let Some(m) = self
                        .messages
                        .iter()
                        .rev()
                        .find(|m| !m.outgoing && m.status == "offered")
                    else {
                        self.say(false, "No file waiting for an answer");
                        return Vec::new();
                    };
                    let (cmd, done) = if accept {
                        ("chat_accept_file", "Downloading")
                    } else {
                        ("chat_decline_file", "Declined")
                    };
                    return vec![call(cmd, json!({ "peer": conv, "id": m.id }), note(done))];
                }
                return vec![call(
                    "chat_send_text",
                    json!({ "peer": conv, "text": line }),
                    note(""),
                )];
            }
            _ => {}
        }
        Vec::new()
    }
}

/// A path typed here, as the running RemoteSync needs it: `~` expanded,
/// relative to where the TUI runs.
pub(super) fn local_path(typed: &str) -> String {
    let p = match typed.strip_prefix("~/").or((typed == "~").then_some("")) {
        Some(rest) => dirs::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| typed.into()),
        None => std::path::PathBuf::from(typed),
    };
    std::path::absolute(&p).unwrap_or(p).display().to_string()
}

fn next_tab(t: Tab, by: usize) -> Tab {
    let i = TABS.iter().position(|(x, _)| *x == t).unwrap_or(0);
    TABS.get((i + by) % TABS.len()).map_or(t, |(x, _)| *x)
}
