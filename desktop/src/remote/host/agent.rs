//! Sessions hosted by another process of this computer: the console agent
//! (Windows) or the login-screen helper (Linux). The node's side relays
//! ([`through_agent`]); theirs runs the session ([`serve_on_stdio`]).
#![cfg(any(windows, target_os = "linux"))]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use remotesync_core::Locked;
use remotesync_core::service::ServiceConn;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

#[cfg(windows)]
use super::OFF;
use super::{Announce, Policy, Route, SoundOf, put, session};
use crate::remote::wire::{self, Hello, ToHost, ToViewer};

/// A login screen's session refused once someone logged in (a session that
/// runs ends quietly, and the viewer connects again to their session).
#[cfg(target_os = "linux")]
const LOGGED_IN: &str = "A user logged in on the remote computer. Connect again in a minute.";

/// Has the login-screen helper (root) turn a display on, where none is.
#[cfg(target_os = "linux")]
pub(super) fn ask_display() -> Result<()> {
    use crate::console::{Call, Msg, read_frame, write_frame};
    let mut s = std::os::unix::net::UnixStream::connect(remotesync_core::loginscreen::SOCKET)
        .context("the login-screen helper")?;
    write_frame(&mut s, &Call::Display)?;
    match read_frame::<Msg>(&mut s).context("the login-screen helper did not answer")? {
        Msg::Done => Ok(()),
        Msg::Failed(e) => anyhow::bail!("{e}"),
        other => anyhow::bail!("the login-screen helper answered {other:?}"),
    }
}

