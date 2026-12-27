//! Video during a call (the monorepo's docs/proposals/remotesync/calls.md):
//! each side's camera, encoded as H.264, on a stream of its own to the
//! other device, on [`SERVICE`].
//!
//! The sender opens the stream once its camera gives pictures; the other
//! device accepts it only during a call with that device, and parks it for
//! the program that holds the call, which takes it and answers
//! [`ToSender::Ready`]. The sender then sends [`ToReceiver::Frame`]s (Annex
//! B access units, the parameter sets before each keyframe) until its
//! camera is turned off ([`ToReceiver::End`]) or the call ends. The
//! receiver asks for a keyframe when it starts or loses its decoder
//! ([`ToSender::Keyframe`]), and acknowledges the frames, from which the
//! sender learns what the connection carries
//! ([`crate::remote::pace::Pacer`]). Older devices answer that the service
//! is unknown: they show no video, and the call goes on.

mod send;

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::remote::wire::{frame, read};

pub use send::{Sending, start, test};

/// The video service.
pub const SERVICE: &str = "remotesync.video/1";

/// What parked video streams are called (see `relay::offer`).
const KIND: &str = "video";

/// How long a sender waits for the other side to take its stream.
const WAIT_FOR_RECEIVER: Duration = Duration::from_secs(20);

/// From the receiver to the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToSender {
    /// The stream was taken: frames may come. `acks`: this side
    /// acknowledges frames to a sender that says [`ToReceiver::TakesAcks`]
    /// (added later: absent, it reads as false, and an older sender ignores
    /// it).
    Ready {
        acks: bool,
    },
    /// The next frame should be a keyframe.
    Keyframe,
    End,
    /// The frame captured at these `micros`, and each one before it,
    /// arrived. Sent only after [`ToReceiver::TakesAcks`].
    Received(u64),
}

/// From the sender to the receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToReceiver {
    /// One encoded frame. `micros`: when it was captured, from the
    /// stream's start.
    Frame {
        micros: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    /// The camera was turned off.
    End,
    /// The sender takes [`ToSender::Received`], and follows how the receiver
    /// keeps up. Sent only to a receiver that offered it in its Ready.
    TakesAcks,
}

/// One frame for the call's window: this side's own (its preview) or the
/// other side's.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub own: bool,
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Where a call's frames go (its window, when open).
pub type Sink = Arc<dyn Fn(VideoFrame) + Send + Sync>;

/// Takes video streams on `node`: from the other device of a call only,
/// parked for the program that holds the call.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = offered(ui, conn).await {
                log::info!("video: from {peer}: {e:#}");
            }
        }
    });
}

/// One incoming video stream: parked until the call's program takes it,
/// the sender gives up, or [`WAIT_FOR_RECEIVER`].
async fn offered(node: Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_id,
        peer_name,
        mut stream,
        ..
    } = conn;
    if !relay::with(super::KIND, super::SERVICE, &peer_id) {
        bail!("no call with this device runs");
    }
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("video: {peer_name} sends video ({id})");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingVideo {
            id,
            from: peer_name.clone(),
        });
    }
    let mut byte = [0u8; 1];
    let claim = tokio::select! {
        claim = claims.recv() => claim,
        // The sender sends nothing before the receiver is ready: this is
        // its end.
        _ = stream.read(&mut byte) => None,
        _ = tokio::time::sleep(WAIT_FOR_RECEIVER) => None,
    };
    relay::withdraw(id);
    match claim {
        Some(c) => {
            let _ = c.send(stream);
        }
        None => log::info!("video: {peer_name}'s video was not taken"),
    }
    Ok(())
}

/// The other side's video, taken while it runs.
pub struct Receiving {
    link: Arc<Link>,
}

impl Receiving {
    /// Asks the sender for a keyframe (the window's decoder starting).
    pub fn keyframe(&self) {
        if let Ok(bytes) = frame(&ToSender::Keyframe) {
            let _ = self.link.send(&bytes);
        }
    }

    pub fn stop(&self) {
        if let Ok(bytes) = frame(&ToSender::End) {
            let _ = self.link.send(&bytes);
        }
        self.link.close();
    }
}

/// Takes the parked video stream `id`, and hands its frames to `sink`, on a
/// thread of its own, until it ends; `ended` is told then.
pub fn receive(
    home: &Path,
    id: u64,
    sink: Sink,
    ended: Box<dyn FnOnce() + Send>,
) -> Result<Receiving> {
    let link = Arc::new(Link::take(home, id).context("the video")?);
    link.send(&frame(&ToSender::Ready { acks: true })?)?;
    let mut reader = link.reader();
    let back = link.clone();
    std::thread::Builder::new()
        .name("call-video-receive".into())
        .spawn(move || {
            let mut acks = false;
            while let Ok(msg) = read::<ToReceiver>(&mut reader) {
                match msg {
                    ToReceiver::Frame {
                        micros,
                        keyframe,
                        data,
                    } => {
                        sink(VideoFrame {
                            own: false,
                            micros,
                            keyframe,
                            data,
                        });
                        if acks && let Ok(bytes) = frame(&ToSender::Received(micros)) {
                            let _ = back.send(&bytes);
                        }
                    }
                    ToReceiver::TakesAcks => acks = true,
                    ToReceiver::End => break,
                }
            }
            ended();
        })?;
    Ok(Receiving { link })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::wire::read_older;

    #[test]
    fn messages_round_trip() {
        for m in [
            ToSender::Ready { acks: true },
            ToSender::Keyframe,
            ToSender::End,
            ToSender::Received(33_333),
        ] {
            let back: ToSender = read(&mut frame(&m).unwrap().as_slice()).unwrap();
            assert_eq!(back, m);
        }
        let f = ToReceiver::Frame {
            micros: 33_333,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67],
        };
        let back: ToReceiver = read(&mut frame(&f).unwrap().as_slice()).unwrap();
        assert_eq!(back, f);
    }

    /// Calls between versions from before and after acknowledgements.
    #[test]
    fn a_ready_with_and_without_acknowledgements_is_understood() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Before {
            Ready,
            Keyframe,
            End,
        }
        let old = frame(&Before::Ready).unwrap();
        let read_old: ToSender = read_older(&mut old.as_slice()).unwrap();
        assert_eq!(read_old, ToSender::Ready { acks: false });
        let new = frame(&ToSender::Ready { acks: true }).unwrap();
        let by_old: Before = read(&mut new.as_slice()).unwrap();
        assert_eq!(by_old, Before::Ready);
    }
}
