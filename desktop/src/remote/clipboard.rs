//! The clipboard's text, shared by the two computers of a session that
//! controls one of them: text copied on either can be pasted on the other.
//! Each side watches its own clipboard on a thread ([`watch`]), sends what
//! was copied there, and puts there what the other side sends.
//!
//! The host's clipboard is looked at all the time, the viewer's as its
//! window gets the keyboard: what is copied in between is then sent once.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// The largest text sent, in bytes.
pub const MOST: usize = 1 << 20;

/// What a side's watch is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    /// The other side's text.
    Bring(String),
    /// Sharing on or off.
    Share(bool),
    /// Look for new text now.
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    Look,
    /// Another session: what was sent before is unknown there.
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    Forget,
}

/// A computer's clipboard.
pub trait Board {
    fn text(&self) -> Option<String>;
    fn set(&self, text: &str);
    /// Changes with the content (None: unknown).
    fn count(&self) -> Option<u64>;
    /// The user's desktop is shown, not a lock or login screen.
    fn shown(&self) -> bool;
}

/// This computer's. Lines end in a line feed on the way, whatever this
/// system ends them with.
pub struct System;

impl Board for System {
    fn text(&self) -> Option<String> {
        remotesync_input::clipboard_text().map(|t| t.replace("\r\n", "\n"))
    }

    fn set(&self, text: &str) {
        if cfg!(windows) {
            let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
            remotesync_input::set_clipboard_text(&text);
        } else {
            remotesync_input::set_clipboard_text(text);
        }
    }

    fn count(&self) -> Option<u64> {
        remotesync_input::clipboard_count()
    }

    fn shown(&self) -> bool {
        remotesync_input::desktop_is_shown()
    }
}

/// One side's clipboard, and what the other side knows of it.
struct Shared<B> {
    board: B,
    /// The clipboard's count when it was last read.
    count: Option<u64>,
    /// The text both sides have: sent, or brought.
    same: Option<String>,
    /// Brought while a lock or login screen was shown.
    held: Option<String>,
    on: bool,
    /// The host's: nothing goes in or out while a lock or login screen is
    /// shown. (The viewer's window has the keyboard: its user is there.)
    host: bool,
}

impl<B: Board> Shared<B> {
    fn open(&self) -> bool {
        self.on && (!self.host || self.board.shown())
    }
}

impl<B: Board> Shared<B> {
    /// What is on the clipboard now counts as known.
    fn known(&mut self) {
        self.count = self.board.count();
        self.same = self.board.text().or(self.same.take());
    }

    fn bring(&mut self, text: String) {
        if !self.on || text.is_empty() || text.len() > MOST {
            return;
        }
        if !self.open() {
            self.held = Some(text);
            return;
        }
        if self.same.as_ref() != Some(&text) {
            self.board.set(&text);
            self.count = self.board.count();
            self.same = Some(text);
        }
    }

    /// Text that was copied here since the last look.
    fn news(&mut self) -> Option<String> {
        if !self.open() {
            return None;
        }
        if let Some(text) = self.held.take() {
            self.bring(text);
        }
        let count = self.board.count();
        if count.is_some() && count == self.count {
            return None;
        }
        self.count = count;
        let text = self.board.text().filter(|t| !t.is_empty())?;
        if self.same.as_ref() == Some(&text) {
            return None;
        }
        if text.len() > MOST {
            log::info!("clipboard: {} bytes of text are not sent", text.len());
            // Said once, and not sent back if the other side has it.
            self.same = Some(text);
            return None;
        }
        self.same = Some(text.clone());
        Some(text)
    }
}

