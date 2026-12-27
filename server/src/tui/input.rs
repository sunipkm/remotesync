//! Keys and the mouse, and what they ask of the server.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::{Act, Ask, TABS, Tab, Ui};
use crate::admin::Request;

/// Two clicks on a row within this: open it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

impl Ui {
    pub(super) fn on_key(&mut self, k: KeyEvent) -> Option<Act> {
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
    pub(super) fn on_mouse(&mut self, m: MouseEvent) -> Option<Act> {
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
