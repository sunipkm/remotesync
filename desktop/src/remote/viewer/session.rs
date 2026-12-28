//! The sessions behind the windows: opened, granted, read on a thread of
//! their own each, and what those threads tell the windows.

use std::io::Read;
use std::time::Duration;

use anyhow::Result;
use winit::event_loop::EventLoopProxy;

use super::{Connect, Connection, Sender};
use crate::remote::wire::{self, Hello, ToViewer};

/// How long a window waits for its computer again after the connection was
/// lost (someone logged in, RemoteSync started again for their session, the
/// computer restarted and shows its login screen, the network changed),
/// trying every [`RETRY`].
pub(super) const RECONNECT_FOR: Duration = Duration::from_secs(180);
pub(super) const RETRY: Duration = Duration::from_secs(2);

/// A [`Connect`]'s answer that no new connection will come (a call's share
/// is not reconnected): the session ends at once, with these words.
#[derive(Debug)]
pub struct NoReconnect(pub String);

impl std::fmt::Display for NoReconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoReconnect {}

/// From a session's reader thread to its window.
pub(super) enum Incoming {
    Frame {
        micros: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    /// Through the relay with this many seconds left, or direct (None).
    Route(Option<u32>),
    /// The host's picture has a new size.
    Resized(u32, u32),
    /// The sound that follows.
    AudioFormat {
        codec: wire::AudioCodec,
        rate: u32,
        channels: u8,
        config: Vec<u8>,
    },
    Audio(Vec<u8>),
    /// The connection was lost (the host didn't end the session).
    Lost(String),
    /// A new session after one was lost.
    Again(Box<Granted>),
    /// The screen has a decoded picture to draw.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Decoded,
    Ended(String),
    /// The answer to a ping (the round trip's time, for the statistics).
    Pong(u64),
    /// A call's share: control may be asked for, or not.
    Controllable(bool),
    /// A call's share: control granted, or taken back.
    Control(bool),
    /// Text copied on the host.
    Clipboard(String),
    /// Text copied on this computer, for the host.
    Copied(String),
    /// A key, while the keyboard is taken ([`super::immersive`]).
    Key {
        usage: u16,
        down: bool,
    },
    /// Both Shift keys were held.
    LeaveImmersive,
    /// The session button was pressed (macOS: its target says so).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    OpenMenu,
    /// The sessions were granted, the first monitor's first (to
    /// [`CONNECTING`]).
    Ready(Vec<Granted>),
    /// The first session failed: why (to [`CONNECTING`]).
    Failed(String),
}

/// The index of the events about connecting, before any view exists.
pub(super) const CONNECTING: usize = usize::MAX;

/// A granted session, before its window opens.
pub(super) struct Granted {
    pub(super) reader: Box<dyn Read + Send>,
    pub(super) send: Sender,
    pub(super) size: (u32, u32),
    pub(super) input: bool,
    pub(super) monitor: u32,
    pub(super) monitors: Vec<wire::Monitor>,
    /// The host takes the session menu's requests.
    pub(super) live: bool,
    /// The host takes acknowledgements of frames.
    pub(super) acks: bool,
    /// The host takes another frame rate, up to this (0: none).
    pub(super) fps_most: u32,
    /// The host shares the clipboard.
    pub(super) clipboard: bool,
    /// The host's system.
    pub(super) platform: String,
}

/// Says hello on `conn` and reads the host's answer: an error if the
/// connection failed; within, the host's refusal.
pub(super) fn ask(conn: Connection, hello: &Hello) -> Result<std::result::Result<Granted, String>> {
    let Connection { mut reader, send } = conn;
    send(&wire::frame(hello)?)?;
    Ok(match wire::read_viewer(&mut reader)? {
        ToViewer::Granted {
            width,
            height,
            input,
            monitor,
            monitors,
            live,
            acks,
            fps_most,
            clipboard,
            platform,
            ..
        } => Ok(Granted {
            reader,
            send,
            size: (width, height),
            input,
            monitor,
            monitors,
            live,
            // Only where this viewer said it sends them.
            acks: acks && hello.acks,
            fps_most,
            clipboard,
            platform,
        }),
        ToViewer::Refused(why) | ToViewer::Ended(why) => Err(why),
        ToViewer::Frame { .. }
        | ToViewer::Resized { .. }
        | ToViewer::Route { .. }
        | ToViewer::AudioFormat { .. }
        | ToViewer::Audio { .. }
        | ToViewer::Controllable(_)
        | ToViewer::Control(_)
        | ToViewer::Clipboard(_)
        | ToViewer::Pong(_) => Err("the remote computer sent an invalid answer".into()),
    })
}

/// [`ask`], with a refusal as an error.
fn granted(conn: Connection, hello: &Hello) -> Result<Granted> {
    ask(conn, hello)?.map_err(|why| anyhow::anyhow!("{why}"))
}

/// Opens the first session (the primary monitor, with the sound), then one
/// for each other monitor (a refusal of one of those is logged, and the
/// others go on).
pub(super) fn sessions(hello: &Hello, connect: &Connect) -> Result<Vec<Granted>> {
    let first = granted(connect()?, hello)?;
    let monitors = first.monitors.clone();
    let shown = first.monitor;
    let mut sessions = vec![first];
    for other in (0..monitors.len() as u32).filter(|&m| m != shown) {
        let more = Hello {
            monitor: Some(other),
            // The sound and the clipboard come with the first session.
            audio: Vec::new(),
            clipboard: false,
            ..hello.clone()
        };
        match connect().and_then(|c| granted(c, &more)) {
            Ok(g) => sessions.push(g),
            Err(e) => log::warn!("viewer: monitor {}: {e:#}", other + 1),
        }
    }
    Ok(sessions)
}

/// What the views need once their sessions are granted.
pub(super) struct Pending {
    pub(super) title: String,
    pub(super) hello: Hello,
    pub(super) connect: Connect,
    pub(super) proxy: EventLoopProxy<(usize, Incoming)>,
}

/// Reads a session's messages until the end, handing them to its window.
pub(super) fn read_frames(
    mut reader: Box<dyn Read + Send>,
    view: usize,
    proxy: EventLoopProxy<(usize, Incoming)>,
) {
    loop {
        let msg = match wire::read::<ToViewer>(&mut reader) {
            Ok(m) => m,
            Err(e) => {
                let lost = Incoming::Lost(format!("the connection ended: {e:#}"));
                let _ = proxy.send_event((view, lost));
                return;
            }
        };
        let event = match msg {
            ToViewer::Frame {
                micros,
                keyframe,
                data,
            } => Incoming::Frame {
                micros,
                keyframe,
                data,
            },
            ToViewer::Route { seconds_left } => Incoming::Route(seconds_left),
            ToViewer::Resized { width, height } => Incoming::Resized(width, height),
            ToViewer::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            },
            ToViewer::Audio { data, .. } => Incoming::Audio(data),
            ToViewer::Ended(why) | ToViewer::Refused(why) => Incoming::Ended(why),
            ToViewer::Pong(id) => Incoming::Pong(id),
            ToViewer::Controllable(c) => Incoming::Controllable(c),
            ToViewer::Control(on) => Incoming::Control(on),
            ToViewer::Clipboard(text) => Incoming::Clipboard(text),
            ToViewer::Granted { .. } => continue,
        };
        let ended = matches!(event, Incoming::Ended(_));
        if proxy.send_event((view, event)).is_err() || ended {
            return;
        }
    }
}