/// Shares `board` until `orders` closes or `send` says that nobody takes
/// the text any more. `always`: looks at the clipboard all the time, for
/// text copied from now on; else only when told to ([`Order::Look`]).
pub fn watch(
    board: impl Board,
    always: bool,
    orders: &Receiver<Order>,
    mut send: impl FnMut(String) -> bool,
) {
    let mut shared = Shared {
        board,
        count: None,
        same: None,
        held: None,
        on: true,
        host: always,
    };
    if always {
        shared.known();
    }
    // Where the system does not say that the clipboard changed, each look
    // reads all of its text.
    let every = match (always, shared.count) {
        (true, Some(_)) => Duration::from_millis(300),
        (true, None) => Duration::from_secs(1),
        (false, _) => Duration::MAX,
    };
    loop {
        let order = if every == Duration::MAX {
            orders.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            orders.recv_timeout(every)
        };
        let look = match order {
            Ok(Order::Bring(text)) => {
                shared.bring(text);
                false
            }
            Ok(Order::Share(on)) => {
                // What was copied while it was off stays here.
                if on && !shared.on && always {
                    shared.known();
                }
                shared.on = on;
                shared.held = None;
                false
            }
            Ok(Order::Forget) => {
                (shared.count, shared.same) = (None, None);
                false
            }
            Ok(Order::Look) | Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if look
            && let Some(text) = shared.news()
            && !send(text)
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, mpsc};

    #[derive(Default)]
    struct Fake {
        text: String,
        count: u64,
        counts: bool,
        locked: bool,
        reads: u32,
    }

    #[derive(Clone, Default)]
    struct Pretend(Arc<Mutex<Fake>>);

    impl Pretend {
        fn copy(&self, text: &str) {
            let mut f = self.0.lock().unwrap();
            f.text = text.into();
            f.count += 1;
        }
    }

    impl Board for Pretend {
        fn text(&self) -> Option<String> {
            let mut f = self.0.lock().unwrap();
            f.reads += 1;
            Some(f.text.clone()).filter(|t| !t.is_empty())
        }
        fn set(&self, text: &str) {
            self.copy(text);
        }
        fn count(&self) -> Option<u64> {
            let f = self.0.lock().unwrap();
            f.counts.then_some(f.count)
        }
        fn shown(&self) -> bool {
            !self.0.lock().unwrap().locked
        }
    }

    fn shared(counts: bool) -> (Pretend, Shared<Pretend>) {
        let board = Pretend::default();
        board.0.lock().unwrap().counts = counts;
        let shared = Shared {
            board: board.clone(),
            count: None,
            same: None,
            held: None,
            on: true,
            host: true,
        };
        (board, shared)
    }

    #[test]
    fn copied_text_is_sent_once_and_never_back() {
        for counts in [true, false] {
            let (board, mut s) = shared(counts);
            board.copy("old");
            s.known();
            assert_eq!(s.news(), None, "there before the session");
            board.copy("a");
            assert_eq!(s.news().as_deref(), Some("a"));
            assert_eq!(s.news(), None);
            s.bring("b".into());
            assert_eq!(board.0.lock().unwrap().text, "b");
            assert_eq!(s.news(), None, "the other side's own");
            // X11 tells of the change some time after it.
            board.0.lock().unwrap().count += 1;
            assert_eq!(s.news(), None);
            board.copy("a");
            assert_eq!(s.news().as_deref(), Some("a"), "copied again");
        }
    }

    #[test]
    fn an_unchanged_clipboard_is_not_read() {
        let (board, mut s) = shared(true);
        s.known();
        let reads = board.0.lock().unwrap().reads;
        for _ in 0..5 {
            s.news();
        }
        assert_eq!(board.0.lock().unwrap().reads, reads);
    }

    #[test]
    fn a_locked_screen_shares_nothing_until_it_is_unlocked() {
        let (board, mut s) = shared(true);
        s.known();
        board.0.lock().unwrap().locked = true;
        board.copy("secret");
        assert_eq!(s.news(), None);
        s.bring("mine".into());
        assert_eq!(board.0.lock().unwrap().text, "secret");
        board.0.lock().unwrap().locked = false;
        assert_eq!(s.news(), None);
        assert_eq!(board.0.lock().unwrap().text, "mine");
    }

    #[test]
    fn large_text_stays() {
        let (board, mut s) = shared(true);
        board.copy(&"x".repeat(MOST + 1));
        assert_eq!(s.news(), None);
        s.bring("y".repeat(MOST + 1));
        assert_eq!(board.0.lock().unwrap().text.len(), MOST + 1);
        assert!(board.0.lock().unwrap().text.starts_with('x'));
    }

    #[test]
    fn a_viewer_sends_when_told_to_and_not_while_switched_off() {
        let board = Pretend::default();
        board.0.lock().unwrap().counts = true;
        let (orders, taken) = mpsc::channel();
        let (sent, news) = mpsc::channel();
        let theirs = board.clone();
        let thread = std::thread::spawn(move || {
            watch(theirs, false, &taken, |t| sent.send(t).is_ok());
        });
        let next = || news.recv_timeout(Duration::from_secs(5)).unwrap();
        board.copy("a");
        orders.send(Order::Look).unwrap();
        assert_eq!(next(), "a");
        orders.send(Order::Share(false)).unwrap();
        orders.send(Order::Look).unwrap();
        orders.send(Order::Bring("b".into())).unwrap();
        orders.send(Order::Share(true)).unwrap();
        orders.send(Order::Forget).unwrap();
        orders.send(Order::Look).unwrap();
        assert_eq!(next(), "a", "another session, which does not know it");
        drop(orders);
        thread.join().unwrap();
        assert!(news.try_recv().is_err());
    }
}
