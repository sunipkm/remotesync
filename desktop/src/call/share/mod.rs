//! Sharing a screen or a window during a call (the monorepo's
//! docs/proposals/remotesync/calls.md, "Sharing a Screen or a Window").
//!
//! The sharer picks a monitor or a window in the system's own picker, and
//! opens a stream of its own to the call's other device on [`SERVICE`]. On
//! it go remote desktop's viewer messages ([`crate::remote::wire`]): the
//! other device's viewer sends its `Hello`, and the sharer answers with the
//! picture's size, then encoded frames, size changes and the end. The other
//! device accepts the stream only during a call with that device, and parks
//! it for its app, which opens the viewer on it without input
//! (`remotesync view --share <id>`).

mod control;
mod incoming;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod keys;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod pictures;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod source;

use std::path::Path;
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::mpsc;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use anyhow::anyhow;
use anyhow::{Result, bail};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use remotesync_core::service::relay::Link;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::pace::Pacer;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::remote::wire::{Codec, Hello, ToHost, ToViewer, frame, read};
use control::{Controls, controls};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use pictures::{Pace, send_pictures};

pub use control::Screen;
pub use incoming::{ended_quietly, register, viewer_connection, viewer_hello};

/// The share service.
pub const SERVICE: &str = "remotesync.share/1";

/// How long a share waits for the other device's viewer.
const WAIT_FOR_VIEWER: Duration = Duration::from_secs(30);

/// The largest picture sent, frames per second at most, and the target
/// bitrate: enough for text.
const MAX_SIZE: (u32, u32) = (1920, 1080);
const FPS: u32 = 30;
const KBPS: u32 = 2_500;
/// The bitrate is not lowered below this for a slow connection.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const FLOOR_KBPS: u32 = 300;

/// What a share tells its call (the app, the command line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum News {
    /// The other device asks to control the shared screen.
    Requested,
    /// The other device controls the shared screen from now on, or no
    /// longer.
    Control(bool),
}

/// Who hears a share's news.
pub type Notify = Arc<dyn Fn(News) + Send + Sync>;

/// A share in progress, from this device.
pub struct Sharing {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    stop: Arc<AtomicBool>,
    controls: Arc<Controls>,
}

impl Sharing {
    /// Stops sharing (its end is reported as it ends).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Answers the other device's request for control.
    pub fn answer_control(&self, allow: bool) -> Result<()> {
        self.controls.answer(allow)
    }

    /// Takes control of the shared screen back.
    pub fn take_back(&self) {
        self.controls.revoke();
    }
}

/// Starts sharing with `peer` (a device's name or ID), on a thread of its
/// own: the picker first, then the stream. `ended` is told why it ended
/// (empty when this side stopped it).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn start(
    home: &Path,
    peer: &str,
    notify: Notify,
    ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sharing> {
    let stop = Arc::new(AtomicBool::new(false));
    let controls = controls(notify);
    let (home, peer, halt, c) = (
        home.to_path_buf(),
        peer.to_string(),
        stop.clone(),
        controls.clone(),
    );
    std::thread::Builder::new()
        .name("call-share".into())
        .spawn(move || {
            let why = match share(&home, &peer, &halt, &c) {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            c.revoke();
            ended(why);
        })?;
    Ok(Sharing { stop, controls })
}

/// Sharing is supported on Linux, macOS and Windows.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn start(
    _home: &Path,
    _peer: &str,
    _notify: Notify,
    _ended: Box<dyn FnOnce(String) + Send>,
) -> Result<Sharing> {
    bail!("Sharing a screen is not supported on this system")
}

/// The share itself, until stopped or either side ends it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn share(home: &Path, peer: &str, stop: &Arc<AtomicBool>, controls: &Arc<Controls>) -> Result<()> {
    let mut source = source::pick()?;
    let screen = source.screen();
    log::info!(
        "share: picked {}; opening the stream to {peer}",
        if screen.is_some() {
            "a screen"
        } else {
            "a window"
        }
    );
    *controls.screen.lock().unwrap_or_else(|e| e.into_inner()) = screen;
    let link = Arc::new(Link::open(home, peer, SERVICE).map_err(|e| {
        if format!("{e:#}").contains("No service") {
            anyhow!("The other device requires a newer RemoteSync to show shared screens")
        } else {
            e
        }
    })?);
    *controls.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
    // The viewer's messages: its hello first, then requests for control and
    // its input, until it ends.
    let (hello_tx, hello_rx) = mpsc::channel::<Hello>();
    let pace = Arc::new(Pace {
        pacer: Mutex::new(Pacer::new("share", KBPS, FLOOR_KBPS)),
        keyframe: AtomicBool::new(false),
    });
    {
        let (mut reader, halt, c) = (link.reader(), stop.clone(), controls.clone());
        let pace = pace.clone();
        std::thread::Builder::new()
            .name("call-share-read".into())
            .spawn(move || {
                if let Ok(hello) = read::<Hello>(&mut reader) {
                    let _ = hello_tx.send(hello);
                    while let Ok(msg) = read::<ToHost>(&mut reader) {
                        match msg {
                            ToHost::End => break,
                            ToHost::Received(micros) => {
                                pace.pacer().received(micros, Instant::now());
                            }
                            ToHost::Keyframe => pace.keyframe.store(true, Ordering::Relaxed),
                            ToHost::RequestControl => {
                                let screen =
                                    c.screen.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                                if screen && !c.granted.load(Ordering::Relaxed) {
                                    log::info!("share: control requested");
                                    c.requested.store(true, Ordering::Relaxed);
                                    (c.notify)(News::Requested);
                                } else if !screen {
                                    c.tell(&ToViewer::Control(false));
                                }
                            }
                            ToHost::ReleaseControl => c.revoke(),
                            other => c.input(other),
                        }
                    }
                }
                c.revoke();
                halt.store(true, Ordering::Relaxed);
            })?;
    }
    let mut waited = Duration::ZERO;
    let hello = loop {
        match hello_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(h) => break h,
            Err(mpsc::RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => {
                waited += Duration::from_millis(200);
                if waited > WAIT_FOR_VIEWER + Duration::from_secs(5) {
                    link.close();
                    bail!("The other device did not open the shared screen");
                }
            }
            _ => {
                link.close();
                return if stop.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(anyhow!("The other device did not accept the share"))
                };
            }
        }
    };
    log::info!("share: the viewer is connected");
    if !hello.codecs.contains(&Codec::H264) {
        link.close();
        bail!("The other device does not decode H.264");
    }
    if hello.acks {
        pace.pacer().acknowledged();
    }
    let sent = send_pictures(&link, source.as_mut(), stop, controls, &pace, hello.acks);
    log::info!(
        "share: sending ended ({})",
        match &sent {
            Ok(()) => "stopped".to_string(),
            Err(e) => format!("{e:#}"),
        }
    );
    let why = match &sent {
        Ok(()) => STOPPED.to_string(),
        Err(e) => format!("{STOPPED}: {e:#}"),
    };
    if let Ok(bytes) = frame(&ToViewer::Ended(why)) {
        let _ = link.send(&bytes);
    }
    link.close();
    sent
}

/// What the sharer says when it stops on purpose (its viewer's window then
/// closes without a word).
const STOPPED: &str = "Sharing stopped";
