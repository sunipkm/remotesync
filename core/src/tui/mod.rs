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
use crossterm::event::{self, Event, KeyEventKind};
use ratatui::style::Color;
use serde_json::Value;

use crate::api::client::Remote;
use crate::api::events::Update;

mod draw;
mod keys;
mod state;
#[cfg(test)]
mod tests;
mod view;

use draw::draw;
use view::{EntryView, LastView, MessageView, View};

const DIM: Color = Color::Indexed(244);
const ACCENT: Color = Color::Cyan;
/// How often the state is asked for when the running RemoteSync doesn't
/// stream it (the app, rather than the daemon).
const POLL: Duration = Duration::from_millis(700);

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
}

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
