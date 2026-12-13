//! `remotesync-server tui`: a terminal screen on the running server,
//! attached through the admin socket ([`crate::admin`]).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Row, Sparkline, Table, TableState};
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    Revoke(u64, String),
    Delete(u64, String),
    Remove(String, String),
    Ban(u64, String),
    Unban(u64, String),
}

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
    note: Option<(bool, String, Instant)>,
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
            note: None,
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
            }));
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
                let tabs = [Tab::Accounts, Tab::Online, Tab::Log, Tab::Stats, Tab::Bans];
                let i = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
                let step = if k.code == KeyCode::Tab {
                    1
                } else {
                    tabs.len() - 1
                };
                self.tab = tabs[(i + step) % tabs.len()];
                self.sel = 0;
                self.scroll = 0;
            }
            KeyCode::Char('1') => self.tab = Tab::Accounts,
            KeyCode::Char('2') => self.tab = Tab::Online,
            KeyCode::Char('3') => self.tab = Tab::Log,
            KeyCode::Char('4') => self.tab = Tab::Stats,
            KeyCode::Char('5') => self.tab = Tab::Bans,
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
            KeyCode::Char('r') => {
                self.ask = self.target_account().map(|(id, l)| Ask::Revoke(id, l));
            }
            KeyCode::Char('D') => {
                self.ask = self.target_account().map(|(id, l)| Ask::Delete(id, l));
            }
            KeyCode::Char('x') => self.ask = self.target_device().map(|(k, n)| Ask::Remove(k, n)),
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
            Tab::Log | Tab::Stats | Tab::Bans => None,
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
            Tab::Log | Tab::Stats | Tab::Bans => None,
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

    // Tabs, and the server's numbers on the right.
    let mut spans = Vec::new();
    for (t, name) in [
        (Tab::Accounts, "Accounts"),
        (Tab::Online, "Online"),
        (Tab::Log, "Log"),
        (Tab::Stats, "Stats"),
        (Tab::Bans, "Bans"),
    ] {
        let style = if t == ui.tab {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(DIM)
        };
        spans.push(Span::styled(format!(" {name} "), style));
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
                Row::new(vec![
                    format!("@{}", a.login),
                    a.name.clone().unwrap_or_default(),
                    a.devices.len().to_string(),
                    online.to_string(),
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
                    format!("{:?}", d.status).to_lowercase(),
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
                    Constraint::Length(9),
                    Constraint::Length(9),
                    Constraint::Length(13),
                ],
            )
            .header(head(&["device", "key", "status", "platform", "seen"]))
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
            .header(head(&["account", "GitHub ID", "since"]))
            .block(block(" banned: can't sign in ".into()))
            .row_highlight_style(hl);
            f.render_stateful_widget(t, main, &mut state);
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
                Constraint::Length(13),
            ];
            f.render_widget(
                Table::new(rows, widths)
                    .header(head(&crate::stats::COLUMNS))
                    .block(block(" totals (no names) ".into())),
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
                format!("Ban @{l}: delete it with its devices, and refuse it from now on?")
            }
            Ask::Unban(_, l) => format!("Let @{l} sign in again?"),
        };
        Line::from(vec![
            Span::styled(
                q,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            txt("  y: yes, other: no"),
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
        anyhow::bail!("needs a terminal (over SSH, use ssh -t)");
    }
    Ok(())
}

/// Attaches to the server at `socket` until the user quits.
pub async fn run(socket: &Path) -> Result<()> {
    need_terminal()?;
    let stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "can't open {} (is the server running, and are you its user? \
             try sudo -u remotesync)",
            socket.display()
        )
    })?;
    let (read, mut write) = stream.into_split();
    write.write_all(&encode(&Request::Subscribe)?).await?;
    let mut lines = BufReader::new(read).lines();

    let mut term = ratatui::init();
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
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                    _ => {}
                },
                _ = tick.tick() => {}
            }
        }
    }
    .await;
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
                devices: vec![DeviceView {
                    key: "ab".repeat(32),
                    name: "laptop".into(),
                    platform: "linux".into(),
                    status: DeviceStatus::Approved,
                    last_seen_ms: 9_000_000,
                    connections: 1,
                    on_relay: true,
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
            "since start",
            "relayed per hour",
            "load 0.12",
        ] {
            assert!(text.contains(want), "{want} missing:\n{text}");
        }
    }
}
