//! Key repeat for injected keys, where the system doesn't repeat them by
//! itself (macOS, Windows: their repeat comes from the keyboard's driver,
//! and injected keys have none). The sharing side drops its own repeats, so
//! the receiving side repeats a held key with its own delay and rate, as a
//! keyboard plugged into it would: the last key pressed, until it's let go
//! or another key is pressed.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Default)]
struct State {
    key: Option<u16>,
    /// Bumped on every change: a wait that sees it change stops.
    generation: u64,
    quit: bool,
}

pub(crate) struct Repeater {
    shared: Arc<(Mutex<State>, Condvar)>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Repeater {
    /// `fire(key)` sends one repeat of `key` (a platform key code).
    pub fn new(delay: Duration, every: Duration, fire: impl Fn(u16) + Send + 'static) -> Repeater {
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let s = shared.clone();
        let _ = std::thread::Builder::new()
            .name("key-repeat".into())
            .spawn(move || run(&s, delay, every, fire));
        Repeater { shared }
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let (m, cv) = &*self.shared;
        let mut st = lock(m);
        f(&mut st);
        st.generation += 1;
        cv.notify_all();
    }

    /// `key` went down: it repeats (instead of any other) until released.
    pub fn press(&self, key: u16) {
        self.change(|st| st.key = Some(key));
    }

    /// `key` went up: it stops, if it's the one repeating.
    pub fn release(&self, key: u16) {
        self.change(|st| {
            if st.key == Some(key) {
                st.key = None;
            }
        });
    }

    /// Nothing repeats.
    pub fn stop(&self) {
        self.change(|st| st.key = None);
    }
}

impl Drop for Repeater {
    fn drop(&mut self) {
        self.change(|st| st.quit = true);
    }
}

fn run(shared: &(Mutex<State>, Condvar), delay: Duration, every: Duration, fire: impl Fn(u16)) {
    let (m, cv) = shared;
    let mut st = lock(m);
    loop {
        while st.key.is_none() && !st.quit {
            st = cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        if st.quit {
            return;
        }
        let (Some(key), generation) = (st.key, st.generation) else {
            continue;
        };
        let mut wait = delay;
        loop {
            let (s, timeout) = cv
                .wait_timeout_while(st, wait, |s| s.generation == generation && !s.quit)
                .unwrap_or_else(|p| p.into_inner());
            st = s;
            if !timeout.timed_out() {
                break; // released, another key, or quitting
            }
            drop(st);
            fire(key);
            st = lock(m);
            if st.generation != generation {
                break;
            }
            wait = every;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn repeats_while_held_and_stops_on_release() {
        let fired = Arc::new(AtomicUsize::new(0));
        let f = fired.clone();
        let r = Repeater::new(
            Duration::from_millis(60),
            Duration::from_millis(20),
            move |k| {
                assert_eq!(k, 4);
                f.fetch_add(1, Ordering::SeqCst);
            },
        );
        r.press(4);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(fired.load(Ordering::SeqCst), 0, "not before the delay");
        std::thread::sleep(Duration::from_millis(100));
        let n = fired.load(Ordering::SeqCst);
        assert!(n >= 2, "repeating: {n}");
        r.release(4);
        std::thread::sleep(Duration::from_millis(30));
        let after = fired.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(fired.load(Ordering::SeqCst), after, "stopped");
        // Releasing another key doesn't stop the one repeating.
        r.press(4);
        r.release(5);
        std::thread::sleep(Duration::from_millis(120));
        assert!(fired.load(Ordering::SeqCst) > after);
        r.stop();
    }
}
