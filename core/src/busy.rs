//! What a restart of this RemoteSync would cut off: an automatic update
//! waits for it to end (see `update/`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Locked;
use crate::node::{Node, TransferState};

/// The sessions other devices have open on this one.
#[derive(Default)]
pub(crate) struct Open {
    /// Remote desktop.
    pub desktops: Count,
    /// SSH, through a tunnel.
    pub ssh: Count,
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
