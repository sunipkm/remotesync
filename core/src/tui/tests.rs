//! The screen as it is drawn, and what keys, clicks and answers do.

#![allow(clippy::unwrap_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use super::keys::local_path;
use super::*;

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
        Then::Listing {
            peer: "lap".into(),
            path: String::new(),
        },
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
