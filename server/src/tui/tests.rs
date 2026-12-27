//! Tests of the administration screen, drawn to a test terminal.

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::draw::draw;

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
