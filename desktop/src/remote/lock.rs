//! Locks this computer when remote desktop ends: when the last session
//! that controlled it does (sessions that only viewed don't count). At once
//! if the viewer closed its window; after [`GRACE`] if the connection was
//! lost, unless a device controls it again by then.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_core::Locked;

/// How long a lost connection has to come back.
const GRACE: Duration = Duration::from_secs(30);

type Check = Box<dyn Fn() -> bool + Send + Sync>;
type Act = Box<dyn Fn() + Send + Sync>;

pub struct LockOnEnd {
    rt: tokio::runtime::Handle,
    /// The setting, looked at when the time comes.
    wanted: Check,
    lock: Act,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Sessions controlling this computer now.
    controlling: usize,
    /// Counts the sessions that ever did: a later one calls off a lock that
    /// waits.
    started: u64,
}

impl LockOnEnd {
    pub fn new(
        rt: tokio::runtime::Handle,
        wanted: impl Fn() -> bool + Send + Sync + 'static,
        lock: impl Fn() + Send + Sync + 'static,
    ) -> Arc<LockOnEnd> {
        Arc::new(LockOnEnd {
            rt,
            wanted: Box::new(wanted),
            lock: Box::new(lock),
            state: Mutex::default(),
        })
    }

    /// A session controls this computer, until the value is dropped.
    pub fn control(self: &Arc<Self>) -> Controlling {
        let mut st = self.state.locked();
        st.controlling += 1;
        st.started += 1;
        Controlling {
            on: self.clone(),
            closed: AtomicBool::new(false),
        }
    }
}

/// See [`LockOnEnd::control`].
pub struct Controlling {
    on: Arc<LockOnEnd>,
    closed: AtomicBool,
}

impl Controlling {
    /// The viewer ended the session itself.
    pub fn closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

impl Drop for Controlling {
    fn drop(&mut self) {
        let started = {
            let mut st = self.on.state.locked();
            st.controlling = st.controlling.saturating_sub(1);
            if st.controlling > 0 {
                return;
            }
            st.started
        };
        let on = self.on.clone();
        let closed = self.closed.load(Ordering::Relaxed);
        self.on.rt.spawn(async move {
            if !closed {
                tokio::time::sleep(GRACE).await;
            }
            // Not from another session's time: that one's end decides.
            if on.state.locked().started == started && (on.wanted)() {
                (on.lock)();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// The locks asked for, with the setting `wanted`.
    fn counted(wanted: bool) -> (Arc<LockOnEnd>, Arc<AtomicUsize>) {
        let locks = Arc::new(AtomicUsize::new(0));
        let n = locks.clone();
        let on = LockOnEnd::new(
            tokio::runtime::Handle::current(),
            move || wanted,
            move || {
                n.fetch_add(1, Ordering::Relaxed);
            },
        );
        (on, locks)
    }

    async fn after(secs: u64) {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn closing_the_last_window_locks_at_once() {
        let (on, locks) = counted(true);
        let (one, two) = (on.control(), on.control());
        one.closed();
        drop(one);
        after(60).await;
        assert_eq!(locks.load(Ordering::Relaxed), 0, "another still controls");
        two.closed();
        drop(two);
        after(1).await;
        assert_eq!(locks.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_connection_has_time_to_come_back() {
        let (on, locks) = counted(true);
        drop(on.control());
        after(20).await;
        let again = on.control();
        after(60).await;
        assert_eq!(locks.load(Ordering::Relaxed), 0, "it came back");
        drop(again);
        after(29).await;
        assert_eq!(locks.load(Ordering::Relaxed), 0);
        after(2).await;
        assert_eq!(locks.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_locks_with_the_setting_off() {
        let (on, locks) = counted(false);
        let c = on.control();
        c.closed();
        drop(c);
        after(60).await;
        assert_eq!(locks.load(Ordering::Relaxed), 0);
    }
}
