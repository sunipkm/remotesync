//! The devices of the user's choice, kept open.

use crate::call::devices::{Devices, Listed, Plan};
use anyhow::Result;
use remotesync_core::config::Calls;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Open, Sound, locked};

/// How often the devices are looked at, and how often listed anew.
const LOOK: Duration = Duration::from_millis(250);
const LIST: Duration = Duration::from_secs(2);
/// Cameras are listed with every so many lists of sound devices.
const CAMERAS_EVERY: u32 = 3;
/// After a device failed, how long until it is opened again: twice as long
/// each time, up to the most, and as at first once it lasted that long.
pub(super) const AGAIN: Duration = Duration::from_millis(500);
const AGAIN_MOST: Duration = Duration::from_secs(60);

/// Which sides are wanted.
#[derive(Debug, Clone, Copy)]
pub struct Sides {
    pub microphone: bool,
    pub speakers: bool,
}

/// Keeps the microphone and speakers of the user's choice open, until
/// dropped or stopped.
pub struct Keeper {
    stop: Mutex<Option<Sender<()>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    now: Arc<Mutex<Option<Devices>>>,
}

impl Keeper {
    /// `captured` and `pull` serve every device opened in turn. `cameras`:
    /// lists them as well.
    pub fn start(
        sound: Arc<dyn Sound>,
        home: &Path,
        sides: Sides,
        cameras: bool,
        captured: impl FnMut(&[i16]) + Send + 'static,
        pull: impl FnMut(&mut [i16]) + Send + 'static,
    ) -> Result<Keeper> {
        let (stop, stopped) = mpsc::channel();
        let now = Arc::new(Mutex::new(None));
        let keeping = Keeping {
            sound,
            home: home.to_path_buf(),
            sides,
            cameras,
            captured: Arc::new(Mutex::new(captured)),
            pull: Arc::new(Mutex::new(pull)),
            now: now.clone(),
        };
        let thread = std::thread::Builder::new()
            .name("call-devices".into())
            .spawn(move || keeping.run(&stopped))?;
        Ok(Keeper {
            stop: Mutex::new(Some(stop)),
            thread: Mutex::new(Some(thread)),
            now,
        })
    }

    /// The devices, and the ones in use; `None` until they were opened.
    pub fn devices(&self) -> Option<Devices> {
        locked(&self.now).clone()
    }

    /// Closes the devices, and waits until they are. Again: nothing.
    pub fn stop(&self) {
        locked(&self.stop).take();
        if let Some(t) = locked(&self.thread).take() {
            let _ = t.join();
        }
    }
}

impl Drop for Keeper {
    /// Closed without waiting.
    fn drop(&mut self) {
        locked(&self.stop).take();
    }
}

type ToCaptured = dyn FnMut(&[i16]) + Send;
type ToPull = dyn FnMut(&mut [i16]) + Send;

struct Keeping {
    sound: Arc<dyn Sound>,
    home: PathBuf,
    sides: Sides,
    cameras: bool,
    captured: Arc<Mutex<ToCaptured>>,
    pull: Arc<Mutex<ToPull>>,
    now: Arc<Mutex<Option<Devices>>>,
}

/// What is open: which devices, since when, and which sides worked then.
struct Opened {
    plan: Plan,
    at: Instant,
    worked: (bool, bool),
    open: Box<dyn Open>,
}

impl Keeping {
    fn open(&self, plan: Plan) -> Opened {
        let (captured, pull) = (self.captured.clone(), self.pull.clone());
        let open = self.sound.open(
            &plan,
            Box::new(move |samples| (locked(&captured))(samples)),
            Box::new(move |out| (locked(&pull))(out)),
        );
        let worked = (open.microphone(), open.speakers());
        let say = |c: &Option<crate::call::devices::Chosen>, works: bool| match c {
            None => "none".to_string(),
            Some(c) if works => c.id.clone(),
            Some(c) => format!("{} (did not open)", c.id),
        };
        log::info!(
            "call: microphone: {}, speakers: {}",
            say(&plan.microphone, worked.0),
            say(&plan.speakers, worked.1)
        );
        Opened {
            plan,
            at: Instant::now(),
            worked,
            open,
        }
    }

    fn run(&self, stopped: &Receiver<()>) {
        let mut chosen = Calls::default();
        let mut listed = Listed::default();
        let mut cameras = Vec::new();
        let mut lists = 0u32;
        let mut listed_at: Option<Instant> = None;
        let mut opened: Option<Opened> = None;
        let mut again = AGAIN;
        loop {
            // Unreadable (being written, say): as before.
            if let Some(c) = Calls::read(&self.home) {
                chosen = c;
            }
            let failed = opened.as_ref().is_some_and(|o| {
                (o.worked.0 && !o.open.microphone()) || (o.worked.1 && !o.open.speakers())
            });
            if failed || listed_at.is_none_or(|at| at.elapsed() >= LIST) {
                listed = self.sound.list();
                if self.cameras && lists.is_multiple_of(CAMERAS_EVERY) {
                    cameras = crate::call::camera::list();
                }
                lists = lists.wrapping_add(1);
                listed_at = Some(Instant::now());
            }
            let used = opened.as_ref().map(|o| o.plan.clone()).unwrap_or_default();
            let mut plan = Plan::of(&chosen, &listed, &used);
            if !self.sides.microphone {
                plan.microphone = None;
            }
            if !self.sides.speakers {
                plan.speakers = None;
            }
            let lasted = opened.as_ref().map(|o| o.at.elapsed());
            let retry = failed && lasted.is_some_and(|l| l >= again);
            if retry {
                again = if lasted.is_some_and(|l| l >= AGAIN_MOST) {
                    AGAIN
                } else {
                    (again * 2).min(AGAIN_MOST)
                };
            }
            if retry || opened.as_ref().is_none_or(|o| o.plan != plan) {
                // The old ones first: some devices open once only.
                drop(opened.take());
                opened = Some(self.open(plan));
            }
            if let Some(o) = &opened {
                let used = |c: &Option<crate::call::devices::Chosen>, works: bool| {
                    c.as_ref().filter(|_| works).map(|c| c.id.clone())
                };
                *locked(&self.now) = Some(Devices {
                    microphones: listed.microphones.clone(),
                    speakers: listed.speakers.clone(),
                    cameras: cameras.clone(),
                    microphone: used(&o.plan.microphone, o.open.microphone()),
                    speaker: used(&o.plan.speakers, o.open.speakers()),
                });
            }
            match stopped.recv_timeout(LOOK) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return,
            }
        }
    }
}
