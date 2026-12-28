//! What a restart of this RemoteSync would cut off: an automatic update
//! waits for it to end (see `update/`). Also which devices this one has a
//! remote desktop session with, either way: they share no desk meanwhile.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Locked;
use crate::node::{Node, TransferState};

/// The sessions other devices have open on this one.
#[derive(Default)]
pub(crate) struct Open {
    /// Remote desktop.
    pub desktops: Count,
    /// SSH, through a tunnel.
    pub ssh: Count,
    /// Remote desktop, of this device's screen or another's: each session's
    /// start and the other device (an ID).
    with: Mutex<Vec<(Instant, String)>>,
}

/// A session counts once it lasted this long: one that is refused ends
/// sooner.
const SETTLED: Duration = Duration::from_secs(1);

/// A remote desktop session with a device, until dropped.
pub(crate) struct Session {
    node: Arc<Node>,
    began: Instant,
    peer: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        {
            let mut with = self.node.open.with.locked();
            let this =
                |(began, peer): &(Instant, String)| *began == self.began && *peer == self.peer;
            if let Some(at) = with.iter().position(this) {
                with.remove(at);
            }
        }
        self.node.notify();
    }
}

/// How many are open.
#[derive(Default, Clone)]
pub(crate) struct Count(Arc<AtomicUsize>);

/// One that is open, until dropped.
pub(crate) struct Counted(Count);

impl Count {
    pub fn one(&self) -> Counted {
        self.0.fetch_add(1, Ordering::Relaxed);
        Counted(self.clone())
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What is going on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    Transfer,
    Desktop,
    Ssh,
}

impl Busy {
    const ALL: [Busy; 3] = [Busy::Transfer, Busy::Desktop, Busy::Ssh];

    /// As the control socket says it.
    pub fn word(self) -> &'static str {
        match self {
            Busy::Transfer => "transfer",
            Busy::Desktop => "desktop",
            Busy::Ssh => "ssh",
        }
    }

    pub fn from_word(word: &str) -> Option<Busy> {
        Busy::ALL.into_iter().find(|b| b.word() == word.trim())
    }

    pub fn text(self) -> &'static str {
        match self {
            Busy::Transfer => "a transfer is running",
            Busy::Desktop => "a remote desktop session is open",
            Busy::Ssh => "an SSH connection is open",
        }
    }
}

impl Node {
    /// A remote desktop session with `peer` begins, on either's screen.
    /// None as this node goes.
    pub(crate) fn desktop_session(&self, peer: &str) -> Option<Session> {
        let this = self.me.upgrade()?;
        let began = Instant::now();
        self.open.with.locked().push((began, peer.to_string()));
        let (node, device) = (this.clone(), peer.to_string());
        self.rt.spawn(async move {
            tokio::time::sleep(SETTLED).await;
            if node.has_desktop_session(&device) {
                if let Some(s) = node.sharing() {
                    s.remote_desktop_began();
                }
                node.notify();
            }
        });
        Some(Session {
            node: this,
            began,
            peer: peer.to_string(),
        })
    }

    /// Whether `peer` views or controls this device's screen, or this
    /// device `peer`'s.
    pub fn has_desktop_session(&self, peer: &str) -> bool {
        self.open
            .with
            .locked()
            .iter()
            .any(|(began, p)| p == peer && began.elapsed() >= SETTLED)
    }

    pub fn busy(&self) -> Option<Busy> {
        let moving = self.transfers.locked().iter().any(|t| {
            matches!(
                t.state(),
                TransferState::Running | TransferState::Waiting(_)
            )
        });
        if moving {
            Some(Busy::Transfer)
        } else if self.open.desktops.any() {
            Some(Busy::Desktop)
        } else if self.open.ssh.any() {
            Some(Busy::Ssh)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_session_counts_until_it_ends() {
        let c = Count::default();
        assert!(!c.any());
        let (a, b) = (c.one(), c.one());
        drop(a);
        assert!(c.any());
        drop(b);
        assert!(!c.any());
        for b in Busy::ALL {
            assert_eq!(Busy::from_word(&format!("{}\n", b.word())), Some(b));
        }
        assert_eq!(Busy::from_word("bad request"), None);
    }
}
