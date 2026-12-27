//! Draws the screen: the tabs, the selected view, its details, and the
//! line of keys.

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Sparkline, Table, TableState};

use super::{Ask, Hits, Tab, Ui};
use crate::admin::AccountView;
use crate::stats::View;

const DIM: Color = Color::Indexed(244);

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
    crate::short(key, 12)
}

pub(super) fn draw(f: &mut Frame, ui: &Ui) {
    let [top, main, detail, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(4),
        Constraint::Length(1),
    ])
    .areas(f.area());

    tabs(f, ui, top);
    let mut state = TableState::default().with_selected(Some(ui.sel));
    let info = match (ui.tab, ui.account()) {
        (Tab::Accounts, None) => accounts(f, ui, main, &mut state),
        (Tab::Accounts, Some(a)) => devices(f, ui, a, main, &mut state),
        (Tab::Bans, _) => {
            bans(f, ui, main, &mut state);
            Vec::new()
        }
        (Tab::Orgs, _) => orgs(f, ui, main, &mut state),
        (Tab::Online, _) => online(f, ui, main, &mut state),
        (Tab::Log, _) => {
            log(f, ui, main);
            Vec::new()
        }
        (Tab::Stats, _) => stats(f, ui, main),
    };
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
    f.render_widget(Paragraph::new(bottom_line(ui)), bottom);
}

/// The tabs, and the server's numbers on the right.
fn tabs(f: &mut Frame, ui: &Ui, top: Rect) {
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
}

/// The frame of a view, with its title.
fn block(title: String) -> Block<'static> {
    Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(DIM))
        .title(Span::styled(title, Style::default().fg(Color::Cyan)))
}

/// A table's header line.
fn head(cols: &[&'static str]) -> Row<'static> {
    Row::new(cols.to_vec()).style(Style::default().fg(DIM).add_modifier(Modifier::BOLD))
}

/// The style of the selected row.
fn highlight() -> Style {
    Style::default().bg(Color::Indexed(238))
}

/// The accounts on the server.
fn accounts(f: &mut Frame, ui: &Ui, main: Rect, state: &mut TableState) -> Vec<Line<'static>> {
    let s = &ui.snap;
    let mut info = Vec::new();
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
    .row_highlight_style(highlight());
    f.render_stateful_widget(t, main, state);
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
    info
}

/// The devices of account `a`.
fn devices(
    f: &mut Frame,
    ui: &Ui,
    a: &AccountView,
    main: Rect,
    state: &mut TableState,
) -> Vec<Line<'static>> {
    let s = &ui.snap;
    let mut info = Vec::new();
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
    .row_highlight_style(highlight());
    f.render_stateful_widget(t, main, state);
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
    info
}

/// The banned accounts.
fn bans(f: &mut Frame, ui: &Ui, main: Rect, state: &mut TableState) {
    let s = &ui.snap;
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
    .row_highlight_style(highlight());
    f.render_stateful_widget(t, main, state);
}

/// The organizations on the server.
fn orgs(f: &mut Frame, ui: &Ui, main: Rect, state: &mut TableState) -> Vec<Line<'static>> {
    let s = &ui.snap;
    let mut info = Vec::new();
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
    .row_highlight_style(highlight());
    f.render_stateful_widget(t, main, state);
    if let Some(o) = s.orgs.get(ui.sel) {
        info.push(Line::from(if o.staff.is_empty() {
            "admins and inviters: the organization's owners on GitHub, once signed in".to_string()
        } else {
            format!("admins and inviters: {}", o.staff.join(", "))
        }));
        info.push(Line::from(Span::styled(
            "roles: remotesync-server org role <org> <login> admin|inviter|none",
            Style::default().fg(DIM),
        )));
    }
    info
}

/// The live connections.
fn online(f: &mut Frame, ui: &Ui, main: Rect, state: &mut TableState) -> Vec<Line<'static>> {
    let s = &ui.snap;
    let mut info = Vec::new();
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
    .row_highlight_style(highlight());
    f.render_stateful_widget(t, main, state);
    if let Some(c) = s.connections.get(ui.sel) {
        info.push(Line::from(format!("key {}", c.key)));
        info.push(Line::from(if c.direct.is_empty() {
            "direct: none".to_string()
        } else {
            format!("direct: {}", c.direct.join(" "))
        }));
    }
    info
}

/// The server's latest log lines.
fn log(f: &mut Frame, ui: &Ui, main: Rect) {
    let s = &ui.snap;
    let h = main.height.saturating_sub(1) as usize;
    let end = s.log.len().saturating_sub(ui.scroll);
    let lines: Vec<Line> = s
        .log
        .iter()
        .take(end)
        .skip(end.saturating_sub(h))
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

/// The totals, and the last hours as charts.
fn stats(f: &mut Frame, ui: &Ui, main: Rect) -> Vec<Line<'static>> {
    let s = &ui.snap;
    let mut info = Vec::new();
    let v = &s.stats;
    let n = crate::stats::rows(v).len() as u16 + 2;
    let [table_area, chart_area] =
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
    charts(f, v, chart_area);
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
    info
}

/// The last 48 hours: the traffic relayed, and the connections.
fn charts(f: &mut Frame, v: &View, charts: Rect) {
    // The last 48 hours, one column per hour (gaps as zero).
    let now = crate::stats::hour_now();
    let series = |f: &dyn Fn(&crate::stats::Hour) -> u64| {
        let mut out = vec![0u64; crate::stats::RECENT_HOURS];
        for h in &v.recent {
            let back = now - h.hour;
            if let Ok(back) = usize::try_from(back)
                && let Some(o) = out.iter_mut().rev().nth(back)
            {
                *o = f(h);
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
}

/// The bottom line: a question, the organization being typed, what an
/// action came to, or the keys.
fn bottom_line(ui: &Ui) -> Line<'static> {
    if let Some(ask) = &ui.ask {
        Line::from(vec![
            Span::styled(
                question(ask),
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
        keys(ui)
    }
}

/// What is asked before an action.
fn question(ask: &Ask) -> String {
    match ask {
        Ask::Revoke(_, l) => format!("Sign out every device of @{l}?"),
        Ask::Delete(_, l) => format!("Delete @{l} with its devices and contacts?"),
        Ask::Remove(_, n) => format!("Remove device {n}?"),
        Ask::Ban(_, l) => {
            format!("Ban @{l}: delete the account with its devices, and reject it from then on?")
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
    }
}

/// The keys of the view shown.
fn keys(ui: &Ui) -> Line<'static> {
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
}

/// A key, in the line of keys.
fn key(k: &'static str) -> Span<'static> {
    Span::styled(k, Style::default().fg(Color::Yellow))
}

/// What it does.
fn txt(t: &'static str) -> Span<'static> {
    Span::styled(t, Style::default().fg(DIM))
}
