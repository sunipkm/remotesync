//! Calls to this device: ringing until the user's program takes them, and
//! that program's answer.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::ServiceConn;
use remotesync_core::service::relay::{self, Link};
use tokio::io::AsyncWriteExt;

use super::talk::talk;
use super::wire::Msg;
use super::{Control, Events, KIND, RING_FOR, send};
use crate::remote::wire::{frame, read_async};

async fn put(s: &mut remotesync_core::transport::Stream, msg: &Msg) -> Result<()> {
    s.write_all(&frame(msg)?).await?;
    s.flush().await?;
    Ok(())
}

/// One incoming call: its offer, then ringing until the user's program
/// takes it, or [`RING_FOR`].
pub(super) async fn ring(node: std::sync::Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_id,
        peer_name,
        mut stream,
        ..
    } = conn;
    let offer: Msg = tokio::time::timeout(Duration::from_secs(10), read_async(&mut stream))
        .await
        .map_err(|_| anyhow::anyhow!("no offer"))??;
    if !matches!(offer, Msg::Offer { .. }) {
        bail!("not a call");
    }
    // Not rung here (Settings → Notifications): the caller rings the
    // person's other devices.
    if node
        .upgrade()
        .is_some_and(|n| n.config.lock().is_ok_and(|c| !c.notifications.ring))
    {
        put(&mut stream, &Msg::NoAnswer).await?;
        log::info!("call: {peer_name} called; calls do not ring this device");
        return Ok(());
    }
    if relay::running(KIND) > 0 {
        put(&mut stream, &Msg::Busy).await?;
        log::info!("call: {peer_name} called while another call runs: busy");
        return Ok(());
    }
    put(&mut stream, &Msg::Ringing).await?;
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("call: {peer_name} is calling: remotesync call answer {id}");
    let say = |e: UiEvent| {
        if let Some(n) = node.upgrade() {
            n.push_ui_event(e);
        }
    };
    say(UiEvent::IncomingCall {
        id,
        from: peer_name.clone(),
    });
    // Held while it rings: the caller sends nothing more, unless it gives
    // up (answered on another of the person's devices, say).
    enum Then {
        Claimed(relay::Claim),
        Cancelled,
        Missed,
    }
    let then = tokio::select! {
        claim = claims.recv() => match claim {
            Some(c) => Then::Claimed(c),
            None => Then::Cancelled,
        },
        _ = read_async::<Msg>(&mut stream) => Then::Cancelled,
        _ = tokio::time::sleep(RING_FOR) => Then::Missed,
    };
    relay::withdraw(id);
    match then {
        Then::Claimed(claim) => {
            log::info!("call: from {peer_name}: answered here ({id})");
            let _ = claim.send(stream);
        }
        Then::Cancelled => log::info!("call: {peer_name} stopped calling"),
        Then::Missed => {
            let _ = put(&mut stream, &Msg::NoAnswer).await;
            let _ = stream.shutdown().await;
            log::info!("call: missed a call from {peer_name}");
        }
    }
    say(UiEvent::CallGone { id });
    Ok(())
}

/// Takes incoming call `id`, on a thread of its own, and talks.
pub fn answer(home: &std::path::Path, id: u64, events: Events) -> Arc<Control> {
    let control = Control::new(events);
    let (home, c) = (home.to_path_buf(), control.clone());
    let spawned = std::thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let run = || -> Result<()> {
                let link = Arc::new(Link::take(&home, id)?);
                c.links
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(link.clone());
                send(&link, &Msg::Accept)?;
                let reader = link.reader();
                talk(&home, link, reader, &c)
            };
            let done = run();
            c.finish(done);
        });
    if let Err(e) = spawned {
        control.end(e.to_string());
    }
    control
}

/// Declines incoming call `id`.
pub fn decline(home: &std::path::Path, id: u64) -> Result<()> {
    let link = Link::take(home, id)?;
    send(&link, &Msg::Decline(String::new()))?;
    link.close();
    Ok(())
}
