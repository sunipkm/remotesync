//! Threads that wait for the node's work (the commands and streams of this
//! computer's programs), and their end before the runtime's: tokio panics in
//! a thread that waits on a runtime that shuts down.

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

use crate::Locked;

/// How long [`Waits::end`] gives the threads to notice.
const END_WAIT: Duration = Duration::from_secs(2);

/// Runs futures on the runtime for threads outside it, until ended.
#[derive(Clone)]
pub struct Waits {
    rt: tokio::runtime::Handle,
    state: Arc<State>,
}

struct State {
    /// How many threads wait now.
    waiting: Mutex<usize>,
    fewer: Condvar,
    ended: watch::Sender<bool>,
}

/// One thread's wait, counted.
struct Counted<'a>(&'a State);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let mut n = self.0.waiting.locked();
        *n = n.saturating_sub(1);
        self.0.fewer.notify_all();
    }
}

impl Waits {
    pub(super) fn new(rt: tokio::runtime::Handle) -> Waits {
        Waits {
            rt,
            state: Arc::new(State {
                waiting: Mutex::new(0),
                fewer: Condvar::new(),
                ended: watch::Sender::new(false),
            }),
        }
    }

    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    /// `work`'s result, waited for on this thread; None if the program ends
    /// first.
    pub fn block_on<F: Future>(&self, work: F) -> Option<F::Output> {
        let mut ended = self.state.ended.subscribe();
        // Counted under the lock [`Waits::end`] takes: it either sees this
        // wait, or this wait sees the end.
        let counted = {
            let mut n = self.state.waiting.locked();
            if *ended.borrow_and_update() {
                return None;
            }
            *n += 1;
            Counted(&self.state)
        };
        // (`work` is dropped in here, with the runtime still there.)
        let r = self.rt.block_on(async move {
            tokio::select! {
                biased;
                r = work => Some(r),
                _ = ended.changed() => None,
            }
        });
        drop(counted);
        r
    }

    /// Ends every wait, now and from now on, and gives the threads a moment
    /// to leave the runtime.
    fn end(&self) {
        let n = self.state.waiting.locked();
        self.state.ended.send_replace(true);
        let (n, _) = self
            .state
            .fewer
            .wait_timeout_while(n, END_WAIT, |n| *n > 0)
            .unwrap_or_else(PoisonError::into_inner);
        if *n > 0 {
            log::warn!("{} commands still run as RemoteSync ends", *n);
        }
    }

    /// Ends the waits when dropped: declared after the runtime, so that they
    /// end before it does.
    pub fn end_on_drop(&self) -> impl Drop + use<> {
        struct End(Waits);
        impl Drop for End {
            fn drop(&mut self) {
                self.0.end();
            }
        }
        End(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Threads that wait as the program ends are let go before the runtime,
    /// whether they sleep, wait for a message, or only begin.
    #[test]
    fn waits_end_before_the_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let waits = Waits::new(rt.handle().clone());
        let end = waits.end_on_drop();
        assert_eq!(waits.block_on(async { 1 }), Some(1));
        let (started, running) = std::sync::mpsc::channel();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (waits, started) = (waits.clone(), started.clone());
                std::thread::spawn(move || {
                    started.send(()).unwrap();
                    if i % 2 == 0 {
                        // Again and again, as a relay does.
                        while waits
                            .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await })
                            .is_some()
                        {}
                        None
                    } else {
                        waits.block_on(async { tokio::time::sleep(Duration::from_secs(600)).await })
                    }
                })
            })
            .collect();
        for _ in 0..8 {
            running.recv().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
        drop(end);
        drop(rt);
        for t in threads {
            assert_eq!(t.join().expect("no thread panics"), None);
        }
        assert_eq!(waits.block_on(async { 1 }), None);
    }
}
