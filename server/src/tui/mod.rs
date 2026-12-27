//! `remotesync-server tui`: a terminal screen on the running server,
//! attached through the admin socket ([`crate::admin`]).

mod draw;
mod input;

use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::admin::{AccountView, Request, Response, Snapshot, encode};
use draw::draw;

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
mod tests;
