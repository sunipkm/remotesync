//! `remotesync-server tui`: a terminal screen on the running server,
//! attached through the admin socket ([`crate::admin`]).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Sparkline, Table, TableState};
use std::cell::RefCell;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::admin::{AccountView, Request, Response, Snapshot, encode};

const DIM: Color = Color::Indexed(244);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Accounts,
    Online,
    Log,
    Stats,
    Bans,
    Orgs,
}

/// The tabs, in order (keys 1 to 6).
const TABS: [Tab; 6] = [
    Tab::Accounts,
    Tab::Online,
    Tab::Log,
    Tab::Stats,
    Tab::Bans,
    Tab::Orgs,
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    Revoke(u64, String),
    Delete(u64, String),
    Remove(String, String),
    Ban(u64, String),
    Unban(u64, String),
    /// (account, login, make it an Owner: true; no longer: false)
    Owner(u64, String, bool),
    /// An organization, by login.
    RemoveOrg(String),
}

/// Where the last frame put what a click can hit: each tab's columns on
/// the top line, and the table's rows (first line, end, first row shown,
/// how many).
#[derive(Debug, Default)]
struct Hits {
    tabs: Vec<(u16, u16, usize)>,
    rows: Option<(u16, u16, usize, usize)>,
}

/// Two clicks on a row within this: open it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

struct Ui {
    snap: Snapshot,
    tab: Tab,
    /// The account whose devices are shown.
    open: Option<u64>,
    sel: usize,
    /// Account row to return to.
    back: usize,
    /// Log lines scrolled up from the bottom.
    scroll: usize,
    ask: Option<Ask>,
    /// The login of an organization to add, being typed.
    typing: Option<String>,
    note: Option<(bool, String, Instant)>,
    hits: RefCell<Hits>,
    /// The row last clicked, and when (for double clicks).
    clicked: Option<(Tab, usize, Instant)>,
}

enum Act {
    Send(Request),
    Quit,
}

impl Ui {
    fn new() -> Ui {
        Ui {
            snap: Snapshot::default(),
            tab: Tab::Accounts,
            open: None,
            sel: 0,
            back: 0,
            scroll: 0,
            ask: None,
            typing: None,
            note: None,
            hits: RefCell::new(Hits::default()),
            clicked: None,
        }
    }

    fn account(&self) -> Option<&AccountView> {
        let id = self.open?;
        self.snap.accounts.iter().find(|a| a.id == id)
    }

    fn rows(&self) -> usize {
        match (self.tab, self.account()) {
            (Tab::Accounts, Some(a)) => a.devices.len(),
            (Tab::Accounts, None) => self.snap.accounts.len(),
            (Tab::Online, _) => self.snap.connections.len(),
            (Tab::Log, _) => self.snap.log.len(),
            (Tab::Stats, _) => 0,
            (Tab::Bans, _) => self.snap.bans.len(),
            (Tab::Orgs, _) => self.snap.orgs.len(),
        }
    }

    fn on_response(&mut self, r: Response) {
        match r {
            Response::Snapshot(s) => {
                self.snap = s;
                if self.open.is_some() && self.account().is_none() {
                    self.open = None;
                    self.sel = self.back;
                }
                self.sel = self.sel.min(self.rows().saturating_sub(1));
            }
            Response::Done { ok, message } => self.note = Some((ok, message, Instant::now())),
        }
    }

