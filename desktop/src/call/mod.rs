//! Voice calls between people who can message each other (see the monorepo's
//! docs/proposals/remotesync/calls.md). A call is a service of the device
//! called, [`SERVICE`]; it rings there until a program of the user's session
//! takes it (`remotesync call answer <id>`), since the node may run where
//! there's no sound (Windows' session 0). The caller's program speaks the
//! service through the running node in the same way. Media are Opus in
//! RTP packets ([`audio`]).

mod audio;
mod wire;

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncWriteExt;

use crate::remote::wire::{frame, read, read_async};
use wire::Msg;

/// The call service.
pub const SERVICE: &str = "remotesync.call/1";

/// What parked streams of calls are called (see `relay::park`).
const KIND: &str = "call";

/// How long a call rings before the caller hears there's no answer.
const RING_FOR: Duration = Duration::from_secs(45);

/// Answers calls on `node`: rings, and holds the call for the user's
/// program to take.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = ring(ui, conn).await {
                log::info!("call: from {peer}: {e:#}");
            }
        }
    });
}

async fn put(s: &mut remotesync_core::transport::Stream, msg: &Msg) -> Result<()> {
    s.write_all(&frame(msg)?).await?;
    s.flush().await?;
    Ok(())
}

/// One incoming call: its offer, then ringing until the user's program
/// takes it, or [`RING_FOR`].
async fn ring(node: std::sync::Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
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
    if relay::running(KIND) > 0 {
        put(&mut stream, &Msg::Busy).await?;
        log::info!("call: {peer_name} called while another call runs: busy");
        return Ok(());
    }
    put(&mut stream, &Msg::Ringing).await?;
    let id = relay::park(KIND, stream);
    log::info!("call: {peer_name} is calling: remotesync call answer {id}");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingCall {
            id,
            from: peer_name.clone(),
        });
    }
    let until = Instant::now() + RING_FOR;
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !relay::waiting(id) {
            return Ok(());
        }
    }
    if let Some(mut s) = relay::unpark(id) {
        let _ = put(&mut s, &Msg::NoAnswer).await;
        let _ = s.shutdown().await;
        log::info!("call: missed a call from {peer_name}");
    }
    Ok(())
}

/// `remotesync call …`, in the app's program (the node must run): `None`
/// when the arguments aren't a call's.
pub fn main_if_call(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("call") {
        return None;
    }
    let home = remotesync_core::config::home_dir();
    let arg = |i: usize| args.get(i).map(String::as_str);
    let id = |i: usize| arg(i).and_then(|v| v.parse::<u64>().ok());
    let done = match (arg(2), arg(3)) {
        (Some("answer"), _) => match id(3) {
            Some(id) => answer(&home, id),
            None => Err(anyhow::anyhow!("usage: remotesync call answer <id>")),
        },
        (Some("decline"), _) => match id(3) {
            Some(id) => decline(&home, id),
            None => Err(anyhow::anyhow!("usage: remotesync call decline <id>")),
        },
        (Some(device), None) if !device.starts_with('-') => place(&home, device),
        _ => Err(anyhow::anyhow!(
            "usage: remotesync call <device> | answer <id> | decline <id>"
        )),
    };
    Some(match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    })
}

fn send(link: &Link, msg: &Msg) -> Result<()> {
    link.send(&frame(msg)?)?;
    Ok(())
}

/// Calls `device`, and talks once it's answered.
fn place(home: &std::path::Path, device: &str) -> Result<()> {
    let link = Link::open(home, device, SERVICE)?;
    send(
        &link,
        &Msg::Offer {
            codecs: vec![wire::Codec::OpusRtp],
        },
    )?;
    let mut reader = link.reader();
    loop {
        match read::<Msg>(&mut reader) {
            Ok(Msg::Ringing) => println!("Ringing {device}…"),
            Ok(Msg::Accept) => break,
            Ok(Msg::Decline(why)) => bail!("{device} declined{}", sep(&why)),
            Ok(Msg::Busy) => bail!("{device} is in another call"),
            Ok(Msg::NoAnswer) => bail!("{device} didn't answer"),
            Ok(_) => {}
            Err(_) => bail!("the call ended before it was answered"),
        }
    }
    println!("Connected to {device}.");
    talk(link, reader)
}

fn sep(why: &str) -> String {
    if why.is_empty() {
        String::new()
    } else {
        format!(": {why}")
    }
}

/// Takes the incoming call `id`, and talks.
fn answer(home: &std::path::Path, id: u64) -> Result<()> {
    let link = Link::take(home, id)?;
    send(&link, &Msg::Accept)?;
    println!("Connected.");
    let reader = link.reader();
    talk(link, reader)
}

/// Declines the incoming call `id`.
fn decline(home: &std::path::Path, id: u64) -> Result<()> {
    let link = Link::take(home, id)?;
    send(&link, &Msg::Decline(String::new()))?;
    link.close();
    println!("Declined.");
    Ok(())
}

/// The call itself: the microphone to the other side, theirs to the
/// speakers, until either ends it. Type `m` and Enter to mute or unmute,
/// Enter alone to hang up.
fn talk(link: Link, mut reader: remotesync_core::service::relay::LinkReader) -> Result<()> {
    let audio = Arc::new(audio::Audio::start()?);
    let link = Arc::new(link);
    let done = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    {
        let (audio, done) = (audio.clone(), done.clone());
        std::thread::Builder::new()
            .name("call-receive".into())
            .spawn(move || {
                loop {
                    match read::<Msg>(&mut reader) {
                        Ok(Msg::Media(rtp)) => audio.play(&rtp),
                        Ok(Msg::Muted(true)) => println!("(the other side muted)"),
                        Ok(Msg::Muted(false)) => println!("(the other side unmuted)"),
                        Ok(Msg::End) | Err(_) => {
                            println!("The other side hung up.");
                            break;
                        }
                        Ok(_) => {}
                    }
                }
                done.store(true, Ordering::Relaxed);
            })?;
    }
    {
        let (audio, done, link) = (audio.clone(), done.clone(), link.clone());
        std::thread::Builder::new()
            .name("call-keys".into())
            .spawn(move || {
                println!("Type m and Enter to mute or unmute; Enter alone hangs up.");
                let mut muted = false;
                let mut line = String::new();
                loop {
                    line.clear();
                    match std::io::stdin().read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.trim() == "m" => {
                            muted = !muted;
                            audio.set_muted(muted);
                            let _ = send(&link, &Msg::Muted(muted));
                            println!("{}", if muted { "Muted." } else { "Unmuted." });
                            let _ = std::io::stdout().flush();
                        }
                        Ok(_) => break,
                    }
                }
                done.store(true, Ordering::Relaxed);
            })?;
    }
    while !done.load(Ordering::Relaxed) {
        match audio.capture(Duration::from_millis(100)) {
            Ok(Some(rtp)) => {
                if send(&link, &Msg::Media(rtp)).is_err() {
                    break;
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("error: {e:#}");
                break;
            }
        }
    }
    // Its threads may still hold it: stopped here, so that a recording is
    // finished and the echo canceller unloaded before the program ends.
    audio.stop();
    let _ = send(&link, &Msg::End);
    link.close();
    let secs = started.elapsed().as_secs();
    println!("Call ended after {}:{:02}.", secs / 60, secs % 60);
    Ok(())
}
