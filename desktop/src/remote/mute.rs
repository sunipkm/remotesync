//! The host's speakers, muted while a session takes the sound: the default
//! output, also when that changes during the session (a headset or a monitor
//! with sound is connected or removed). The systems' parts are in `audio`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::audio;

/// A system's outputs, each known by an ID.
trait Outputs {
    /// The default output.
    fn current(&self) -> Result<String>;
    /// Mutes the default output: which one if this muted it, None if it was
    /// muted already or has to stay on.
    fn mute(&self) -> Result<Option<String>>;
    /// An error if it can't be done now (it is unplugged): tried again later.
    fn unmute(&self, id: &str) -> Result<()>;
}

struct System;

impl Outputs for System {
    fn current(&self) -> Result<String> {
        audio::current_output()
    }

    fn mute(&self) -> Result<Option<String>> {
        audio::mute_output()
    }

    fn unmute(&self, id: &str) -> Result<()> {
        audio::unmute_output(id)
    }
}

/// How often the default output is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How often an output that was unplugged while muted is looked for, after
/// the session.
const AGAIN_EVERY: Duration = Duration::from_secs(20);

/// The file that names the outputs muted here, one a line: what is left in
/// it when RemoteSync stops is unmuted by its next start or session.
fn marker(home: &Path) -> PathBuf {
    home.join("remote-desktop-muted")
}

