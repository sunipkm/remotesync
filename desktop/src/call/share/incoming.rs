//! The device a share comes to: its stream parked for the app, and its
//! viewer.

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncReadExt;

use super::{FPS, KBPS, MAX_SIZE, SERVICE, STOPPED, WAIT_FOR_VIEWER};
use crate::remote::wire::{Codec, Hello};

/// What offered streams of shares are called (see `relay::offer`).
const KIND: &str = "share";

/// Takes shares on `node`: from the other device of a call only, parked
/// for the user's app.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = offered(ui, conn).await {
                log::info!("share: from {peer}: {e:#}");
            }
        }
    });
}

/// One incoming share: parked until the app's viewer takes it, the sharer
/// gives up, or [`WAIT_FOR_VIEWER`].
async fn offered(node: Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_id,
        peer_name,
        mut stream,
        ..
    } = conn;
    if !relay::with(crate::call::KIND, crate::call::SERVICE, &peer_id) {
        bail!("no call with this device runs");
    }
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("share: {peer_name} shares: remotesync view --share {id}");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingShare {
            id,
            from: peer_name.clone(),
        });
    }
    let mut byte = [0u8; 1];
    let claim = tokio::select! {
        claim = claims.recv() => claim,
        // The sharer sends nothing before the viewer's hello: this is its end.
        _ = stream.read(&mut byte) => None,
        _ = tokio::time::sleep(WAIT_FOR_VIEWER) => None,
    };
    relay::withdraw(id);
    match claim {
        Some(c) => {
            let _ = c.send(stream);
        }
        None => log::info!("share: {peer_name}'s share was not viewed"),
    }
    Ok(())
}

/// The viewer of a share from the call's other device: the parked stream
/// `id`, taken once (a share is not reconnected).
pub fn viewer_connection(home: &Path, id: u64) -> Result<crate::remote::ViewerConnect> {
    let link = Arc::new(Link::take(home, id).context("the share")?);
    let once = Arc::new(Mutex::new(Some(link)));
    Ok(Arc::new(move || {
        let link = once
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| crate::remote::NoReconnect(SHARE_ENDED.into()))?;
        let sender = link.clone();
        Ok(crate::remote::ViewerConnection {
            reader: Box::new(link.reader()),
            send: Arc::new(move |bytes: &[u8]| sender.send(bytes)),
        })
    }))
}

/// What a share's viewer says when its stream ended (a share is not
/// reconnected): the window closes without a word.
const SHARE_ENDED: &str = "the share ended";

/// Whether a share's viewer ended without anything to tell its user: the
/// sharer stopped, or the share's stream ended with the call.
pub fn ended_quietly(why: &str) -> bool {
    why == STOPPED || why == SHARE_ENDED
}

/// What the viewer of a share asks for.
pub fn viewer_hello() -> Hello {
    Hello {
        codecs: vec![Codec::H264],
        max_width: MAX_SIZE.0,
        max_height: MAX_SIZE.1,
        fps: FPS,
        kbps: KBPS,
        control: false,
        audio: Vec::new(),
        display: (0, 0),
        monitor: None,
        audio_kbps: 0,
        acks: true,
        clipboard: false,
    }
}
