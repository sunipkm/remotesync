//! The console agent's protocol. On Windows a user's node can run as a
//! service, in session 0, which has no desktop: the supervisor (see
//! `winservice.rs`) starts an agent in the console session, as SYSTEM, which
//! does the keyboard and mouse there, administrator windows and UAC prompts
//! included. To the node it's a [`Desktop`] like any other: [`AgentDesktop`]
//! forwards each call to the agent, which runs it on the real desktop
//! ([`serve`]) and sends captured input back as it comes.
//!
//! On the wire: frames of a little-endian `u32` length and a postcard
//! message, a [`Call`] from the node, a [`Msg`] back (an answer, in order,
//! or a captured [`Event`] at any time).

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use remotesync_input::{Access, Bounds, Capture, Desktop, Event, Exit};
use serde::{Deserialize, Serialize};

use crate::Locked;

/// This protocol's version: the agent and the node must speak the same.
pub const VERSION: u32 = 1;
/// Largest frame (a clipboard's text is the big one).
const FRAME_MAX: usize = 4 << 20;
/// How long a call may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
/// How soon to try the agent again after it couldn't be reached.
const RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize)]
pub enum Call {
    Hello {
        version: u32,
    },
    Bounds,
    Displays,
    Pointer,
    Warp {
        x: i32,
        y: i32,
    },
    Inject(Event),
    ReleaseAll,
    Access,
    RequestAccess,
    SetExits(Vec<Exit>),
    Capture,
    /// Ends the capture, with the pointer put at `to` if given.
    Uncapture {
        to: Option<(i32, i32)>,
    },
    ClipboardGet,
    ClipboardSet(String),
    /// To the service, from the user's app or installer (not to the agent):
    /// start `user`'s RemoteSync that runs from startup, now.
    StartNode {
        user: String,
    },
    /// To the service: don't start it again for a while (an installer is
    /// replacing the program).
    HoldNode {
        user: String,
    },
    /// Whether no one has used the console for `secs` (see
    /// `remotesync_input::idle`).
    IdleFor {
        secs: u64,
    },
    /// Keep the console's display on, or not (see `remotesync_input::awake`).
    KeepAwake(bool),
    /// Input from elsewhere arrived.
    UserActive,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Msg {
    Done,
    Bounds(Bounds),
    Displays(Vec<Bounds>),
    Point((i32, i32)),
    Access(Access),
    /// Whether ending the capture put the pointer where asked.
    Released(bool),
    Text(Option<String>),
    Failed(String),
    /// Captured input, not an answer.
    Event(Event),
    Idle(Option<bool>),
}

pub fn write_frame<T: Serialize>(w: &mut impl Write, v: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<T: for<'a> Deserialize<'a>>(r: &mut impl Read) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    Ok(postcard::from_bytes(&buf)?)
}

/// The agent's side: answers the node's calls on `desktop` until the node
/// goes away, then gives back anything held or captured.
pub fn serve(
    desktop: &dyn Desktop,
    mut r: impl Read,
    w: impl Write + Send + 'static,
) -> Result<()> {
    let w = Arc::new(Mutex::new(w));
    let mut capture: Option<Box<dyn Capture>> = None;
    let mut greeted = false;
    let result = loop {
        let call: Call = match read_frame(&mut r) {
            Ok(c) => c,
            Err(_) => break Ok(()), // the node went away
        };
        let msg = match call {
            Call::Hello { version } if version == VERSION => {
                greeted = true;
                Msg::Done
            }
            Call::Hello { version } => Msg::Failed(format!(
                "the console agent speaks version {VERSION}, not {version}: update RemoteSync's service"
            )),
            _ if !greeted => break Err(anyhow!("no hello")),
            Call::Bounds => answer(desktop.bounds(), Msg::Bounds),
            Call::Displays => answer(desktop.displays(), Msg::Displays),
            Call::Pointer => answer(desktop.pointer(), Msg::Point),
            Call::Warp { x, y } => answer(desktop.warp(x, y), |()| Msg::Done),
            Call::Inject(e) => answer(desktop.inject(&e), Msg::Point),
            Call::ReleaseAll => {
                desktop.release_all();
                Msg::Done
            }
            Call::Access => Msg::Access(desktop.access()),
            Call::RequestAccess => {
                desktop.request_access();
                Msg::Done
            }
            Call::SetExits(exits) => {
                desktop.set_exits(&exits);
                Msg::Done
            }
            Call::Capture if capture.is_some() => Msg::Failed("already capturing".into()),
            Call::Capture => {
                let out = w.clone();
                let sink = Box::new(move |e: Event| {
                    let _ = write_frame(&mut *out.locked(), &Msg::Event(e));
                });
                match desktop.capture(sink) {
                    Ok(c) => {
                        capture = Some(c);
                        Msg::Done
                    }
                    Err(e) => Msg::Failed(format!("{e:#}")),
                }
            }
            Call::Uncapture { to } => {
                let placed = match (capture.take(), to) {
                    (Some(mut c), Some((x, y))) => c.release_to(x, y),
                    _ => false,
                };
                Msg::Released(placed)
            }
            Call::ClipboardGet => Msg::Text(remotesync_input::clipboard_text()),
            Call::IdleFor { secs } => {
                Msg::Idle(remotesync_input::idle::idle_for(Duration::from_secs(secs)))
            }
            Call::KeepAwake(on) => {
                remotesync_input::awake::set(on);
                Msg::Done
            }
            Call::UserActive => {
                remotesync_input::awake::user_active();
                Msg::Done
            }
            Call::ClipboardSet(text) => {
                remotesync_input::set_clipboard_text(&text);
                Msg::Done
            }
            Call::StartNode { .. } | Call::HoldNode { .. } => {
                Msg::Failed("that's for the service".into())
            }
        };
        if write_frame(&mut *w.locked(), &msg).is_err() {
            break Ok(());
        }
    };
    drop(capture);
    desktop.release_all();
    result
}

fn answer<T>(r: Result<T>, ok: impl FnOnce(T) -> Msg) -> Msg {
    match r {
        Ok(v) => ok(v),
        Err(e) => Msg::Failed(format!("{e:#}")),
    }
}

type Sink = Box<dyn FnMut(Event) + Send>;
type Duplex = (Box<dyn Read + Send>, Box<dyn Write + Send>);
type Connect = Box<dyn Fn() -> Result<Duplex> + Send + Sync>;

/// A connection to the agent.
struct Link {
    w: Box<dyn Write + Send>,
    answers: mpsc::Receiver<Msg>,
    alive: Arc<AtomicBool>,
}

struct Inner {
    connect: Connect,
    link: Mutex<Option<Link>>,
    /// After a refused connection (this user isn't on the screen, no
    /// service), when to try again: callers poll often.
    retry: Mutex<Option<(std::time::Instant, String)>>,
    /// Where captured input goes while capturing.
    sink: Arc<Mutex<Option<Sink>>>,
    /// The capture ended without being dropped (the agent went away).
    lost: Arc<AtomicBool>,
}

/// The node's side: the console's desktop, through the agent. Connects (and
/// connects again, after the agent went away: the console changed hands,
/// or the service restarted) as calls need it.
#[derive(Clone)]
pub struct AgentDesktop(Arc<Inner>);

impl AgentDesktop {
    pub fn new(connect: impl Fn() -> Result<Duplex> + Send + Sync + 'static) -> AgentDesktop {
        AgentDesktop(Arc::new(Inner {
            connect: Box::new(connect),
            link: Mutex::new(None),
            retry: Mutex::new(None),
            sink: Arc::new(Mutex::new(None)),
            lost: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn open(&self) -> Result<Link> {
        let (mut r, w) = (self.0.connect)()?;
        let (tx, answers) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (sink, lost, a) = (self.0.sink.clone(), self.0.lost.clone(), alive.clone());
        std::thread::Builder::new()
            .name("console-agent".into())
            .spawn(move || {
                while let Ok(msg) = read_frame::<Msg>(&mut r) {
                    match msg {
                        Msg::Event(e) => {
                            if let Some(s) = sink.locked().as_mut() {
                                s(e);
                            }
                        }
                        other => {
                            if tx.send(other).is_err() {
                                break;
                            }
                        }
                    }
                }
                a.store(false, Ordering::Relaxed);
                if sink.locked().take().is_some() {
                    lost.store(true, Ordering::Relaxed);
                }
            })?;
        let mut link = Link { w, answers, alive };
        match Self::exchange(&mut link, &Call::Hello { version: VERSION })? {
            Msg::Done => Ok(link),
            Msg::Failed(e) => bail!("{e}"),
            other => bail!("the console agent said {other:?}"),
        }
    }

    fn exchange(link: &mut Link, call: &Call) -> Result<Msg> {
        write_frame(&mut link.w, call)?;
        link.answers
            .recv_timeout(ANSWER_TIMEOUT)
            .map_err(|_| anyhow!("the console agent didn't answer"))
    }

    fn call(&self, call: &Call) -> Result<Msg> {
        let mut guard = self.0.link.locked();
        if !guard
            .as_ref()
            .is_some_and(|l| l.alive.load(Ordering::Relaxed))
        {
            *guard = None;
            if let Some((at, e)) = &*self.0.retry.locked()
                && std::time::Instant::now() < *at
            {
                bail!("{e}");
            }
            match self.open() {
                Ok(link) => {
                    if self.0.retry.locked().take().is_some() {
                        log::info!("keyboard and mouse: the console agent is back");
                    }
                    *guard = Some(link);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let mut retry = self.0.retry.locked();
                    // Said once, until it changes.
                    if retry.as_ref().is_none_or(|(_, m)| *m != msg) {
                        log::warn!("keyboard and mouse: the console agent: {msg}");
                    }
                    *retry = Some((std::time::Instant::now() + RETRY, msg));
                    return Err(e);
                }
            }
        }
        let Some(link) = guard.as_mut() else {
            bail!("no console agent");
        };
        match Self::exchange(link, call) {
            Ok(Msg::Failed(e)) => Err(anyhow!("{e}")),
            Ok(msg) => Ok(msg),
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }

    pub fn clipboard_text(&self) -> Option<String> {
        match self.call(&Call::ClipboardGet) {
            Ok(Msg::Text(t)) => t,
            _ => None,
        }
    }

    pub fn idle_for(&self, threshold: Duration) -> Option<bool> {
        match self.call(&Call::IdleFor {
            secs: threshold.as_secs(),
        }) {
            Ok(Msg::Idle(i)) => i,
            _ => None,
        }
    }

    pub fn set_clipboard_text(&self, text: &str) {
        if let Err(e) = self.call(&Call::ClipboardSet(text.into())) {
            log::warn!("clipboard: {e:#}");
        }
    }
}

fn unexpected<T>(msg: Msg) -> Result<T> {
    bail!("the console agent answered {msg:?}")
}

impl Desktop for AgentDesktop {
    fn bounds(&self) -> Result<Bounds> {
        match self.call(&Call::Bounds)? {
            Msg::Bounds(b) => Ok(b),
            m => unexpected(m),
        }
    }

    fn displays(&self) -> Result<Vec<Bounds>> {
        match self.call(&Call::Displays)? {
            Msg::Displays(d) => Ok(d),
            m => unexpected(m),
        }
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        match self.call(&Call::Pointer)? {
            Msg::Point(p) => Ok(p),
            m => unexpected(m),
        }
    }

    fn warp(&self, x: i32, y: i32) -> Result<()> {
        self.call(&Call::Warp { x, y }).map(|_| ())
    }

    fn inject(&self, event: &Event) -> Result<(i32, i32)> {
        match self.call(&Call::Inject(*event))? {
            Msg::Point(p) => Ok(p),
            m => unexpected(m),
        }
    }

    fn release_all(&self) {
        let _ = self.call(&Call::ReleaseAll);
    }

    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> Result<Box<dyn Capture>> {
        self.0.lost.store(false, Ordering::Relaxed);
        *self.0.sink.locked() = Some(sink);
        if let Err(e) = self.call(&Call::Capture) {
            *self.0.sink.locked() = None;
            return Err(e);
        }
        Ok(Box::new(AgentCapture {
            desk: self.clone(),
            done: false,
        }))
    }

    fn access(&self) -> Access {
        match self.call(&Call::Access) {
            Ok(Msg::Access(a)) => a,
            _ => Access {
                inject: false,
                capture: false,
            },
        }
    }

    fn request_access(&self) {
        let _ = self.call(&Call::RequestAccess);
    }

    fn set_exits(&self, exits: &[Exit]) {
        let _ = self.call(&Call::SetExits(exits.to_vec()));
    }
}

struct AgentCapture {
    desk: AgentDesktop,
    done: bool,
}

impl AgentCapture {
    fn end(&mut self, to: Option<(i32, i32)>) -> bool {
        if std::mem::replace(&mut self.done, true) {
            return false;
        }
        *self.desk.0.sink.locked() = None;
        matches!(
            self.desk.call(&Call::Uncapture { to }),
            Ok(Msg::Released(true))
        )
    }
}

impl Capture for AgentCapture {
    fn release_to(&mut self, x: i32, y: i32) -> bool {
        self.end(Some((x, y)))
    }

    fn ended(&self) -> bool {
        self.desk.0.lost.load(Ordering::Relaxed)
    }
}

impl Drop for AgentCapture {
    fn drop(&mut self) {
        self.end(None);
    }
}

/// The console's desktop when this node can't reach one itself: on Windows,
/// a node in session 0 (run as a service) goes through the console agent.
/// `None` elsewhere.
pub fn agent_desktop() -> Option<AgentDesktop> {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        static AGENT: OnceLock<Option<AgentDesktop>> = OnceLock::new();
        AGENT
            .get_or_init(|| {
                crate::winservice::in_session_zero()
                    .then(|| AgentDesktop::new(crate::winservice::connect_console))
            })
            .clone()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The clipboard's text: the console's, through the agent, when there's one.
pub fn clipboard_text() -> Option<String> {
    match agent_desktop() {
        Some(a) => a.clipboard_text(),
        None => remotesync_input::clipboard_text(),
    }
}

/// Keeps the display on (or not): on the console's, through the agent,
/// from a service's node.
pub fn keep_awake(on: bool) {
    match agent_desktop() {
        Some(a) => {
            let _ = a.call(&Call::KeepAwake(on));
        }
        None => remotesync_input::awake::set(on),
    }
}

/// Input from elsewhere arrived (wakes the display where input doesn't).
pub fn user_active() {
    match agent_desktop() {
        Some(a) => {
            let _ = a.call(&Call::UserActive);
        }
        None => remotesync_input::awake::user_active(),
    }
}

/// Whether no one has used this computer for `threshold`: on the
/// console, through the agent, from a service's node.
pub fn idle_for(threshold: Duration) -> Option<bool> {
    match agent_desktop() {
        Some(a) => a.idle_for(threshold),
        None => remotesync_input::idle::idle_for(threshold),
    }
}

pub fn set_clipboard_text(text: &str) {
    match agent_desktop() {
        Some(a) => a.set_clipboard_text(text),
        None => remotesync_input::set_clipboard_text(text),
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::os::unix::net::UnixStream;

    /// A desktop that records what it's asked.
    #[derive(Default)]
    struct Fake {
        at: Mutex<(i32, i32)>,
        injected: Mutex<Vec<Event>>,
        sink: Arc<Mutex<Option<Sink>>>,
    }

    struct FakeCapture(Arc<Mutex<Option<Sink>>>);
    impl Capture for FakeCapture {
        fn release_to(&mut self, _x: i32, _y: i32) -> bool {
            true
        }
    }
    impl Drop for FakeCapture {
        fn drop(&mut self) {
            *self.0.locked() = None;
        }
    }

    impl Desktop for Fake {
        fn bounds(&self) -> Result<Bounds> {
            Ok(Bounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            })
        }
        fn displays(&self) -> Result<Vec<Bounds>> {
            Ok(vec![self.bounds()?])
        }
        fn pointer(&self) -> Result<(i32, i32)> {
            Ok(*self.at.locked())
        }
        fn warp(&self, x: i32, y: i32) -> Result<()> {
            if x < 0 {
                bail!("off the screen");
            }
            *self.at.locked() = (x, y);
            Ok(())
        }
        fn inject(&self, e: &Event) -> Result<(i32, i32)> {
            self.injected.locked().push(*e);
            Ok(*self.at.locked())
        }
        fn release_all(&self) {}
        fn capture(&self, sink: Sink) -> Result<Box<dyn Capture>> {
            *self.sink.locked() = Some(sink);
            Ok(Box::new(FakeCapture(self.sink.clone())))
        }
        fn access(&self) -> Access {
            Access {
                inject: true,
                capture: true,
            }
        }
        fn request_access(&self) {}
    }

    #[test]
    fn a_desktop_through_the_agent() {
        let fake = Arc::new(Fake::default());
        let served = fake.clone();
        let agent = AgentDesktop::new(move || {
            let (node, agent) = UnixStream::pair()?;
            let served = served.clone();
            std::thread::spawn(move || {
                let w = agent.try_clone().unwrap();
                let _ = serve(&*served, agent, w);
            });
            Ok((Box::new(node.try_clone()?) as _, Box::new(node) as _))
        });

        assert_eq!(agent.bounds().unwrap().width, 1920);
        agent.warp(10, 20).unwrap();
        assert_eq!(agent.pointer().unwrap(), (10, 20));
        let err = agent.warp(-1, 0).unwrap_err();
        assert!(format!("{err}").contains("off the screen"));
        let key = Event::Key {
            usage: 4,
            down: true,
        };
        assert_eq!(agent.inject(&key).unwrap(), (10, 20));
        assert_eq!(fake.injected.locked().as_slice(), &[key]);

        // Captured input comes back as it happens; ending gives it back.
        let (tx, rx) = mpsc::channel();
        let mut cap = agent
            .capture(Box::new(move |e| {
                let _ = tx.send(e);
            }))
            .unwrap();
        let moved = Event::Motion { dx: 3, dy: -2 };
        (fake.sink.locked().as_mut().unwrap())(moved);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), moved);
        assert!(cap.release_to(5, 5));
        assert!(fake.sink.locked().is_none());
        drop(cap);

        // The agent going away: the next call connects again.
        *agent.0.link.locked() = None;
        assert_eq!(agent.pointer().unwrap(), (10, 20));
    }

    #[test]
    fn versions_must_match() {
        let fake = Arc::new(Fake::default());
        let (mut node, agent) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let w = agent.try_clone().unwrap();
            let _ = serve(&*fake, agent, w);
        });
        write_frame(&mut node, &Call::Hello { version: 99 }).unwrap();
        let answer: Msg = read_frame(&mut node).unwrap();
        assert!(matches!(answer, Msg::Failed(e) if e.contains("version")));
    }
}