    fn on_key(&mut self, k: KeyEvent) -> Option<Act> {
        if let Some(ask) = self.ask.take() {
            if k.code != KeyCode::Char('y') {
                return None;
            }
            return Some(Act::Send(match ask {
                Ask::Revoke(account, _) => Request::RevokeAccount { account },
                Ask::Delete(account, _) => Request::DeleteAccount { account },
                Ask::Remove(key, _) => Request::RemoveDevice { key },
                Ask::Ban(account, _) => Request::Ban { account },
                Ask::Unban(account, _) => Request::Unban { account },
                Ask::Owner(account, _, owner) => Request::SetOwner { account, owner },
                Ask::RemoveOrg(login) => Request::RemoveOrg { login },
            }));
        }
        if let Some(mut text) = self.typing.take() {
            match k.code {
                KeyCode::Enter => {
                    let login = text.trim().trim_start_matches('@').to_string();
                    if !login.is_empty() {
                        return Some(Act::Send(Request::AddOrg { login }));
                    }
                }
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    text.pop();
                    self.typing = Some(text);
                }
                // GitHub logins: letters, digits and hyphens, at most 39.
                KeyCode::Char(c) if (c.is_ascii_alphanumeric() || c == '-') && text.len() < 39 => {
                    text.push(c);
                    self.typing = Some(text);
                }
                _ => self.typing = Some(text),
            }
            return None;
        }
        let n = self.rows();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => return Some(Act::Quit),
            KeyCode::Char('q') => return Some(Act::Quit),
            KeyCode::Esc if self.open.is_some() => {
                self.open = None;
                self.sel = self.back;
            }
            KeyCode::Esc => return Some(Act::Quit),
            KeyCode::Tab | KeyCode::BackTab => {
                let i = TABS.iter().position(|t| *t == self.tab).unwrap_or(0);
                let step = if k.code == KeyCode::Tab {
                    1
                } else {
                    TABS.len() - 1
                };
                self.tab = TABS
                    .get((i + step) % TABS.len())
                    .copied()
                    .unwrap_or(Tab::Accounts);
                self.sel = 0;
                self.scroll = 0;
            }
            KeyCode::Char(c @ '1'..='6') => {
                let tab = TABS
                    .get(usize::from(c as u8 - b'1'))
                    .copied()
                    .unwrap_or(Tab::Accounts);
                if tab != self.tab {
                    self.tab = tab;
                    self.sel = 0;
                    self.scroll = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == Tab::Log => {
                self.scroll = (self.scroll + 1).min(n.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') if self.tab == Tab::Log => {
                self.scroll = self.scroll.saturating_sub(1)
            }
            KeyCode::End | KeyCode::Char('G') if self.tab == Tab::Log => self.scroll = 0,
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(n.saturating_sub(1))
            }
            KeyCode::Home | KeyCode::Char('g') => self.sel = 0,
            KeyCode::End | KeyCode::Char('G') => self.sel = n.saturating_sub(1),
            KeyCode::Enter if self.tab == Tab::Accounts && self.open.is_none() => {
                if let Some(a) = self.snap.accounts.get(self.sel) {
                    self.open = Some(a.id);
                    self.back = self.sel;
                    self.sel = 0;
                }
            }
            KeyCode::Char('n') if self.tab == Tab::Orgs => self.typing = Some(String::new()),
            KeyCode::Char('c') if self.tab == Tab::Orgs => {
                if let Some(o) = self.snap.orgs.get(self.sel) {
                    return Some(Act::Send(Request::CheckOrg {
                        login: o.login.clone(),
                    }));
                }
            }
            KeyCode::Char('x') if self.tab == Tab::Orgs => {
                self.ask = self
                    .snap
                    .orgs
                    .get(self.sel)
                    .map(|o| Ask::RemoveOrg(o.login.clone()));
            }
            KeyCode::Char('r') => {
                self.ask = self.target_account().map(|(id, l)| Ask::Revoke(id, l));
            }
            KeyCode::Char('D') => {
                self.ask = self.target_account().map(|(id, l)| Ask::Delete(id, l));
            }
            KeyCode::Char('x') => self.ask = self.target_device().map(|(k, n)| Ask::Remove(k, n)),
            KeyCode::Char('o') => {
                if let Some((id, login)) = self.target_account()
                    && remotesync_coord::proto::Account::is_service(id)
                {
                    self.note = Some((
                        false,
                        format!("@{login} is a service account and cannot be an Owner"),
                        Instant::now(),
                    ));
                } else if let Some((id, login)) = self.target_account() {
                    let owner = self.snap.accounts.iter().any(|a| a.id == id && a.owner);
                    self.ask = Some(Ask::Owner(id, login, !owner));
                }
            }
            KeyCode::Char('b') => {
                self.ask = self.target_account().map(|(id, l)| Ask::Ban(id, l));
            }
            KeyCode::Char('u') if self.tab == Tab::Bans => {
                self.ask = self
                    .snap
                    .bans
                    .get(self.sel)
                    .map(|b| Ask::Unban(b.id, b.login.clone()));
            }
            _ => {}
        }
        None
    }

    /// Clicks: a tab switches to it, a row selects it, twice opens it (an
    /// account's devices); the wheel moves (scrolls the log); the right
    /// button goes back from an account's devices. Questions stay with the
    /// keyboard.
    fn on_mouse(&mut self, m: MouseEvent) -> Option<Act> {
        if self.ask.is_some() || self.typing.is_some() {
            return None;
        }
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match m.kind {
            MouseEventKind::ScrollUp => self.on_key(press(KeyCode::Up)),
            MouseEventKind::ScrollDown => self.on_key(press(KeyCode::Down)),
            MouseEventKind::Down(MouseButton::Right) if self.open.is_some() => {
                self.on_key(press(KeyCode::Esc))
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let (tab, rows) = {
                    let hits = self.hits.borrow();
                    let tab = hits
                        .tabs
                        .iter()
                        .find(|(a, b, _)| m.row == 0 && (*a..*b).contains(&m.column))
                        .map(|(_, _, i)| *i);
                    (tab, hits.rows)
                };
                if let Some(i) = tab {
                    self.clicked = None;
                    let digit = char::from(b'1' + i as u8);
                    return self.on_key(press(KeyCode::Char(digit)));
                }
                let (top, end, offset, len) = rows?;
                if !(top..end).contains(&m.row) {
                    return None;
                }
                let i = offset + usize::from(m.row - top);
                if i >= len {
                    return None;
                }
                self.sel = i;
                let double = self.clicked.is_some_and(|(t, j, at)| {
                    t == self.tab && j == i && at.elapsed() < DOUBLE_CLICK
                });
                self.clicked = Some((self.tab, i, Instant::now()));
                if double {
                    self.clicked = None;
                    return self.on_key(press(KeyCode::Enter));
                }
                None
            }
            _ => None,
        }
    }

    /// The account the selection is in.
    fn target_account(&self) -> Option<(u64, String)> {
        match self.tab {
            Tab::Accounts => match self.account() {
                Some(a) => Some((a.id, a.login.clone())),
                None => self
                    .snap
                    .accounts
                    .get(self.sel)
                    .map(|a| (a.id, a.login.clone())),
            },
            Tab::Online => self
                .snap
                .connections
                .get(self.sel)
                .map(|c| (c.account, c.login.clone())),
            Tab::Log | Tab::Stats | Tab::Bans | Tab::Orgs => None,
        }
    }

    fn target_device(&self) -> Option<(String, String)> {
        match self.tab {
            Tab::Accounts => self
                .account()?
                .devices
                .get(self.sel)
                .map(|d| (d.key.clone(), d.name.clone())),
            Tab::Online => self
                .snap
                .connections
                .get(self.sel)
                .map(|c| (c.key.clone(), c.name.clone())),
            Tab::Log | Tab::Stats | Tab::Bans | Tab::Orgs => None,
        }
    }
}