/// A session hosted by the console agent (this node runs in Windows'
/// session 0, which has no desktop), or at Linux's login screen by the
/// login-screen helper: a line to it, then the viewer's messages relayed to it one by one (with the
/// route, which only this node knows) and the agent's bytes back.
#[cfg(any(windows, target_os = "linux"))]
pub(super) async fn through_agent(conn: ServiceConn, policy: Policy) -> Result<()> {
    use std::io::{Read as _, Write as _};
    let peer = conn.peer_name.clone();
    let path = conn.stream.path();
    let (mut rd, mut wr) = tokio::io::split(conn.stream);
    let who = peer.clone();
    // The viewer's hello first, as the agent's session expects.
    let mut hello: Hello = tokio::time::timeout(Duration::from_secs(10), wire::hello(&mut rd))
        .await
        .context("the viewing device sent no request")??;
    hello.control &= policy.control;
    if !(policy.allowed)() {
        put(&mut wr, &ToViewer::Refused(policy.off.into())).await?;
        return Ok(());
    }
    log::info!("desktop: {who} is viewing this screen, through the console's helper");
    #[cfg(target_os = "linux")]
    if let Err(e) = tokio::task::spawn_blocking(ask_display).await? {
        put(&mut wr, &ToViewer::Refused(format!("{e:#}"))).await?;
        return Err(e);
    }
    let line = tokio::task::spawn_blocking(move || agent_screen(&who)).await?;
    let (mut from_agent, mut to_agent) = match line {
        Ok(l) => l,
        Err(e) => {
            put(&mut wr, &ToViewer::Refused(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    // To the agent: on a thread of its own (the line is a blocking pipe).
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("desktop-to-agent".into())
        .spawn(move || {
            while let Ok(bytes) = rx.recv() {
                if to_agent
                    .write_all(&bytes)
                    .and_then(|()| to_agent.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
    // From the agent: its answer, then its bytes, as they come. The answer
    // tells whether the viewer controls this computer.
    let (back, mut from) = mpsc::channel::<Vec<u8>>(64);
    let controlling = Arc::new(std::sync::Mutex::new(None));
    let (locks, holds) = (policy.lock.clone(), Arc::downgrade(&controlling));
    std::thread::Builder::new()
        .name("desktop-from-agent".into())
        .spawn(move || {
            // (One from an agent of an earlier version may lack fields.)
            let Ok(first) = wire::read_viewer(&mut from_agent) else {
                return;
            };
            // (Gone if the session ended meanwhile.)
            if let (ToViewer::Granted { input: true, .. }, Some(l), Some(c)) =
                (&first, &locks, holds.upgrade())
            {
                *c.locked() = Some(l.control());
            }
            let Ok(first) = wire::frame(&first) else {
                return;
            };
            if back.blocking_send(first).is_err() {
                return;
            }
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match from_agent.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if back
                            .blocking_send(buf.get(..n).unwrap_or_default().to_vec())
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        })?;
    tx.send(wire::frame(&hello)?)?;
    let relayed = || path.kind() == remotesync_core::transport::Kind::Relay;
    tx.send(wire::frame(&ToHost::Relayed(relayed()))?)?;
    let to = tx.clone();
    let ends = &controlling;
    let viewer = async move {
        loop {
            match wire::read_async::<ToHost>(&mut rd).await {
                // The route is this node's to tell.
                Ok(ToHost::Relayed(_)) => {}
                Ok(msg) => {
                    let end = matches!(msg, ToHost::End);
                    if end && let Some(c) = ends.locked().as_ref() {
                        c.closed();
                    }
                    if to.send(wire::frame(&msg)?).is_err() || end {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        anyhow::Ok(())
    };
    let agent = async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                bytes = from.recv() => {
                    let Some(bytes) = bytes else { break };
                    wr.write_all(&bytes).await?;
                }
                _ = tick.tick() => {
                    // (Its line closes, which ends the agent's session.)
                    if !(policy.allowed)()
                        || tx.send(wire::frame(&ToHost::Relayed(relayed()))?).is_err()
                    {
                        break;
                    }
                }
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        r = viewer => r,
        r = agent => r,
    }
}

/// How long [`agent_screen`] asks again for.
#[cfg(any(windows, target_os = "linux"))]
const AGENT_WAIT: Duration = Duration::from_secs(8);

/// The agent or helper answered, and said no: why, for the viewer.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Debug)]
struct AgentRefused(String);

#[cfg(any(windows, target_os = "linux"))]
impl std::fmt::Display for AgentRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl std::error::Error for AgentRefused {}

/// A line on which the computer's screen comes, for `peer`. One that goes
/// away before it answers is no refusal, which would close the viewer's
/// window: the user is logging out, or the computer restarts (this node
/// then ends too, and the viewer connects again).
#[cfg(any(windows, target_os = "linux"))]
fn agent_screen(
    peer: &str,
) -> Result<(
    Box<dyn std::io::Read + Send>,
    Box<dyn std::io::Write + Send>,
)> {
    until_answered(AGENT_WAIT, Duration::from_millis(500), || {
        ask_agent(crate::console::Call::Screen { peer: peer.into() })
    })
}

/// `ask`, again every `pause` until it succeeds or is refused; after
/// `limit`, an error for the viewer (the reason goes to the log).
#[cfg(any(windows, target_os = "linux"))]
fn until_answered<T>(
    limit: Duration,
    pause: Duration,
    mut ask: impl FnMut() -> Result<T>,
) -> Result<T> {
    let until = Instant::now() + limit;
    loop {
        match ask() {
            Err(e) if e.downcast_ref::<AgentRefused>().is_none() => {
                log::info!("desktop: the screen is not available yet: {e:#}");
                if Instant::now() + pause > until {
                    anyhow::bail!(
                        "The screen of the remote computer is not available. Try again in a minute."
                    );
                }
                std::thread::sleep(pause);
            }
            done => return done,
        }
    }
}

/// A line to the console agent, through the service (Windows), or to the
/// login-screen helper (Linux), on which it has answered `call`.
#[cfg(any(windows, target_os = "linux"))]
pub(super) fn ask_agent(
    call: crate::console::Call,
) -> Result<(
    Box<dyn std::io::Read + Send>,
    Box<dyn std::io::Write + Send>,
)> {
    use crate::console::{Call, Msg, VERSION, read_frame, write_frame};
    #[cfg(windows)]
    let (mut r, mut w) = remotesync_core::winservice::connect_console()?;
    #[cfg(target_os = "linux")]
    let (mut r, mut w): (
        Box<dyn std::io::Read + Send>,
        Box<dyn std::io::Write + Send>,
    ) = {
        let s = std::os::unix::net::UnixStream::connect(remotesync_core::loginscreen::SOCKET)
            .context("the login-screen helper")?;
        (Box::new(s.try_clone()?), Box::new(s))
    };
    for call in [Call::Hello { version: VERSION }, call] {
        write_frame(&mut w, &call)?;
        let answer = read_frame::<Msg>(&mut r)
            .context("the console agent or login-screen helper did not answer")?;
        match answer {
            Msg::Done => {}
            // Shown to the viewer.
            Msg::Failed(e) => return Err(AgentRefused(e).into()),
            other => anyhow::bail!("the console agent answered {other:?}"),
        }
    }
    Ok((r, w))
}

/// The console agent's (Windows) or the login-screen helper's (Linux) side
/// of [`through_agent`]: the session on this process's standard input and
/// output (the line to the node), until the node goes away. On Windows it
/// runs as SYSTEM in the console session, on whichever desktop has the
/// input (the lock screen and UAC prompts included); on Linux as root at the
/// login screen's X display, until someone logs in, or for a host device.
/// The sound goes along.
#[cfg(any(windows, target_os = "linux"))]
pub fn serve_on_stdio(peer: String) -> Result<()> {
    #[cfg(windows)]
    AGENT.store(true, Ordering::Relaxed);
    // SYSTEM's: the speakers' mute marker goes where only it and
    // administrators write.
    #[cfg(windows)]
    let home = remotesync_core::winservice::make_data_dir()?;
    #[cfg(target_os = "linux")]
    let home = super::sound_user::state();
    #[cfg(target_os = "linux")]
    let _ = std::fs::create_dir_all(&home);
    #[cfg(windows)]
    crate::remote::mute::restore_after_crash(&home);
    // The node's to decide; at the login screen, until someone logs in.
    #[cfg(windows)]
    let (allowed, off): (Arc<dyn Fn() -> bool + Send + Sync>, &str) = (Arc::new(|| true), OFF);
    // At the login screen, or the owner's own Wayland session (which the
    // helper shows through KMS): not once someone else's session shows.
    #[cfg(target_os = "linux")]
    let (allowed, off): (Arc<dyn Fn() -> bool + Send + Sync>, &str) = (
        Arc::new(|| {
            use remotesync_core::loginscreen;
            loginscreen::owner().is_some_and(|o| loginscreen::shows(&o))
        }),
        LOGGED_IN,
    );
    // A host device's sessions are announced to whoever's session is on
    // the display.
    #[cfg(target_os = "linux")]
    let announce: Option<Announce> = remotesync_core::loginscreen::owner()
        .filter(|o| o.host)
        .map(|_| Arc::new(crate::console::announce) as Announce);
    #[cfg(windows)]
    let announce: Option<Announce> = remotesync_core::winservice::host::is()
        .then(|| Arc::new(crate::console::announce) as Announce);
    #[cfg(windows)]
    let sound = SoundOf::Mine;
    #[cfg(target_os = "linux")]
    let sound = SoundOf::Display(|| {
        use remotesync_core::loginscreen;
        let shown = loginscreen::active_user()?;
        let owner = loginscreen::owner()?;
        (owner.host || owner.uid == shown).then_some(shown)
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let done = rt.block_on(session(
        tokio::io::stdin(),
        tokio::io::stdout(),
        peer,
        Route::Told(Arc::new(AtomicBool::new(false))),
        home,
        Policy {
            allowed,
            off,
            // At the login screen: the viewer connects again, to the session
            // of whoever logged in.
            quietly: cfg!(target_os = "linux"),
            sound,
            lock: None,
            // The node cut the viewer's hello to what it may do.
            control: true,
            announce,
        },
        || None,
    ));
    #[cfg(target_os = "linux")]
    end_within(END_WAIT)?;
    // (Not dropped: that waits for the read of the standard input, which the
    // node may leave open.)
    rt.shutdown_background();
    if !super::pipeline::wait_stopped(END_WAIT) {
        log::warn!("desktop: capture and encoding have not stopped");
    }
    done
}

/// How long this process has to end after its session: closing an encoder
/// takes well under a second.
#[cfg(any(windows, target_os = "linux"))]
const END_WAIT: Duration = Duration::from_secs(10);

/// Ends this process after `limit`, whatever still runs in it then (a
/// graphics driver that does not let go of its encoder, say): each session
/// has a process of its own, which would otherwise stay and hold the GPU's
/// memory.
#[cfg(target_os = "linux")]
pub(super) fn end_within(limit: Duration) -> Result<()> {
    std::thread::Builder::new()
        .name("desktop-end".into())
        .spawn(move || {
            std::thread::sleep(limit);
            log::warn!("desktop: the session's process did not end by itself: ending it");
            // SAFETY: ends the process at once, without the exit handlers
            // (which may be what hangs). Nothing is left to be written.
            unsafe { libc::_exit(1) }
        })?;
    Ok(())
}

/// This process is the console agent (it switches the virtual display on
/// itself, as SYSTEM).
#[cfg(windows)]
pub static AGENT: AtomicBool = AtomicBool::new(false);

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A host device's session, as the login-screen helper starts it, carries
    /// the sound of the user on the display. `REMOTESYNC_TEST_SCREEN`: the
    /// shell command that runs `remotesync-host login-screen screen test` as
    /// root, where `/etc/remotesync/login-screen.toml` names a host device.
    /// `REMOTESYNC_TEST_SECONDS`: for how long (8).
    #[test]
    #[ignore = "needs root and a user on the display"]
    fn a_host_devices_session_carries_the_users_sound() {
        use crate::remote::wire::AudioCodec;
        use std::io::Write as _;
        let mut child = std::process::Command::new("sh")
            .args(["-c", &std::env::var("REMOTESYNC_TEST_SCREEN").unwrap()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (mut to, mut from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let hello = Hello {
            codecs: vec![wire::Codec::H264],
            max_width: 1280,
            max_height: 720,
            fps: 30,
            kbps: 3000,
            control: false,
            audio: vec![AudioCodec::Opus],
            display: (0, 0),
            monitor: None,
            audio_kbps: 128,
            acks: false,
            clipboard: false,
        };
        to.write_all(&wire::frame(&hello).unwrap()).unwrap();
        let secs = std::env::var("REMOTESYNC_TEST_SECONDS").map_or(8, |s| s.parse().unwrap());
        let until = Instant::now() + Duration::from_secs(secs);
        let (mut packets, mut bytes, mut frames, mut formats) = (0, 0, 0, 0);
        while Instant::now() < until {
            match wire::read_viewer(&mut from).unwrap() {
                ToViewer::Audio { data, .. } => {
                    packets += 1;
                    bytes += data.len();
                }
                ToViewer::Frame { .. } => frames += 1,
                ToViewer::AudioFormat { .. } => formats += 1,
                ToViewer::Refused(why) | ToViewer::Ended(why) => panic!("{why}"),
                _ => {}
            }
        }
        println!("{packets} packets, {bytes} bytes, {frames} frames, {formats} formats");
        to.write_all(&wire::frame(&ToHost::End).unwrap()).unwrap();
        let ended = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(ended.elapsed() < Duration::from_secs(8), "it ends");
            while wire::read_viewer(&mut from).is_ok() {}
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("ended after {:?}", ended.elapsed());
        assert!(packets > 100 && frames > 10);
    }

    #[test]
    fn a_screen_that_goes_away_is_asked_for_again_and_a_refusal_is_final() {
        let ms = Duration::from_millis;
        // Gone twice (the computer logs out), then there.
        let mut asked = 0;
        let got = until_answered(ms(500), ms(1), || {
            asked += 1;
            anyhow::ensure!(asked > 2, "gone");
            Ok(asked)
        });
        assert_eq!(got.unwrap(), 3);
        // Refused: at once, in its words.
        let mut asked = 0;
        let refused = until_answered::<()>(ms(500), ms(1), || {
            asked += 1;
            Err(AgentRefused("No".into()).into())
        });
        assert_eq!((refused.unwrap_err().to_string(), asked), ("No".into(), 1));
        // Never there: said without the cause.
        let never = until_answered::<()>(ms(5), ms(1), || anyhow::bail!("whole buffer"));
        assert!(!format!("{:#}", never.unwrap_err()).contains("buffer"));
    }
}
