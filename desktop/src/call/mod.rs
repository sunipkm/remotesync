//! Voice calls between people who can message each other (see the monorepo's
//! docs/proposals/remotesync/calls.md). A call is a service of the device
//! called, [`SERVICE`]; it rings there until a program of the user's session
//! takes it (`remotesync call answer <id>`), since the node may run where
//! there's no sound (Windows' session 0). The caller's program speaks the
//! service through the running node in the same way. Media are Opus in
//! RTP packets ([`audio`]).

mod audio;
mod camera;
mod command;
mod control;
pub mod devices;
mod incoming;
mod jitter;
mod opus;
mod placing;
pub mod ring;
mod rtp;
pub mod share;
mod talk;
pub mod video;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use remotesync_core::node::Node;
use remotesync_core::service::relay::Link;
use remotesync_core::service::{Flow, Who};

use crate::remote::wire::frame;
pub use audio::Meter;
pub use camera::declined as camera_declined;
use devices::Devices;
use wire::Msg;
pub use wire::PeerSound;

pub use command::main_if_call;
pub use control::Control;
pub use incoming::{answer, decline};
pub use placing::place;

/// The call service.
pub const SERVICE: &str = "remotesync.call/1";

/// What offered streams of calls are called (see `relay::offer`).
const KIND: &str = "call";

/// How long a call rings before the caller hears there's no answer.
pub const RING_FOR: Duration = Duration::from_secs(45);

/// Answers calls on `node`: rings, and holds the call for the user's
/// program to take.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = incoming::ring(ui, conn).await {
                log::info!("call: from {peer}: {e:#}");
            }
        }
    });
    share::register(node);
    video::register(node);
}

/// What becomes of a call, for whoever shows it (the app, the CLI).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum Event {
    Ringing,
    /// Talking: media as datagrams (else on the stream, over TCP).
    Connected {
        datagrams: bool,
    },
    /// The other side muted, or has no microphone or no speakers.
    PeerSound(PeerSound),
    /// This side's devices, and the ones in use: at first, and when they
    /// change.
    Devices(Devices),
    /// Over: why, in words (empty when either side hung up).
    Ended {
        why: String,
    },
    /// This side shares its screen or a window (or no longer: why, in
    /// words, empty when this side stopped).
    Sharing {
        on: bool,
        why: String,
    },
    /// The other device asks to control this side's shared screen
    /// ([`Control::answer_control`]).
    ControlRequested,
    /// The other device controls this side's shared screen, or no longer.
    Controlled {
        on: bool,
    },
    /// This side's camera is sent (or no longer: why, in words, empty when
    /// this side turned it off).
    Camera {
        on: bool,
        why: String,
    },
    /// The other device's video comes (or no longer).
    PeerVideo {
        on: bool,
    },
}

/// Who learns what becomes of a call.
pub type Events = Arc<dyn Fn(Event) + Send + Sync>;

fn send(link: &Link, msg: &Msg) -> Result<()> {
    link.send(&frame(msg)?)?;
    Ok(())
}