fn load(home: &Path) -> Vec<String> {
    std::fs::read_to_string(marker(home))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn save(home: &Path, muted: &[String]) {
    let done = if muted.is_empty() {
        match std::fs::remove_file(marker(home)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    } else {
        std::fs::write(marker(home), muted.join("\n"))
    };
    if let Err(e) = done {
        log::warn!("desktop: recording the muted speakers: {e}");
    }
}

/// Unmutes `muted`, but for `keep`: those that stay muted.
fn restore(outputs: &impl Outputs, muted: Vec<String>, keep: Option<&str>) -> Vec<String> {
    muted
        .into_iter()
        .filter(|id| {
            Some(id.as_str()) == keep
                || outputs
                    .unmute(id)
                    .inspect_err(|e| log::debug!("desktop: unmuting an output: {e:#}"))
                    .is_err()
        })
        .collect()
}

/// Mutes the default output, `now`, and unmutes the others of `muted`: those
/// muted from here on.
fn change(outputs: &impl Outputs, muted: Vec<String>, now: &str) -> Vec<String> {
    let mut muted = restore(outputs, muted, Some(now));
    if !muted.iter().any(|id| id == now) {
        match outputs.mute() {
            Ok(Some(id)) => muted.push(id),
            Ok(None) => {}
            Err(e) => log::info!("desktop: the speakers stay on: {e:#}"),
        }
    }
    muted
}

/// The default output as last seen.
#[derive(Default)]
struct Seen {
    output: Option<String>,
    looked: Option<Instant>,
}

impl Seen {
    /// The default output, if it is another one than when last asked; at
    /// most once every [`LOOK_EVERY`].
    fn changed(&mut self, outputs: &impl Outputs, now: Instant) -> Option<String> {
        if self
            .looked
            .is_some_and(|t| now.saturating_duration_since(t) < LOOK_EVERY)
        {
            return None;
        }
        self.looked = Some(now);
        // (None while outputs change.)
        let id = outputs.current().ok()?;
        if self.output.as_ref() == Some(&id) {
            return None;
        }
        self.output = Some(id.clone());
        Some(id)
    }
}

/// The sessions of this process that take sound, and the outputs muted for
/// them.
struct Sessions {
    count: usize,
    muted: Vec<String>,
    seen: Seen,
}

static SESSIONS: Mutex<Sessions> = Mutex::new(Sessions {
    count: 0,
    muted: Vec::new(),
    seen: Seen {
        output: None,
        looked: None,
    },
});

impl Sessions {
    fn begin(&mut self, outputs: &impl Outputs, home: &Path) {
        self.count += 1;
        if self.count == 1 {
            self.muted = restore(outputs, load(home), None);
            self.seen = Seen::default();
            self.look(outputs, home, Instant::now());
        }
    }

    fn look(&mut self, outputs: &impl Outputs, home: &Path, now: Instant) {
        if self.count == 0 {
            return;
        }
        let first = self.seen.output.is_none();
        if let Some(id) = self.seen.changed(outputs, now) {
            if !first {
                log::info!("desktop: the sound goes to another output now");
            }
            self.muted = change(outputs, std::mem::take(&mut self.muted), &id);
            save(home, &self.muted);
        }
    }

    fn end(&mut self, outputs: &impl Outputs, home: &Path) {
        self.count = self.count.saturating_sub(1);
        if self.count == 0 {
            self.muted = restore(outputs, std::mem::take(&mut self.muted), None);
            save(home, &self.muted);
        }
    }

    /// Whether outputs that were unplugged while muted still are to be
    /// unmuted, after the last session: those that are back are by now.
    fn left(&mut self, outputs: &impl Outputs, home: &Path) -> bool {
        if self.count > 0 || self.muted.is_empty() {
            return false;
        }
        let left = restore(outputs, self.muted.clone(), None);
        if left != self.muted {
            log::info!("desktop: unmuted an output that was unplugged during a session");
            save(home, &left);
            self.muted = left;
        }
        !self.muted.is_empty()
    }
}

/// Mutes the default output for a session; dropping the guard unmutes it
/// once no session takes sound. An output muted already stays as it was.
pub struct MuteGuard {
    home: PathBuf,
}

pub fn mute(home: &Path) -> MuteGuard {
    SESSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .begin(&System, home);
    MuteGuard {
        home: home.to_path_buf(),
    }
}

impl Drop for MuteGuard {
    fn drop(&mut self) {
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.end(&System, &self.home);
        if sessions.count > 0 || sessions.muted.is_empty() {
            return;
        }
        // Until they are back, or the next session takes over.
        let home = self.home.clone();
        let spawned = std::thread::Builder::new()
            .name("desktop-unmute".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(AGAIN_EVERY);
                    let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
                    if !sessions.left(&System, &home) {
                        break;
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("desktop: an unplugged output stays muted: {e}");
        }
    }
}

/// Mutes the default output if it is another one by now, and unmutes the
/// last: for a session's sound to call often.
pub fn follow(home: &Path) {
    SESSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .look(&System, home, Instant::now());
}

/// Unmutes what a RemoteSync that stopped mid-session left muted.
pub fn restore_after_crash(home: &Path) {
    let muted = load(home);
    if !muted.is_empty() {
        log::info!("desktop: unmuting the speakers a session left muted");
        save(home, &restore(&System, muted, None));
    }
}

/// As [`mute`], for sessions whose sound is captured by processes of their
/// own: they share `home`'s lock, and the last of them unmutes.
#[cfg(target_os = "linux")]
pub struct SharedMute {
    home: PathBuf,
    lock: std::fs::File,
    seen: Seen,
}

#[cfg(target_os = "linux")]
pub fn mute_shared(home: &Path) -> Result<SharedMute> {
    use rustix::fs::{FlockOperation, flock};
    let mut shared = SharedMute {
        home: home.to_path_buf(),
        lock: std::fs::File::create(home.join("sound.lock"))?,
        seen: Seen::default(),
    };
    // Another process may be ending just now: its mute goes with it, and
    // this one's is tried again.
    for _ in 0..10 {
        let alone = flock(&shared.lock, FlockOperation::NonBlockingLockExclusive).is_ok();
        if alone {
            restore_after_crash(home);
            shared.follow();
        }
        flock(&shared.lock, FlockOperation::LockShared)?;
        if alone || marker(home).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(shared)
}

/// As [`restore_after_crash`], unless a session's process shares `home`
/// now: that one unmutes.
#[cfg(target_os = "linux")]
pub fn restore_shared(home: &Path) -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let lock = std::fs::File::create(home.join("sound.lock"))?;
    if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
        restore_after_crash(home);
    }
    Ok(())
}

/// Whether outputs are muted for a session with this `home`, or still are
/// after one.
#[cfg(target_os = "linux")]
pub fn is_muted(home: &Path) -> bool {
    marker(home).exists()
}

#[cfg(target_os = "linux")]
impl SharedMute {
    /// As [`follow`]. (Another session's process may have done it already.)
    pub fn follow(&mut self) {
        let first = self.seen.output.is_none();
        if let Some(id) = self.seen.changed(&System, Instant::now()) {
            if !first {
                log::info!("desktop: the sound goes to another output now");
            }
            save(&self.home, &change(&System, load(&self.home), &id));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SharedMute {
    fn drop(&mut self) {
        use rustix::fs::{FlockOperation, flock};
        if flock(&self.lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
            save(&self.home, &restore(&System, load(&self.home), None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// Outputs by name, each muted or not; one is the default.
    struct Fake {
        outputs: RefCell<BTreeMap<&'static str, bool>>,
        default: RefCell<&'static str>,
    }

    impl Fake {
        fn new(outputs: &[(&'static str, bool)]) -> Fake {
            Fake {
                outputs: RefCell::new(outputs.iter().copied().collect()),
                default: RefCell::new(outputs[0].0),
            }
        }

        fn plug(&self, name: &'static str, muted: bool) {
            self.outputs.borrow_mut().insert(name, muted);
            *self.default.borrow_mut() = name;
        }

        /// Unplugged: whether it was muted then.
        fn unplug(&self, name: &str, then: &'static str) -> bool {
            *self.default.borrow_mut() = then;
            self.outputs.borrow_mut().remove(name).unwrap()
        }

        fn muted(&self, name: &str) -> bool {
            self.outputs.borrow()[name]
        }
    }

    impl Outputs for Fake {
        fn current(&self) -> Result<String> {
            Ok(self.default.borrow().to_string())
        }

        fn mute(&self) -> Result<Option<String>> {
            let name = *self.default.borrow();
            let was = self.outputs.borrow_mut().insert(name, true);
            Ok((was == Some(false)).then(|| name.to_string()))
        }

        fn unmute(&self, id: &str) -> Result<()> {
            let mut outputs = self.outputs.borrow_mut();
            let muted = outputs
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("unplugged"))?;
            *muted = false;
            Ok(())
        }
    }

    fn sessions() -> Sessions {
        Sessions {
            count: 0,
            muted: Vec::new(),
            seen: Seen::default(),
        }
    }

    #[test]
    fn the_mute_follows_the_default_output() {
        let dir = tempfile::tempdir().unwrap();
        let (home, t0) = (dir.path(), Instant::now());
        let at = |secs| t0 + Duration::from_secs(secs);
        let f = Fake::new(&[("speakers", false)]);
        let mut s = sessions();
        s.begin(&f, home);
        s.begin(&f, home);
        assert!(f.muted("speakers"));
        f.plug("hdmi", false);
        s.look(&f, home, at(2));
        assert!(f.muted("hdmi") && !f.muted("speakers"));
        assert_eq!(load(home), ["hdmi"]);
        s.end(&f, home);
        assert!(f.muted("hdmi"), "still one session");
        s.end(&f, home);
        assert!(!f.muted("hdmi"));
        assert!(!marker(home).exists());
        s.look(&f, home, at(9));
        assert!(!f.muted("hdmi"), "no session any more");
    }

    #[test]
    fn an_output_that_was_muted_already_stays_muted() {
        let dir = tempfile::tempdir().unwrap();
        let f = Fake::new(&[("speakers", false)]);
        let mut s = sessions();
        s.begin(&f, dir.path());
        f.plug("hdmi", true);
        s.look(&f, dir.path(), Instant::now() + LOOK_EVERY);
        s.end(&f, dir.path());
        assert!(f.muted("hdmi") && !f.muted("speakers"));
    }

    #[test]
    fn an_output_unplugged_while_muted_is_unmuted_once_it_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let (home, later) = (dir.path(), Instant::now() + LOOK_EVERY);
        let f = Fake::new(&[("headset", false), ("speakers", false)]);
        let mut s = sessions();
        s.begin(&f, home);
        let was = f.unplug("headset", "speakers");
        assert!(was);
        s.look(&f, home, later);
        s.end(&f, home);
        assert!(!f.muted("speakers"));
        assert_eq!(load(home), ["headset"], "for the next start or session");
        assert!(s.left(&f, home), "looked for");
        f.plug("headset", was);
        assert!(!s.left(&f, home));
        assert!(!f.muted("headset") && load(home).is_empty());
        // Back only during the next session.
        s.begin(&f, home);
        let was = f.unplug("headset", "speakers");
        s.look(&f, home, Instant::now() + LOOK_EVERY);
        s.end(&f, home);
        f.plug("headset", was);
        s.begin(&f, home);
        assert!(f.muted("headset"), "this session's mute");
        s.end(&f, home);
        assert!(!f.muted("headset"));
        assert!(!marker(home).exists());
    }

    /// The default output, on for a test, and muted again after it if it was.
    struct On(Option<String>);

    impl On {
        fn new() -> On {
            let id = System.current().unwrap();
            let was = System.mute().unwrap().is_none();
            System.unmute(&id).unwrap();
            On(was.then_some(id))
        }
    }

    impl Drop for On {
        fn drop(&mut self) {
            if self.0.is_some() {
                let _ = System.mute();
            }
        }
    }

    /// Needs a sound output that can be muted: muted for two sessions at
    /// once, unmuted when both end.
    #[test]
    #[ignore = "mutes this computer's speakers for a moment"]
    fn the_speakers_are_muted_while_sessions_take_sound() {
        let dir = tempfile::tempdir().unwrap();
        // (Muting it says whether it was on.)
        let on = || {
            let muted = System.mute().unwrap();
            if let Some(id) = &muted {
                System.unmute(id).unwrap();
            }
            muted.is_some()
        };
        let _on = On::new();
        assert!(on());
        let a = mute(dir.path());
        let b = mute(dir.path());
        assert!(!on());
        assert!(marker(dir.path()).exists());
        drop(a);
        assert!(!on(), "still one session");
        drop(b);
        assert!(on(), "restored");
        assert!(!marker(dir.path()).exists());
    }

    /// As above, of two processes (each opens the lock itself).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "mutes this computer's speakers for a moment"]
    fn the_last_process_unmutes_the_speakers() {
        let dir = tempfile::tempdir().unwrap();
        let _on = On::new();
        let a = mute_shared(dir.path()).unwrap();
        let b = mute_shared(dir.path()).unwrap();
        assert!(System.mute().unwrap().is_none(), "muted");
        drop(a);
        assert!(System.mute().unwrap().is_none(), "still one session");
        drop(b);
        let id = System.mute().unwrap().expect("restored");
        System.unmute(&id).unwrap();
        assert!(!marker(dir.path()).exists());
    }
}
