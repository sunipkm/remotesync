//! `remotesync tui`: the user's running RemoteSync in a terminal, for
//! computers without a desktop (and SSH sessions). Another front end of the
//! engine (see [`crate::api`]), like the app: it follows the state over the
//! control socket and acts through the engine's commands.
//!
//! Four tabs: Devices (browse one, pull, send), Transfers, Offers (files
//! people want to send), and Chats.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::client::Remote;
use crate::api::events::Update;
use crate::fsutil::{human_bytes, human_duration, human_rate};

const DIM: Color = Color::Indexed(244);
const ACCENT: Color = Color::Cyan;
/// How often the state is asked for when the running RemoteSync doesn't
/// stream it (the app, rather than the daemon).
const POLL: Duration = Duration::from_millis(700);

// ───────────────────────────── the state ─────────────────────────────

/// What the TUI shows of the engine's state (`api::dto::Snapshot`, as JSON).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct View {
    me: Me,
    settings: SettingsView,
    peers: Vec<PeerView>,
    transfers: Vec<TransferView>,
    prompts: Vec<PromptView>,
    chats: Vec<ChatView>,
    people: Vec<PersonView>,
    account: AccountView,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Me {
    name: String,
    short_id: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SettingsView {
    download_dir: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PeerView {
    id: String,
    short_id: String,
    name: String,
    online: bool,
    lan: bool,
    contact: bool,
    person: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct TransferView {
    id: u64,
    direction: String,
    peer: String,
    label: String,
    state: String,
    message: Option<String>,
    fraction: f64,
    done_bytes: u64,
    total_bytes: u64,
    rate: Option<f64>,
    eta_secs: Option<f64>,
    can_resume: bool,
    can_discard: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PromptView {
    id: u64,
    peer_name: String,
    items: Vec<String>,
    total_files: u64,
    total_bytes: u64,
    default_dest: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ChatView {
    peer: String,
    unread: u64,
    last: Option<LastView>,
}

#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LastView {
    preview: String,
    ts: i64,
    outgoing: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PersonView {
    id: String,
    name: String,
    devices: Vec<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AccountView {
    status: String,
    login: Option<String>,
    id: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct MessageView {
    id: String,
    ts: i64,
    outgoing: bool,
    text: Option<String>,
    file: Option<FileView>,
    status: String,
    error: Option<String>,
    progress: Option<f64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct FileView {
    name: String,
    size: u64,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct EntryView {
    name: String,
    is_dir: bool,
    size: u64,
    hidden: bool,
}

impl View {
    fn peer(&self, id: &str) -> Option<&PeerView> {
        self.peers.iter().find(|p| p.id == id)
    }

    /// A conversation's name: a device's, or `@login` for a person.
    fn chat_name(&self, conv: &str) -> String {
        if let Some(id) = conv.strip_prefix("person:") {
            return self
                .people
                .iter()
                .find(|p| p.id == id)
                .map(|p| format!("@{}", p.name))
                .unwrap_or_else(|| conv.to_string());
        }
        self.peer(conv)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| conv.chars().take(9).collect())
    }

    /// Devices in the order shown: this account's, then each collaborator's.
    /// A collaborator's devices that let this one in nowhere have no name
    /// here: one row, the most reachable of them, stands for their person.
    fn devices(&self) -> Vec<&PeerView> {
        let mut own: Vec<&PeerView> = self.peers.iter().filter(|p| !p.contact).collect();
        let mut others: Vec<&PeerView> = self
            .peers
            .iter()
            .filter(|p| p.contact && !p.name.is_empty())
            .collect();
        let mut unnamed: Vec<&PeerView> = self
            .peers
            .iter()
            .filter(|p| p.contact && p.name.is_empty())
            .collect();
        unnamed.sort_by_key(|p| (!p.lan, !p.online));
        let mut people = std::collections::HashSet::new();
        others.extend(
            unnamed
                .into_iter()
                .filter(|p| people.insert(p.person.clone())),
        );
        own.sort_by_key(|p| p.name.to_lowercase());
        others.sort_by_key(|p| (p.person.clone(), p.name.to_lowercase()));
        own.extend(others);
        own
    }

    fn person_name(&self, id: &str) -> Option<&str> {
        self.people
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.as_str())
    }
}

// ───────────────────────────── the screen's state ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Devices,
    Transfers,
    Offers,
    Chats,
}

const TABS: [(Tab, &str); 4] = [
    (Tab::Devices, "Devices"),
    (Tab::Transfers, "Transfers"),
    (Tab::Offers, "Offers"),
    (Tab::Chats, "Chats"),
];

/// A device's files, being browsed.
struct Browse {
    peer: String,
    name: String,
    path: String,
    entries: Option<Result<Vec<EntryView>, String>>,
    sel: usize,
    /// Full paths picked to pull.
    picked: BTreeSet<String>,
}

/// A line being typed, and what it's for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum For {
    /// A local path to send to this device.
    Send(String),
    /// Where to put these paths from this device.
    Pull { peer: String, paths: Vec<String> },
    /// Where to put the files of this offer.
    Accept(u64),
}

struct Input {
    what: For,
    label: String,
    text: String,
}

/// What to do with a command's answer.
#[derive(Debug, Clone)]
enum Then {
    /// Say this when it worked (the error otherwise).
    Note(String),
    Listing {
        peer: String,
        path: String,
    },
    Messages(String),
}

#[derive(Debug, Clone)]
enum Act {
    Call {
        cmd: &'static str,
        args: Value,
        then: Then,
    },
    Quit,
}

fn call(cmd: &'static str, args: Value, then: Then) -> Act {
    Act::Call { cmd, args, then }
}

fn note(s: impl Into<String>) -> Then {
    Then::Note(s.into())
}

/// Where the last frame put what a click can hit.
#[derive(Debug, Default)]
struct Hits {
    /// Each tab's columns on the top line.
    tabs: Vec<(u16, u16, Tab)>,
    list: Option<ListHit>,
}

/// The list shown: its rows' lines, the first one shown, and its length.
#[derive(Debug, Clone, Copy)]
struct ListHit {
    top: u16,
    bottom: u16,
    offset: usize,
    /// Lines per row.
    row: u16,
    len: usize,
}

/// Two clicks on a row within this: open it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

struct Ui {
    view: View,
    /// Whether the running RemoteSync is there.
    linked: bool,
    tab: Tab,
    dev: usize,
    browse: Option<Browse>,
    xfer: usize,
    offer: usize,
    chat: usize,
    /// The conversation open, its messages, and its last message when they
    /// were fetched (fetched again when it changes).
    open: Option<String>,
    messages: Vec<MessageView>,
    seen_last: Option<LastView>,
    /// The chat line being typed (with a conversation open).
    line: String,
    input: Option<Input>,
    /// Asked before doing: (question, what to do on yes).
    confirm: Option<(String, Act)>,
    note: Option<(bool, String, Instant)>,
    prompts_seen: HashSet<u64>,
    hits: RefCell<Hits>,
    /// The row last clicked, and when (for double clicks).
    clicked: Option<(Tab, usize, Instant)>,
    /// A new offer arrived: ring the terminal's bell.
    bell: bool,
}

impl Ui {
    fn new() -> Ui {
        Ui {
            view: View::default(),
            linked: false,
            tab: Tab::Devices,
            dev: 0,
            browse: None,
            xfer: 0,
            offer: 0,
            chat: 0,
            open: None,
            messages: Vec::new(),
            seen_last: None,
            line: String::new(),
            input: None,
            confirm: None,
            note: None,
            prompts_seen: HashSet::new(),
            bell: false,
            hits: RefCell::new(Hits::default()),
            clicked: None,
        }
    }

    fn say(&mut self, ok: bool, s: impl Into<String>) {
        self.note = Some((ok, s.into(), Instant::now()));
    }

    /// A fresh state: what changed that needs doing.
    fn on_state(&mut self, state: Value) -> Vec<Act> {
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

    fn on_update(&mut self, u: Update) -> Vec<Act> {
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

    fn on_done(&mut self, then: Then, r: Result<Value, String>) {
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
    fn on_failed_listing(&mut self, peer: &str, path: &str, e: String) {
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
    fn chats(&self) -> Vec<&ChatView> {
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

    fn open_chat(&mut self, conv: String) -> Vec<Act> {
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

    fn list(&mut self) -> Vec<Act> {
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

    // ───────────────────────────── keys ─────────────────────────────

    fn on_key(&mut self, k: KeyEvent) -> Vec<Act> {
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
    fn on_mouse(&mut self, m: MouseEvent) -> Vec<Act> {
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
                let what = if paths.len() == 1 {
                    paths[0].rsplit('/').next().unwrap_or_default().to_string()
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
fn local_path(typed: &str) -> String {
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
    TABS[(i + by) % TABS.len()].0
}

// ───────────────────────────── drawing ─────────────────────────────

fn draw(f: &mut Frame, ui: &Ui) {
    let [top, main, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());

    *ui.hits.borrow_mut() = Hits::default();
    // Tabs, and who's here.
    let mut spans: Vec<Span> = Vec::new();
    let mut x: u16 = top.x;
    for (i, (t, name)) in TABS.iter().enumerate() {
        let count = match t {
            Tab::Offers if !ui.view.prompts.is_empty() => format!(" {}", ui.view.prompts.len()),
            Tab::Chats => {
                let n: u64 = ui.view.chats.iter().map(|c| c.unread).sum();
                if n > 0 {
                    format!(" {n}")
                } else {
                    String::new()
                }
            }
            Tab::Transfers => {
                let n = ui
                    .view
                    .transfers
                    .iter()
                    .filter(|t| t.state == "running" || t.state == "waiting")
                    .count();
                if n > 0 {
                    format!(" {n}")
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        let style = if *t == ui.tab {
            Style::new()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let label = format!(" {} {name}{count} ", i + 1);
        let w = label.chars().count() as u16;
        ui.hits.borrow_mut().tabs.push((x, x + w, *t));
        x += w;
        spans.push(Span::styled(label, style));
    }
    let who = if !ui.linked {
        "connecting…".to_string()
    } else {
        let acct = match (&ui.view.account.login, ui.view.account.status.as_str()) {
            (Some(l), "online") => format!(" · @{l}"),
            (Some(l), s) => format!(" · @{l} ({s})"),
            (None, _) => " · not signed in".to_string(),
        };
        format!("{} {}{acct}", ui.view.me.name, ui.view.me.short_id)
    };
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = (top.width as usize).saturating_sub(used + who.chars().count() + 1);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(who, Style::new().fg(DIM)));
    f.render_widget(Paragraph::new(Line::from(spans)), top);

    match ui.tab {
        Tab::Devices => match &ui.browse {
            Some(b) => draw_browse(f, main, b, &ui.hits),
            None => draw_devices(f, main, ui),
        },
        Tab::Transfers => draw_transfers(f, main, ui),
        Tab::Offers => draw_offers(f, main, ui),
        Tab::Chats => match &ui.open {
            Some(conv) => draw_chat(f, main, ui, conv),
            None => draw_chats(f, main, ui),
        },
    }

    // The bottom line: a note, or the keys.
    let line = match &ui.note {
        Some((ok, s, at)) if at.elapsed() < Duration::from_secs(6) => Line::from(Span::styled(
            s.clone(),
            Style::new().fg(if *ok { Color::Green } else { Color::Red }),
        )),
        _ => Line::from(Span::styled(keys_help(ui), Style::new().fg(DIM))),
    };
    f.render_widget(Paragraph::new(line), bottom);

    if let Some(input) = &ui.input {
        let area = popup(f.area(), 4);
        f.render_widget(Clear, area);
        let p = Paragraph::new(vec![
            Line::from(format!("{}▏", input.text)),
            Line::from(Span::styled(
                "Enter: go · Esc: cancel",
                Style::new().fg(DIM),
            )),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(input.label.clone()),
        );
        f.render_widget(p, area);
    }
    if let Some((q, _)) = &ui.confirm {
        let area = popup(f.area(), 3);
        f.render_widget(Clear, area);
        let p = Paragraph::new(Line::from(vec![
            Span::raw(q.clone()),
            Span::styled("  y / n", Style::new().fg(DIM)),
        ]))
        .block(Block::default().borders(Borders::ALL));
        f.render_widget(p, area);
    }
}

fn keys_help(ui: &Ui) -> String {
    let tabs = "1-4 tabs · q quit";
    match ui.tab {
        Tab::Devices if ui.browse.is_some() => {
            "Enter open · Backspace up · Space pick · p get · r reload · Esc back".into()
        }
        Tab::Devices => format!("Enter browse · s send · m message · {tabs}"),
        Tab::Transfers => format!("c cancel · r resume · d delete · x clear finished · {tabs}"),
        Tab::Offers => format!("a accept · t accept into… · r decline · {tabs}"),
        Tab::Chats if ui.open.is_some() => {
            "Enter send · /file PATH · /accept · /decline · Esc back".into()
        }
        Tab::Chats => format!("Enter open · {tabs}"),
    }
}

fn popup(area: Rect, height: u16) -> Rect {
    let width = area.width.saturating_sub(4).min(80);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height: height.min(area.height),
    }
}

fn block(title: impl Into<String>) -> Block<'static> {
    Block::default().borders(Borders::TOP).title(Span::styled(
        title.into(),
        Style::new().add_modifier(Modifier::BOLD),
    ))
}

fn selected() -> Style {
    Style::new()
        .bg(Color::Indexed(237))
        .add_modifier(Modifier::BOLD)
}

fn draw_devices(f: &mut Frame, area: Rect, ui: &Ui) {
    let devices = ui.view.devices();
    if devices.is_empty() {
        let msg = if ui.view.account.login.is_none() {
            "Not signed in. Run remotesync login SERVER (see remotesync login --help)."
        } else {
            "No other devices yet"
        };
        f.render_widget(Paragraph::new(msg).block(block("Devices")), area);
        return;
    }
    let rows: Vec<Row> = devices
        .iter()
        .map(|p| {
            let whose = match (&p.person, p.contact) {
                (Some(id), true) => format!("@{}", ui.view.person_name(id).unwrap_or("?")),
                _ => "yours".into(),
            };
            let (state, color) = if p.lan {
                ("on this network", Color::Green)
            } else if p.online {
                ("online", Color::Green)
            } else {
                ("offline", DIM)
            };
            let (name, short_id) = if p.name.is_empty() {
                ("their devices".to_string(), String::new())
            } else {
                (p.name.clone(), p.short_id.clone())
            };
            Row::new(vec![
                Cell::from(name),
                Cell::from(short_id).style(Style::new().fg(DIM)),
                Cell::from(whose),
                Cell::from(state).style(Style::new().fg(color)),
            ])
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Fill(2),
            Constraint::Length(10),
            Constraint::Fill(1),
            Constraint::Length(16),
        ],
    )
    .block(block("Devices"))
    .row_highlight_style(selected());
    let mut st = TableState::default().with_selected(Some(ui.dev));
    f.render_stateful_widget(t, area, &mut st);
    record(&ui.hits, area, st.offset(), 1, devices.len());
}

/// Notes where a list was drawn (rows of `row` lines, below a top border).
fn record(hits: &RefCell<Hits>, area: Rect, offset: usize, row: u16, len: usize) {
    hits.borrow_mut().list = Some(ListHit {
        top: area.y + 1,
        bottom: area.y + area.height,
        offset,
        row,
        len,
    });
}

fn draw_browse(f: &mut Frame, area: Rect, b: &Browse, hits: &RefCell<Hits>) {
    let title = format!(
        "{} : /{}{}",
        b.name,
        b.path,
        if b.picked.is_empty() {
            String::new()
        } else {
            format!("   ({} picked)", b.picked.len())
        }
    );
    let entries = match &b.entries {
        None => {
            f.render_widget(Paragraph::new("Loading…").block(block(title)), area);
            return;
        }
        Some(Err(e)) => {
            f.render_widget(
                Paragraph::new(e.clone())
                    .style(Style::new().fg(Color::Red))
                    .block(block(title)),
                area,
            );
            return;
        }
        Some(Ok(e)) => e,
    };
    let items: Vec<ListItem> = entries
        .iter()
        .map(|e| {
            let full = if b.path.is_empty() {
                e.name.clone()
            } else {
                format!("{}/{}", b.path, e.name)
            };
            let mark = if b.picked.contains(&full) {
                "✓ "
            } else {
                "  "
            };
            let size = if e.is_dir {
                String::new()
            } else {
                human_bytes(e.size)
            };
            let name = if e.is_dir {
                format!("{}/", e.name)
            } else {
                e.name.clone()
            };
            ListItem::new(Line::from(vec![
                Span::styled(mark, Style::new().fg(Color::Green)),
                Span::styled(
                    name,
                    if e.is_dir {
                        Style::new().fg(ACCENT)
                    } else {
                        Style::new()
                    },
                ),
                Span::styled(format!("  {size}"), Style::new().fg(DIM)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(block(title))
        .highlight_style(selected());
    let mut st = ListState::default().with_selected(Some(b.sel));
    f.render_stateful_widget(list, area, &mut st);
    record(hits, area, st.offset(), 1, entries.len());
}

fn draw_transfers(f: &mut Frame, area: Rect, ui: &Ui) {
    if ui.view.transfers.is_empty() {
        f.render_widget(
            Paragraph::new("No transfers").block(block("Transfers")),
            area,
        );
        return;
    }
    let rows: Vec<Row> = ui
        .view
        .transfers
        .iter()
        .map(|t| {
            let arrow = if t.direction == "outgoing" {
                "→"
            } else {
                "←"
            };
            let (state, color) = match t.state.as_str() {
                "running" => {
                    let rate = t.rate.map(human_rate).unwrap_or_default();
                    let eta = t
                        .eta_secs
                        .map(|s| {
                            format!(
                                " · {} left",
                                human_duration(Duration::from_secs_f64(s.max(0.0)))
                            )
                        })
                        .unwrap_or_default();
                    (
                        format!(
                            "{} {:>3.0}% {} of {} {rate}{eta}",
                            bar(t.fraction, 12),
                            t.fraction * 100.0,
                            human_bytes(t.done_bytes),
                            human_bytes(t.total_bytes)
                        ),
                        ACCENT,
                    )
                }
                "waiting" => (
                    t.message.clone().unwrap_or_else(|| "waiting".into()),
                    Color::Yellow,
                ),
                "done" => (
                    format!("done · {}", human_bytes(t.total_bytes)),
                    Color::Green,
                ),
                _ => (
                    format!("failed: {}", t.message.clone().unwrap_or_default()),
                    Color::Red,
                ),
            };
            Row::new(vec![
                Cell::from(format!("{arrow} {}", t.peer)),
                Cell::from(t.label.clone()),
                Cell::from(state).style(Style::new().fg(color)),
            ])
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Fill(1),
            Constraint::Fill(2),
            Constraint::Fill(3),
        ],
    )
    .block(block("Transfers"))
    .row_highlight_style(selected());
    let mut st = TableState::default().with_selected(Some(ui.xfer));
    f.render_stateful_widget(t, area, &mut st);
    record(&ui.hits, area, st.offset(), 1, ui.view.transfers.len());
}

fn bar(fraction: f64, width: usize) -> String {
    let full = ((fraction.clamp(0.0, 1.0)) * width as f64).round() as usize;
    format!(
        "{}{}",
        "█".repeat(full),
        "░".repeat(width - full.min(width))
    )
}

fn draw_offers(f: &mut Frame, area: Rect, ui: &Ui) {
    if ui.view.prompts.is_empty() {
        f.render_widget(Paragraph::new("No offers").block(block("Offers")), area);
        return;
    }
    let items: Vec<ListItem> = ui
        .view
        .prompts
        .iter()
        .map(|p| {
            let what = match p.items.as_slice() {
                [one] => one.clone(),
                [first, rest @ ..] => format!("{first} and {} more", rest.len()),
                [] => String::new(),
            };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        p.peer_name.clone(),
                        Style::new().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(" offers {what}")),
                ]),
                Line::from(Span::styled(
                    format!(
                        "   {} file{} · {} · into {}",
                        p.total_files,
                        if p.total_files == 1 { "" } else { "s" },
                        human_bytes(p.total_bytes),
                        p.default_dest
                    ),
                    Style::new().fg(DIM),
                )),
            ])
        })
        .collect();
    let list = List::new(items)
        .block(block("Offers"))
        .highlight_style(selected());
    let mut st = ListState::default().with_selected(Some(ui.offer));
    f.render_stateful_widget(list, area, &mut st);
    record(&ui.hits, area, st.offset(), 2, ui.view.prompts.len());
}

fn draw_chats(f: &mut Frame, area: Rect, ui: &Ui) {
    let chats = ui.chats();
    if chats.is_empty() {
        f.render_widget(
            Paragraph::new("No chats. Press m on a device (1) to start one.").block(block("Chats")),
            area,
        );
        return;
    }
    let items: Vec<ListItem> = chats
        .iter()
        .map(|c| {
            let name = ui.view.chat_name(&c.peer);
            let preview = c
                .last
                .as_ref()
                .map(|l| format!("{}{}", if l.outgoing { "You: " } else { "" }, l.preview))
                .unwrap_or_default();
            let unread = if c.unread > 0 {
                Span::styled(format!(" ({})", c.unread), Style::new().fg(ACCENT))
            } else {
                Span::raw("")
            };
            ListItem::new(Line::from(vec![
                Span::styled(name, Style::new().add_modifier(Modifier::BOLD)),
                unread,
                Span::styled(format!("  {preview}"), Style::new().fg(DIM)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(block("Chats"))
        .highlight_style(selected());
    let mut st = ListState::default().with_selected(Some(ui.chat));
    f.render_stateful_widget(list, area, &mut st);
    record(&ui.hits, area, st.offset(), 1, chats.len());
}

fn when(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn draw_chat(f: &mut Frame, area: Rect, ui: &Ui, conv: &str) {
    let [msgs, input] = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(area);
    let name = ui.view.chat_name(conv);
    let mut lines: Vec<Line> = Vec::new();
    for m in &ui.messages {
        let who = if m.outgoing {
            "You".to_string()
        } else {
            name.clone()
        };
        let body = match (&m.text, &m.file) {
            (Some(t), _) => t.clone(),
            (None, Some(file)) => format!("📎 {} ({})", file.name, human_bytes(file.size)),
            _ => String::new(),
        };
        let status = match m.status.as_str() {
            "failed" => format!(" [not delivered: {}]", m.error.clone().unwrap_or_default()),
            "offered" => " [offered: /accept or /decline]".into(),
            "awaiting" => " [waiting for acceptance]".into(),
            "declined" => " [declined]".into(),
            "receiving" | "sending" => m
                .progress
                .map(|p| format!(" [{:.0}%]", p * 100.0))
                .unwrap_or_default(),
            "read" if m.outgoing => " ✓✓".into(),
            "delivered" if m.outgoing => " ✓".into(),
            _ => String::new(),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", when(m.ts)), Style::new().fg(DIM)),
            Span::styled(
                format!("{who}: "),
                Style::new()
                    .fg(if m.outgoing { ACCENT } else { Color::Green })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(body),
            Span::styled(status, Style::new().fg(DIM)),
        ]));
    }
    // The newest at the bottom.
    let height = msgs.height.saturating_sub(1) as usize;
    let skip = lines.len().saturating_sub(height);
    let p = Paragraph::new(lines.split_off(skip))
        .wrap(Wrap { trim: false })
        .block(block(format!("Chat with {name}")));
    f.render_widget(p, msgs);
    let typed = Paragraph::new(Line::from(vec![
        Span::styled("> ", Style::new().fg(ACCENT)),
        Span::raw(format!("{}▏", ui.line)),
    ]))
    .block(Block::default().borders(Borders::TOP));
    f.render_widget(typed, input);
}

// ───────────────────────────── running it ─────────────────────────────

enum Got {
    Update(Update),
    Done(Then, Result<Value, String>),
    /// The running RemoteSync doesn't stream: ask for the state now and then.
    Poll,
    Gone,
}

/// `remotesync tui`.
pub fn run(home: &Path) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("the TUI requires a terminal");
    }
    if crate::api::client::running(home).is_none() {
        start_daemon(home)?;
    }
    let remote = Remote::new(home);
    let (tx, rx) = mpsc::channel::<Got>();
    {
        let (remote, tx) = (remote.clone(), tx.clone());
        std::thread::Builder::new()
            .name("tui-follow".into())
            .spawn(move || {
                let r = remote.subscribe(|u| {
                    let _ = tx.send(Got::Update(u));
                });
                let _ = tx.send(match r {
                    // The app (not a daemon) answers commands, not updates.
                    Err(e) if e.contains("not here") || e.contains("bad request") => Got::Poll,
                    _ => Got::Gone,
                });
            })?;
    }

    let mut term = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
    let mut ui = Ui::new();
    let mut polling: Option<Instant> = None;
    let res: Result<()> = (|| loop {
        term.draw(|f| draw(f, &ui))?;
        if std::mem::take(&mut ui.bell) {
            print!("\x07");
            let _ = std::io::stdout().flush();
        }
        let mut acts = Vec::new();
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => acts.extend(ui.on_key(k)),
                Event::Mouse(m) => acts.extend(ui.on_mouse(m)),
                _ => {}
            }
        }
        while let Ok(got) = rx.try_recv() {
            match got {
                Got::Update(u) => acts.extend(ui.on_update(u)),
                Got::Done(Then::Listing { peer, path }, Err(e)) => {
                    ui.on_failed_listing(&peer, &path, e)
                }
                Got::Done(then, r) => ui.on_done(then, r),
                Got::Poll => polling = Some(Instant::now() - POLL),
                Got::Gone => bail!("RemoteSync stopped"),
            }
        }
        if let Some(at) = polling
            && at.elapsed() >= POLL
        {
            polling = Some(Instant::now());
            let (remote, tx) = (remote.clone(), tx.clone());
            std::thread::spawn(move || {
                let got = match remote.call("get_state", Value::Null) {
                    Ok(state) => Got::Update(Update::State { state }),
                    Err(_) => Got::Gone,
                };
                let _ = tx.send(got);
            });
        }
        for act in acts {
            match act {
                Act::Quit => return Ok(()),
                Act::Call { cmd, args, then } => {
                    let (remote, tx) = (remote.clone(), tx.clone());
                    std::thread::spawn(move || {
                        let r = remote.call(cmd, args);
                        let _ = tx.send(Got::Done(then, r));
                    });
                }
            }
        }
    })();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    ratatui::restore();
    res
}

/// Nothing's running for this user: offer to start `remotesync daemon` in
/// the background (it keeps running after the TUI ends).
fn start_daemon(home: &Path) -> Result<()> {
    eprint!("RemoteSync is not running. Start it in the background (remotesync daemon)? [Y/n] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim().to_lowercase().starts_with('n') {
        bail!("RemoteSync is not running");
    }
    let exe = crate::fsutil::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        // Its own process group: Ctrl+C here doesn't stop it.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000);
    }
    cmd.spawn()?;
    for _ in 0..50 {
        if crate::api::client::running(home).is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("RemoteSync did not start. See remotesync daemon.")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn typed(ui: &mut Ui, s: &str) -> Vec<Act> {
        let mut acts = Vec::new();
        for c in s.chars() {
            acts.extend(ui.on_key(key(KeyCode::Char(c))));
        }
        acts
    }

    fn screen(ui: &Ui) -> String {
        let mut t = Terminal::new(TestBackend::new(110, 20)).unwrap();
        t.draw(|f| draw(f, ui)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn state() -> Value {
        json!({
            "me": { "name": "nas", "shortId": "AAAA-0001" },
            "settings": { "downloadDir": "/home/me/Downloads" },
            "peers": [
                { "id": "lap", "shortId": "BBBB-0002", "name": "laptop", "online": true, "lan": true,
                  "contact": false, "person": "1" },
                { "id": "bobpc", "shortId": "CCCC-0003", "name": "bob-pc", "online": false,
                  "lan": false, "contact": true, "person": "2" }
            ],
            "transfers": [
                { "id": 7, "direction": "outgoing", "peer": "laptop", "label": "photos",
                  "state": "running", "fraction": 0.5, "doneBytes": 500, "totalBytes": 1000,
                  "rate": 100.0, "etaSecs": 5.0, "canResume": false, "canDiscard": false }
            ],
            "prompts": [
                { "kind": "offer", "id": 3, "peerName": "bob-pc", "shortId": "CCCC-0003",
                  "items": ["report.pdf"], "totalFiles": 1, "totalBytes": 2048,
                  "defaultDest": "/home/me/Downloads" }
            ],
            "chats": [
                { "peer": "person:2", "unread": 2, "last": { "preview": "hi there", "ts": 1, "outgoing": false } }
            ],
            "people": [
                { "id": "1", "name": "me", "devices": ["lap"] },
                { "id": "2", "name": "bob", "devices": ["bobpc"] }
            ],
            "account": { "status": "online", "login": "me", "id": "1" },
            "log": [], "integrationInstalled": false, "autostart": false
        })
    }

    fn ui() -> Ui {
        let mut ui = Ui::new();
        let acts = ui.on_state(state());
        assert!(acts.is_empty());
        ui
    }

    #[test]
    fn shows_the_four_tabs() {
        let mut ui = ui();
        // A new offer rings once.
        assert!(std::mem::take(&mut ui.bell));
        let s = screen(&ui);
        assert!(
            s.contains("1 Devices") && s.contains("3 Offers 1") && s.contains("4 Chats 2"),
            "{s}"
        );
        assert!(s.contains("laptop") && s.contains("on this network"), "{s}");
        assert!(s.contains("bob-pc") && s.contains("@bob"), "{s}");
        ui.on_key(key(KeyCode::Char('2')));
        let s = screen(&ui);
        assert!(s.contains("photos") && s.contains("50%"), "{s}");
        ui.on_key(key(KeyCode::Char('3')));
        let s = screen(&ui);
        assert!(s.contains("bob-pc offers report.pdf"), "{s}");
        ui.on_key(key(KeyCode::Char('4')));
        let s = screen(&ui);
        assert!(s.contains("@bob") && s.contains("hi there"), "{s}");
    }

    #[test]
    fn browse_pick_and_pull() {
        let mut ui = ui();
        let acts = ui.on_key(key(KeyCode::Enter));
        assert!(matches!(
            &acts[..],
            [Act::Call {
                cmd: "list_dir",
                ..
            }]
        ));
        ui.on_done(
            Then::Listing {
                peer: "lap".into(),
                path: String::new(),
            },
            Ok(json!([
                { "name": "Docs", "isDir": true, "size": 0, "mtime": 0, "hidden": false },
                { "name": "a.txt", "isDir": false, "size": 10, "mtime": 0, "hidden": false },
                { "name": ".secret", "isDir": false, "size": 1, "mtime": 0, "hidden": true }
            ])),
        );
        let s = screen(&ui);
        assert!(
            s.contains("Docs/") && s.contains("a.txt") && !s.contains(".secret"),
            "{s}"
        );
        // Into a folder.
        let acts = ui.on_key(key(KeyCode::Enter));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "list_dir", args, .. }] if args["path"] == "Docs")
        );
        ui.on_key(key(KeyCode::Backspace));
        ui.on_done(
            Then::Listing { peer: "lap".into(), path: String::new() },
            Ok(json!([{ "name": "a.txt", "isDir": false, "size": 10, "mtime": 0, "hidden": false }])),
        );
        // Pick, then get it into the download folder.
        ui.on_key(key(KeyCode::Char(' ')));
        ui.on_key(key(KeyCode::Char('p')));
        assert!(screen(&ui).contains("/home/me/Downloads"));
        // Sent as the TUI makes it absolute (on Windows, on the current drive).
        let dest = local_path("/home/me/Downloads");
        let acts = ui.on_key(key(KeyCode::Enter));
        let [
            Act::Call {
                cmd: "pull", args, ..
            },
        ] = &acts[..]
        else {
            panic!("{acts:?}");
        };
        assert_eq!(args["paths"], json!(["a.txt"]));
        assert_eq!(args["dest"], dest);
    }

    #[test]
    fn offers_and_transfers_act() {
        let mut ui = ui();
        ui.on_key(key(KeyCode::Char('3')));
        let acts = ui.on_key(key(KeyCode::Char('a')));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "answer_prompt", args, .. }] if args["accept"] == true)
        );
        let acts = ui.on_key(key(KeyCode::Char('r')));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "answer_prompt", args, .. }] if args["accept"] == false)
        );
        ui.on_key(key(KeyCode::Char('2')));
        let acts = ui.on_key(key(KeyCode::Char('c')));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "cancel_transfer", args, .. }] if args["id"] == 7)
        );
    }

    #[test]
    fn chat_reads_and_sends() {
        let mut ui = ui();
        // m on a collaborator's device opens the chat with them.
        ui.on_key(key(KeyCode::Down));
        let acts = ui.on_key(key(KeyCode::Char('m')));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "chat_messages", args, .. }, _] if args["peer"] == "person:2")
        );
        ui.on_done(
            Then::Messages("person:2".into()),
            Ok(json!([
                { "id": "m1", "device": "bobpc", "ts": 1, "outgoing": false, "text": "hi there",
                  "file": null, "status": "received", "error": null, "progress": null, "rate": null },
                { "id": "m2", "device": "bobpc", "ts": 2, "outgoing": false, "text": null,
                  "file": { "name": "x.zip", "size": 99, "kind": "document", "available": false },
                  "status": "offered", "error": null, "progress": null, "rate": null }
            ])),
        );
        let s = screen(&ui);
        assert!(
            s.contains("Chat with @bob") && s.contains("hi there") && s.contains("x.zip"),
            "{s}"
        );
        // Typing goes to the line, even 'q' and digits.
        let none = typed(&mut ui, "q1 ok");
        assert!(none.is_empty());
        let acts = ui.on_key(key(KeyCode::Enter));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "chat_send_text", args, .. }] if args["text"] == "q1 ok")
        );
        typed(&mut ui, "/accept");
        let acts = ui.on_key(key(KeyCode::Enter));
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "chat_accept_file", args, .. }] if args["id"] == "m2")
        );
        // The conversation moving on fetches it again.
        let mut s = state();
        s["chats"][0]["last"]["ts"] = json!(5);
        let acts = ui.on_state(s);
        assert!(matches!(
            &acts[..],
            [
                Act::Call {
                    cmd: "chat_messages",
                    ..
                },
                _
            ]
        ));
        ui.on_key(key(KeyCode::Esc));
        assert!(ui.open.is_none());
    }

    fn click(ui: &mut Ui, column: u16, row: u16) -> Vec<Act> {
        ui.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn the_mouse_picks_tabs_and_rows() {
        let mut ui = ui();
        screen(&ui);
        // The second device: line 0 is the tabs, 1 the list's title.
        assert!(click(&mut ui, 5, 3).is_empty());
        assert_eq!(ui.dev, 1);
        // A click on another row, then on it again quickly: open it.
        click(&mut ui, 5, 2);
        let acts = click(&mut ui, 5, 2);
        assert!(
            matches!(&acts[..], [Act::Call { cmd: "list_dir", args, .. }] if args["peer"] == "lap")
        );
        // The right button goes back.
        ui.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert!(ui.browse.is_none());
        // A tab, by its label on the top line.
        screen(&ui);
        let (x, _, _) = ui.hits.borrow().tabs[3];
        click(&mut ui, x + 2, 0);
        assert_eq!(ui.tab, Tab::Chats);
        // Below the last row: nothing.
        screen(&ui);
        assert!(click(&mut ui, 5, 10).is_empty());
        // The wheel moves the selection.
        ui.tab = Tab::Devices;
        screen(&ui);
        ui.on_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 3,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(ui.dev, 1);
    }

    #[test]
    fn deleting_asks_first() {
        let mut ui = ui();
        let mut s = state();
        s["transfers"][0]["state"] = json!("failed");
        s["transfers"][0]["canDiscard"] = json!(true);
        ui.on_state(s);
        ui.on_key(key(KeyCode::Char('2')));
        assert!(ui.on_key(key(KeyCode::Char('d'))).is_empty());
        assert!(screen(&ui).contains("Delete what arrived of photos?"));
        let acts = ui.on_key(key(KeyCode::Char('y')));
        assert!(matches!(
            &acts[..],
            [Act::Call {
                cmd: "discard_transfer",
                ..
            }]
        ));
    }
}