/// "3d", "4h", "12m", "9s".
fn ago(now: i64, then: i64) -> String {
    if then <= 0 {
        return "never".into();
    }
    let s = ((now - then) / 1000).max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

fn clock(ms: i64) -> String {
    let s = (ms / 1000).rem_euclid(86400);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn short(key: &str) -> &str {
    &key[..12.min(key.len())]
}

fn draw(f: &mut Frame, ui: &Ui) {
    let [top, main, detail, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(4),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let s = &ui.snap;

    *ui.hits.borrow_mut() = Hits::default();
    // Tabs, and the server's numbers on the right.
    let mut spans = Vec::new();
    let mut x = top.x;
    for (t, name) in [
        (Tab::Accounts, "Accounts"),
        (Tab::Online, "Online"),
        (Tab::Log, "Log"),
        (Tab::Stats, "Stats"),
        (Tab::Bans, "Bans"),
        (Tab::Orgs, "Organizations"),
    ] {
        let style = if t == ui.tab {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(DIM)
        };
        let label = format!(" {name} ");
        let w = label.chars().count() as u16;
        let n = ui.hits.borrow().tabs.len();
        ui.hits.borrow_mut().tabs.push((x, x + w, n));
        x += w;
        spans.push(Span::styled(label, style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), top);
    let stats = if s.now_ms == 0 {
        "connecting… ".to_string()
    } else {
        format!(
            "up {}  accounts {}  online {}  relay {}  signing in {} ",
            ago(s.now_ms, s.started_ms),
            s.accounts.len(),
            s.connections.len(),
            s.relay_clients,
            s.pending_logins
        )
    };
    let mut right = Vec::new();
    if let Some(v) = &s.update {
        right.push(Span::styled(
            format!("update {v}: sudo remotesync-server update  "),
            Style::default().fg(Color::Yellow),
        ));
    }
    right.push(Span::styled(stats, Style::default().fg(DIM)));
    f.render_widget(
        Paragraph::new(Line::from(right)).alignment(ratatui::layout::Alignment::Right),
        top,
    );

    let block = |title: String| {
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(DIM))
            .title(Span::styled(title, Style::default().fg(Color::Cyan)))
    };
    let head = |cols: &[&'static str]| {
        Row::new(cols.to_vec()).style(Style::default().fg(DIM).add_modifier(Modifier::BOLD))
    };
    let mut state = TableState::default().with_selected(Some(ui.sel));
    let hl = Style::default().bg(Color::Indexed(238));
    let mut info: Vec<Line> = Vec::new();

    match (ui.tab, ui.account()) {
        (Tab::Accounts, None) => {
            let rows = s.accounts.iter().map(|a| {
                let online = a.devices.iter().filter(|d| d.connections > 0).count();
                let name = if remotesync_coord::proto::Account::is_service(a.id) {
                    Span::styled("service account", Style::default().fg(Color::Cyan))
                } else {
                    Span::raw(a.name.clone().unwrap_or_default())
                };
                let login = Line::from(if a.owner {
                    vec![
                        Span::raw(format!("@{} ", a.login)),
                        Span::styled("owner", Style::default().fg(Color::Yellow)),
                    ]
                } else {
                    vec![Span::raw(format!("@{}", a.login))]
                });
                Row::new(vec![
                    Cell::from(login),
                    Cell::from(name),
                    Cell::from(a.devices.len().to_string()),
                    Cell::from(online.to_string()),
                ])
            });
            let t = Table::new(
                rows,
                [
                    Constraint::Min(16),
                    Constraint::Min(16),
                    Constraint::Length(8),
                    Constraint::Length(7),
                ],
            )
            .header(head(&["login", "name", "devices", "online"]))
            .block(block(" accounts ".into()))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
            if let Some(a) = s.accounts.get(ui.sel) {
                info.push(Line::from(format!("id {}", a.id)));
                info.push(Line::from(format!(
                    "contacts: {}",
                    if a.contacts.is_empty() {
                        "none".into()
                    } else {
                        a.contacts
                            .iter()
                            .map(|c| format!("@{c}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    }
                )));
                info.push(Line::from(format!("enrollment keys: {}", a.keys.len())));
            }
        }
        (Tab::Accounts, Some(a)) => {
            let rows = a.devices.iter().map(|d| {
                Row::new(vec![
                    d.name.clone(),
                    short(&d.key).to_string(),
                    match d.role {
                        remotesync_coord::proto::Role::Both => "both",
                        remotesync_coord::proto::Role::Sender => "sends only",
                        remotesync_coord::proto::Role::Receiver => "receives only",
                    }
                    .to_string(),
                    d.platform.clone(),
                    match (d.connections, d.on_relay) {
                        (0, false) => ago(s.now_ms, d.last_seen_ms),
                        (_, true) => "online+relay".into(),
                        _ => "online".into(),
                    },
                ])
            });
            let t = Table::new(
                rows,
                [
                    Constraint::Min(16),
                    Constraint::Length(13),
                    Constraint::Length(14),
                    Constraint::Length(15),
                    Constraint::Length(13),
                ],
            )
            .header(head(&["device", "key", "role", "platform", "seen"]))
            .block(block(format!(" @{} ", a.login)))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
            if let Some(d) = a.devices.get(ui.sel) {
                info.push(Line::from(format!("key {}", d.key)));
                for c in s.connections.iter().filter(|c| c.key == d.key) {
                    info.push(Line::from(format!(
                        "from {} for {}",
                        c.ip,
                        ago(s.now_ms, c.since_ms)
                    )));
                }
            }
        }
        (Tab::Bans, _) => {
            let rows = s.bans.iter().map(|b| {
                Row::new(vec![
                    format!("@{}", b.login),
                    b.id.to_string(),
                    ago(s.now_ms, b.at_ms),
                ])
            });
            let t = Table::new(
                rows,
                [
                    Constraint::Min(14),
                    Constraint::Length(17),
                    Constraint::Length(8),
                ],
            )
            .header(head(&["account", "ID", "since"]))
            .block(block(" banned: sign-in rejected ".into()))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
        }
        (Tab::Orgs, _) => {
            let rows = s.orgs.iter().map(|o| {
                Row::new(vec![
                    o.login.clone(),
                    if o.id == 0 {
                        "not looked up".into()
                    } else {
                        o.id.to_string()
                    },
                    o.members.to_string(),
                    if o.token { "on" } else { "" }.into(),
                ])
            });
            let t = Table::new(
                rows,
                [
                    Constraint::Min(20),
                    Constraint::Length(15),
                    Constraint::Length(8),
                    Constraint::Length(12),
                ],
            )
            .header(head(&[
                "organization",
                "GitHub ID",
                "members",
                "invitations",
            ]))
            .block(block(if s.orgs.is_empty() {
                " no organization: any GitHub user may sign in ".into()
            } else {
                " organizations: members of any may sign in ".into()
            }))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
            if let Some(o) = s.orgs.get(ui.sel) {
                info.push(Line::from(if o.staff.is_empty() {
                    "admins and inviters: the organization's owners on GitHub, once signed in"
                        .to_string()
                } else {
                    format!("admins and inviters: {}", o.staff.join(", "))
                }));
                info.push(Line::from(Span::styled(
                    "roles: remotesync-server org role <org> <login> admin|inviter|none",
                    Style::default().fg(DIM),
                )));
            }
        }
        (Tab::Online, _) => {
            let rows = s.connections.iter().map(|c| {
                Row::new(vec![
                    format!("@{}", c.login),
                    c.name.clone(),
                    c.ip.clone(),
                    ago(s.now_ms, c.since_ms),
                    if c.on_relay { "yes" } else { "" }.into(),
                ])
            });
            let t = Table::new(
                rows,
                [
                    Constraint::Min(14),
                    Constraint::Min(14),
                    Constraint::Min(15),
                    Constraint::Length(6),
                    Constraint::Length(5),
                ],
            )
            .header(head(&["account", "device", "from", "for", "relay"]))
            .block(block(" connections ".into()))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
            if let Some(c) = s.connections.get(ui.sel) {
                info.push(Line::from(format!("key {}", c.key)));
                info.push(Line::from(if c.direct.is_empty() {
                    "direct: none".to_string()
                } else {
                    format!("direct: {}", c.direct.join(" "))
                }));
            }
        }
        (Tab::Log, _) => {
            let h = main.height.saturating_sub(1) as usize;
            let end = s.log.len().saturating_sub(ui.scroll);
            let lines: Vec<Line> = s.log[end.saturating_sub(h)..end]
                .iter()
                .map(|l| {
                    let color = match l.level.as_str() {
                        "ERROR" => Color::Red,
                        "WARN" => Color::Yellow,
                        _ => Color::Reset,
                    };
                    Line::from(vec![
                        Span::styled(format!("{} ", clock(l.ms)), Style::default().fg(DIM)),
                        Span::styled(l.text.clone(), Style::default().fg(color)),
                    ])
                })
                .collect();
            let title = if ui.scroll > 0 {
                format!(" log (−{}) ", ui.scroll)
            } else {
                " log (UTC) ".into()
            };
            f.render_widget(Paragraph::new(lines).block(block(title)), main);
        }
        (Tab::Stats, _) => {
            let v = &s.stats;
            let n = crate::stats::rows(v).len() as u16 + 2;
            let [table_area, charts] =
                Layout::vertical([Constraint::Length(n), Constraint::Min(0)]).areas(main);
            let rows = crate::stats::rows(v).into_iter().map(Row::new);
            let widths = [
                Constraint::Length(17),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(13),
            ];
            f.render_widget(
                Table::new(rows, widths)
                    .header(head(&crate::stats::COLUMNS))
                    .block(block(" totals (without names) ".into())),
                table_area,
            );
            // The last 48 hours, one column per hour (gaps as zero).
            let now = crate::stats::hour_now();
            let series = |f: &dyn Fn(&crate::stats::Hour) -> u64| {
                let mut out = vec![0u64; crate::stats::RECENT_HOURS];
                for h in &v.recent {
                    let back = now - h.hour;
                    if (0..crate::stats::RECENT_HOURS as i64).contains(&back) {
                        out[crate::stats::RECENT_HOURS - 1 - back as usize] = f(h);
                    }
                }
                out
            };
            let traffic = series(&|h| h.relay_in + h.relay_out);
            let conns = series(&|h| h.connections);
            let [a, b] = Layout::vertical([Constraint::Fill(1), Constraint::Fill(1)]).areas(charts);
            // As wide as there's room for: each hour repeated.
            let per = (charts.width as usize / crate::stats::RECENT_HOURS).max(1);
            let widen = |v: &[u64]| -> Vec<u64> {
                v.iter()
                    .flat_map(|x| std::iter::repeat_n(*x, per))
                    .collect()
            };
            let peak_traffic = traffic.iter().max().copied().unwrap_or(0);
            let peak_conns = conns.iter().max().copied().unwrap_or(0);
            f.render_widget(
                Sparkline::default()
                    .block(block(format!(
                        " relayed per hour, last 48 h (peak {}) ",
                        crate::stats::bytes(peak_traffic)
                    )))
                    .data(widen(&traffic))
                    .style(Style::default().fg(Color::Cyan)),
                a,
            );
            f.render_widget(
                Sparkline::default()
                    .block(block(format!(
                        " connections per hour, last 48 h (peak {peak_conns}) "
                    )))
                    .data(widen(&conns))
                    .style(Style::default().fg(Color::Green)),
                b,
            );
            for l in crate::stats::system_lines(&v.system) {
                info.push(Line::from(l));
            }
            info.push(Line::from(Span::styled(
                format!(
                    "now: {} device{} online, {} on the relay",
                    v.devices_now,
                    if v.devices_now == 1 { "" } else { "s" },
                    v.relay_now
                ),
                Style::default().fg(DIM),
            )));
        }
    }
    // The table's rows, below its title and header line.
    if matches!(ui.tab, Tab::Accounts | Tab::Online | Tab::Bans | Tab::Orgs) {
        ui.hits.borrow_mut().rows =
            Some((main.y + 2, main.y + main.height, state.offset(), ui.rows()));
    }
    f.render_widget(
        Paragraph::new(info).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(DIM)),
        ),
        detail,
    );

    let key = |k: &'static str| Span::styled(k, Style::default().fg(Color::Yellow));
    let txt = |t: &'static str| Span::styled(t, Style::default().fg(DIM));
    let line = if let Some(ask) = &ui.ask {
        let q = match ask {
            Ask::Revoke(_, l) => format!("Sign out every device of @{l}?"),
            Ask::Delete(_, l) => format!("Delete @{l} with its devices and contacts?"),
            Ask::Remove(_, n) => format!("Remove device {n}?"),
            Ask::Ban(_, l) => {
                format!(
                    "Ban @{l}: delete the account with its devices, and reject it from then on?"
                )
            }
            Ask::Unban(_, l) => format!("Permit @{l} to sign in again?"),
            Ask::Owner(_, l, true) => {
                format!(
                    "Make @{l} an Owner (Admin of every organization, shown to everyone, cannot be blocked)?"
                )
            }
            Ask::Owner(_, l, false) => format!("Revoke the Owner status of @{l}?"),
            Ask::RemoveOrg(l) => {
                format!(
                    "Remove {l}? Its members without another organization on this server are signed out"
                )
            }
        };
        Line::from(vec![
            Span::styled(
                q,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            txt("  y: yes, any other key: no"),
        ])
    } else if let Some(text) = &ui.typing {
        Line::from(vec![
            Span::raw(format!("Add the GitHub organization: {text}_")),
            txt("  enter: add, esc: cancel"),
        ])
    } else if let Some((ok, m, at)) = &ui.note
        && at.elapsed() < Duration::from_secs(5)
    {
        Line::from(Span::styled(
            m.clone(),
            Style::default().fg(if *ok { Color::Green } else { Color::Red }),
        ))
    } else {
        let mut v = vec![key("tab"), txt(" view  ")];
        match (ui.tab, ui.open.is_some()) {
            (Tab::Accounts, false) => {
                v.extend([
                    key("enter"),
                    txt(" devices  "),
                    key("r"),
                    txt(" sign out  "),
                ]);
                v.extend([key("D"), txt(" delete  "), key("b"), txt(" ban  ")]);
                v.extend([key("o"), txt(" owner  ")]);
            }
            (Tab::Accounts, true) => {
                v.extend([key("x"), txt(" remove  "), key("r"), txt(" sign out all  ")]);
                v.extend([key("esc"), txt(" back  ")]);
            }
            (Tab::Online, _) => {
                v.extend([
                    key("x"),
                    txt(" remove device  "),
                    key("r"),
                    txt(" sign out  "),
                ]);
            }
            (Tab::Log, _) => v.extend([key("↑↓"), txt(" scroll  ")]),
            (Tab::Stats, _) => {}
            (Tab::Bans, _) => v.extend([key("u"), txt(" lift ban  ")]),
            (Tab::Orgs, _) => v.extend([
                key("n"),
                txt(" add  "),
                key("c"),
                txt(" check members  "),
                key("x"),
                txt(" remove  "),
            ]),
        }
        v.extend([key("q"), txt(" quit")]);
        Line::from(v)
    };
    f.render_widget(Paragraph::new(line), bottom);
}

/// Screens need one (over SSH: `ssh -t`).
pub fn need_terminal() -> Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("requires a terminal (over SSH, use ssh -t)");
    }
    Ok(())
}

/// Attaches to the server at `socket` until the user quits.
pub async fn run(socket: &Path) -> Result<()> {
    need_terminal()?;
    let stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "cannot open {} (check that the server is running and that this command runs \
             as its user, for example with sudo -u remotesync)",
            socket.display()
        )
    })?;
    let (read, mut write) = stream.into_split();
    write.write_all(&encode(&Request::Subscribe)?).await?;
    let mut lines = BufReader::new(read).lines();

    let mut term = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
    let res = async {
        let mut ui = Ui::new();
        let mut keys = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            term.draw(|f| draw(f, &ui))?;
            tokio::select! {
                line = lines.next_line() => match line? {
                    Some(l) => ui.on_response(serde_json::from_str(&l)?),
                    None => anyhow::bail!("the server closed the connection"),
                },
                ev = keys.next() => match ev {
                    Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => {
                        match ui.on_key(k) {
                            Some(Act::Quit) => return Ok(()),
                            Some(Act::Send(r)) => write.write_all(&encode(&r)?).await?,
                            None => {}
                        }
                    }
                    Some(Ok(Event::Mouse(m))) => {
                        if let Some(Act::Send(r)) = ui.on_mouse(m) {
                            write.write_all(&encode(&r)?).await?;
                        }
                    }
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                    _ => {}
                },
                _ = tick.tick() => {}
            }
        }
    }
    .await;
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    ratatui::restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{ConnView, DeviceView};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use remotesync_coord::proto::DeviceStatus;

    fn snap() -> Snapshot {
        Snapshot {
            now_ms: 10_000_000,
            started_ms: 1_000,
            accounts: vec![AccountView {
                id: 7,
                login: "ann".into(),
                name: None,
                owner: false,
                devices: vec![DeviceView {
                    key: "ab".repeat(32),
                    name: "laptop".into(),
                    platform: "linux".into(),
                    status: DeviceStatus::Approved,
                    last_seen_ms: 9_000_000,
                    connections: 1,
                    on_relay: true,
                    role: Default::default(),
                    kind: "user".into(),
                }],
                keys: vec![],
                contacts: vec!["bob".into()],
            }],
            connections: vec![ConnView {
                account: 7,
                login: "ann".into(),
                key: "ab".repeat(32),
                name: "laptop".into(),
                ip: "203.0.113.9".into(),
                since_ms: 9_000_000,
                direct: vec![],
                on_relay: true,
            }],
            ..Snapshot::default()
        }
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn screen(ui: &Ui) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        t.draw(|f| draw(f, ui)).unwrap();
        t.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_mouse_picks_tabs_and_rows() {
        let left = MouseEventKind::Down(MouseButton::Left);
        let mut ui = Ui::new();
        ui.on_response(Response::Snapshot(snap()));
        screen(&ui);
        // The first account: below the tabs, the title and the header.
        assert!(ui.on_mouse(mouse(left, 3, 3)).is_none());
        assert_eq!((ui.sel, ui.open), (0, None));
        // Below the last row: nothing.
        ui.on_mouse(mouse(left, 3, 9));
        assert!(ui.open.is_none());
        // Twice: its devices; the right button: back.
        ui.on_mouse(mouse(left, 3, 3));
        ui.on_mouse(mouse(left, 3, 3));
        assert!(ui.open.is_some());
        assert!(screen(&ui).contains("laptop"));
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Right), 3, 3));
        assert!(ui.open.is_none());
        // A tab, by its label.
        let (x, _, _) = ui.hits.borrow().tabs[1];
        ui.on_mouse(mouse(left, x + 1, 0));
        assert_eq!(ui.tab, Tab::Online);
        // Questions stay with the keyboard.
        ui.tab = Tab::Accounts;
        screen(&ui);
        ui.on_key(key(KeyCode::Char('D')));
        assert!(ui.on_mouse(mouse(left, 3, 3)).is_none());
        assert!(ui.ask.is_some());
    }

    #[test]
    fn shows_accounts_devices_and_connections() {
        let mut ui = Ui::new();
        ui.on_response(Response::Snapshot(snap()));
        let s = screen(&ui);
        assert!(s.contains("@ann") && s.contains("@bob"), "{s}");
        ui.on_key(key(KeyCode::Enter));
        let s = screen(&ui);
        assert!(s.contains("laptop") && s.contains("online+relay"), "{s}");
        ui.on_key(key(KeyCode::Tab));
        assert!(screen(&ui).contains("203.0.113.9"));
    }

    #[test]
    fn organizations_are_added_and_removed() {
        let mut ui = Ui::new();
        let mut s = snap();
        s.orgs = vec![crate::admin::OrgView {
            id: 368,
            login: "my-lab".into(),
            members: 2,
            token: true,
            staff: vec!["@ann (admin)".into()],
        }];
        ui.on_response(Response::Snapshot(s));
        ui.on_key(key(KeyCode::Char('6')));
        assert_eq!(ui.tab, Tab::Orgs);
        assert!(screen(&ui).contains("my-lab"));
        // Typing a login: letters, digits and hyphens; esc cancels.
        ui.on_key(key(KeyCode::Char('n')));
        for c in "new lab!".chars() {
            assert!(ui.on_key(key(KeyCode::Char(c))).is_none());
        }
        assert_eq!(ui.typing.as_deref(), Some("newlab"));
        ui.on_key(key(KeyCode::Esc));
        assert!(ui.typing.is_none());
        ui.on_key(key(KeyCode::Char('n')));
        for c in "other-lab".chars() {
            ui.on_key(key(KeyCode::Char(c)));
        }
        assert!(screen(&ui).contains("other-lab"));
        assert!(matches!(
            ui.on_key(key(KeyCode::Enter)),
            Some(Act::Send(Request::AddOrg { login })) if login == "other-lab"
        ));
        // Checking members needs no question.
        assert!(matches!(
            ui.on_key(key(KeyCode::Char('c'))),
            Some(Act::Send(Request::CheckOrg { login })) if login == "my-lab"
        ));
        // Removing asks first.
        ui.on_key(key(KeyCode::Char('x')));
        assert!(screen(&ui).contains("Remove my-lab?"));
        assert!(matches!(
            ui.on_key(key(KeyCode::Char('y'))),
            Some(Act::Send(Request::RemoveOrg { login })) if login == "my-lab"
        ));
    }

    #[test]
    fn actions_need_confirmation() {
        let mut ui = Ui::new();
        ui.on_response(Response::Snapshot(snap()));
        assert!(ui.on_key(key(KeyCode::Char('D'))).is_none());
        assert!(screen(&ui).contains("Delete @ann"));
        // Anything but y cancels.
        assert!(ui.on_key(key(KeyCode::Char('n'))).is_none());
        assert!(ui.ask.is_none());
        ui.on_key(key(KeyCode::Char('D')));
        assert!(matches!(
            ui.on_key(key(KeyCode::Char('y'))),
            Some(Act::Send(Request::DeleteAccount { account: 7 }))
        ));
        ui.on_key(key(KeyCode::Enter));
        ui.on_key(key(KeyCode::Char('x')));
        assert!(matches!(
            ui.on_key(key(KeyCode::Char('y'))),
            Some(Act::Send(Request::RemoveDevice { .. }))
        ));
    }

    #[test]
    fn stats_tab_draws() {
        use crate::stats::{Hour, System, View, hour_now};
        let mut ui = Ui::new();
        let now = hour_now();
        let hour = |back: i64, mb: u64, conns: u64| Hour {
            hour: now - back,
            relay_in: mb * 1_000_000,
            relay_out: mb * 1_000_000,
            relay_packets: mb * 700,
            connections: conns,
            sign_ins: conns / 4,
            introductions: conns / 2,
            peak_devices: 3,
            peak_relay: 1,
            load_max: 0.4,
            mem_used_max: 400_000_000,
            ..Default::default()
        };
        let recent: Vec<Hour> = (0..48)
            .rev()
            .map(|b| hour(b, (b as u64 * 7) % 40, (b as u64 * 3) % 11))
            .collect();
        ui.snap.now_ms = 1;
        ui.snap.stats = View {
            system: System {
                load: [0.12, 0.10, 0.05],
                cpus: 2,
                mem_total: 1_000_000_000,
                mem_available: 550_000_000,
                rss: 21_000_000,
                uptime_s: 3 * 86_400,
                disk_total: 45_000_000_000,
                disk_free: 38_000_000_000,
                db_bytes: 73_728,
            },
            devices_now: 2,
            relay_now: 1,
            day: Hour::sum(recent.iter().rev().take(24)),
            month: Hour::sum(recent.iter()),
            since_start: Hour::sum(recent.iter().rev().take(5)),
            cumulative: Hour::sum(recent.iter()),
            recent,
        };
        ui.on_key(key(KeyCode::Char('4')));
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 32)).unwrap();
        t.draw(|f| draw(f, &ui)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .chunks(100)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect();
        if std::env::var_os("SHOW_TUI").is_some() {
            println!("{text}");
        }
        for want in [
            "Stats",
            "Relayed out",
            "Key sign-ins",
            "session",
            "cumulative",
            "relayed per hour",
            "load 0.12",
        ] {
            assert!(text.contains(want), "{want} missing:\n{text}");
        }
    }

    #[test]
    fn bans_tab_lists_and_lifts() {
        use crate::db::Ban;
        let mut ui = Ui::new();
        let now = crate::db::now_ms();
        ui.snap.now_ms = now;
        ui.snap.bans = vec![
            Ban {
                id: 90_210,
                login: "spammer".into(),
                at_ms: now - 2 * 3_600_000,
            },
            Ban {
                id: 31_337,
                login: "mallory".into(),
                at_ms: now - 3 * 86_400_000,
            },
        ];
        ui.on_key(key(KeyCode::Char('5')));
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Char('u')));
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        t.draw(|f| draw(f, &ui)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .chunks(100)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect();
        if std::env::var_os("SHOW_TUI").is_some() {
            println!("{text}");
        }
        for want in [
            "Bans",
            "@spammer",
            "@mallory",
            "31337",
            "Permit @mallory to sign in again?",
        ] {
            assert!(text.contains(want), "{want} missing:\n{text}");
        }
        assert!(matches!(
            ui.on_key(key(KeyCode::Char('y'))),
            Some(Act::Send(Request::Unban { account: 31_337 }))
        ));
    }

    /// Renders the screens as coloured HTML into `$TUI_HTML_DIR` (for
    /// screenshots of the docs); does nothing without it.
    #[test]
    fn screens_as_html() {
        use crate::db::Ban;
        use ratatui::style::{Color, Modifier};
        let Some(dir) = std::env::var_os("TUI_HTML_DIR") else {
            return;
        };
        let now = 1_765_560_000_000_i64;
        let dev = |name: &str, platform: &str, conns: usize, relay: bool, seen: i64| DeviceView {
            key: format!("{:0<64}", name.len()),
            name: name.into(),
            platform: platform.into(),
            status: DeviceStatus::Approved,
            last_seen_ms: now - seen,
            connections: conns,
            on_relay: relay,
            kind: String::new(),
            role: match name {
                "lab-nas01" => remotesync_coord::proto::Role::Receiver,
                n if n.starts_with("spectro") => remotesync_coord::proto::Role::Sender,
                _ => Default::default(),
            },
        };
        let acct = |id, login: &str, devices, contacts: Vec<&str>| AccountView {
            id,
            owner: login == "ann",
            login: login.into(),
            name: None,
            devices,
            keys: vec![],
            contacts: contacts.into_iter().map(String::from).collect(),
        };
        let mut s = Snapshot {
            now_ms: now,
            started_ms: now - 3 * 86_400_000,
            public_url: "https://rsync.example.org".into(),
            accounts: vec![
                acct(
                    1_402_117,
                    "ann",
                    vec![
                        dev("studio", "macos aarch64", 1, false, 0),
                        dev("thinkpad", "linux x86_64", 1, true, 0),
                    ],
                    vec!["bob"],
                ),
                acct(
                    2_210_554,
                    "bob",
                    vec![dev("desktop", "windows x86_64", 0, false, 7_200_000)],
                    vec!["ann"],
                ),
                acct(
                    4_503_599_627_370_496,
                    "nasd",
                    vec![
                        dev("lab-nas01", "linux x86_64", 1, false, 0),
                        dev("spectrometer-1", "linux aarch64", 1, true, 0),
                        dev("spectrometer-2", "linux aarch64", 0, false, 600_000),
                    ],
                    vec![],
                ),
            ],
            bans: vec![
                Ban {
                    id: 90_210,
                    login: "spammer".into(),
                    at_ms: now - 2 * 3_600_000,
                },
                Ban {
                    id: 31_337,
                    login: "mallory".into(),
                    at_ms: now - 3 * 86_400_000,
                },
            ],
            ..Default::default()
        };
        s.connections = vec![ConnView {
            account: 1_402_117,
            login: "ann".into(),
            key: format!("{:0<64}", 6),
            name: "studio".into(),
            ip: "203.0.113.7".into(),
            since_ms: now - 5_400_000,
            direct: vec!["203.0.113.7:51820".into()],
            on_relay: false,
        }];
        s.log = [
            "sign-in: @ann (1402117)",
            "enrollment key used for account 4503599627370496 (sender)",
            "admin: banned @spammer (90210)",
        ]
        .iter()
        .enumerate()
        .map(|(i, t)| crate::admin::LogLine {
            ms: now - (3 - i as i64) * 60_000,
            level: "INFO".into(),
            text: (*t).into(),
        })
        .collect();

        let css = |c: Color, fg: bool| -> String {
            match c {
                Color::Reset => (if fg { "#d4d4d4" } else { "#1e1f22" }).into(),
                Color::Black => "#000".into(),
                Color::Red => "#e5534b".into(),
                Color::Green => "#57ab5a".into(),
                Color::Yellow => "#c69026".into(),
                Color::Blue => "#539bf5".into(),
                Color::Magenta => "#b083f0".into(),
                Color::Cyan => "#39c5cf".into(),
                Color::Gray => "#adbac7".into(),
                Color::DarkGray => "#636e7b".into(),
                Color::White => "#fff".into(),
                Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
                Color::Indexed(n) if n >= 232 => {
                    let v = 8 + (n - 232) * 10;
                    format!("#{v:02x}{v:02x}{v:02x}")
                }
                _ => "#d4d4d4".into(),
            }
        };
        let render = |name: &str, ui: &Ui| {
            let (w, h) = (110u16, 26u16);
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| draw(f, ui)).unwrap();
            let mut html = String::from(
                "<!doctype html><meta charset=utf-8><body style=\"margin:0;background:#1e1f22\">\
                 <pre style=\"margin:0;padding:12px;font:14px/1.35 'DejaVu Sans Mono',monospace\">",
            );
            for row in t.backend().buffer().content().chunks(w as usize) {
                for c in row {
                    let (mut fg, mut bg) = (css(c.fg, true), css(c.bg, false));
                    if c.modifier.contains(Modifier::REVERSED) {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    let weight = if c.modifier.contains(Modifier::BOLD) {
                        700
                    } else {
                        400
                    };
                    let sym = match c.symbol() {
                        "<" => "&lt;",
                        ">" => "&gt;",
                        "&" => "&amp;",
                        x => x,
                    };
                    html += &format!(
                        "<span style=\"color:{fg};background:{bg};font-weight:{weight}\">{sym}</span>"
                    );
                }
                html.push('\n');
            }
            html += "</pre>";
            std::fs::write(
                std::path::Path::new(&dir).join(format!("{name}.html")),
                html,
            )
            .unwrap();
        };
        let mut ui = Ui::new();
        ui.snap = s;
        render("tui-1-accounts", &ui);
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Enter));
        render("tui-2-service-account-devices", &ui);
        ui.on_key(key(KeyCode::Esc));
        ui.on_key(key(KeyCode::Up));
        ui.on_key(key(KeyCode::Char('b')));
        render("tui-3-ban-confirm", &ui);
        ui.on_key(key(KeyCode::Char('n')));
        ui.on_key(key(KeyCode::Char('o')));
        render("tui-6-owner-confirm", &ui);
        ui.on_key(key(KeyCode::Char('n')));
        ui.on_key(key(KeyCode::Char('5')));
        render("tui-4-bans-tab", &ui);
        ui.on_key(key(KeyCode::Char('u')));
        render("tui-5-unban-confirm", &ui);
    }

    #[test]
    fn service_accounts_cant_be_owners() {
        let mut ui = Ui::new();
        ui.snap = snap();
        ui.snap.accounts[0].id = remotesync_coord::proto::SERVICE_BASE;
        ui.on_key(key(KeyCode::Char('o')));
        assert!(ui.ask.is_none(), "not even asked");
        assert!(matches!(&ui.note, Some((false, m, _)) if m.contains("service account")));
        // A person's account is asked about.
        ui.snap.accounts[0].id = 7;
        ui.on_key(key(KeyCode::Char('o')));
        assert!(matches!(ui.ask, Some(Ask::Owner(7, _, true))));
    }
}
