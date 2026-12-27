//! Drawing the screen.

use std::cell::RefCell;
use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap,
};

use super::{ACCENT, Browse, DIM, Hits, ListHit, TABS, Tab, Ui};
use crate::fsutil::{human_bytes, human_duration, human_rate};

pub(super) fn draw(f: &mut Frame, ui: &Ui) {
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
