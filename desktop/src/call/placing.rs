//! Calling a person: each of their devices rings, and the first to accept
//! takes the call.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Result, bail};
use remotesync_core::service::relay::Link;

use super::talk::talk;
use super::wire::{self, Msg};
use super::{Control, Event, Events, SERVICE, ring, send};
use crate::remote::wire::read;

/// Calls `device` (a name or ID), on a thread of its own: the call talks
/// once answered.
pub fn place(home: &std::path::Path, devices: &[String], events: Events) -> Arc<Control> {
    let control = Control::new(events);
    let (home, devices, c) = (home.to_path_buf(), devices.to_vec(), control.clone());
    let spawned = std::thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let done = placing(&home, &devices, &c);
            c.finish(done);
        });
    if let Err(e) = spawned {
        control.end(e.to_string());
    }
    control
}

/// What became of ringing one device.
enum Rang {
    Ringing,
    Accepted(Arc<Link>, remotesync_core::service::relay::LinkReader),
    /// Not this one: why, and how much it says (declined above busy above
    /// no answer above failures).
    No(String, u8),
}

/// Rings each of `devices` (a person's, online), each on its own link: the
/// first to accept takes the call, and the others stop ringing.
fn placing(home: &std::path::Path, devices: &[String], c: &Arc<Control>) -> Result<()> {
    if devices.is_empty() {
        bail!("none of the person's devices is online");
    }
    let (tx, rx) = std::sync::mpsc::channel::<Rang>();
    for device in devices {
        let (home, device, tx, c) = (home.to_path_buf(), device.clone(), tx.clone(), c.clone());
        std::thread::Builder::new()
            .name("call-ring".into())
            .spawn(move || {
                let rang = ring_one(&home, &device, &c, &|r| {
                    let _ = tx.send(r);
                });
                if let Err(e) = rang {
                    let _ = tx.send(Rang::No(format!("{e:#}"), 0));
                }
            })?;
    }
    drop(tx);
    let mut answered = None;
    let mut best: Option<(String, u8)> = None;
    let mut left = devices.len();
    let mut rang = false;
    // The caller hears that the other side rings.
    let mut ringback = None;
    while left > 0 {
        let Ok(r) = rx.recv() else { break };
        match r {
            Rang::Ringing => {
                if !rang {
                    rang = true;
                    c.say(Event::Ringing);
                    ringback = ring::Ring::start(home, ring::Tune::Ringback)
                        .inspect_err(|e| log::info!("call: the ringback tone: {e:#}"))
                        .ok();
                }
            }
            Rang::Accepted(link, reader) => {
                answered = Some((link, reader));
                break;
            }
            Rang::No(why, rank) => {
                left -= 1;
                if best.as_ref().is_none_or(|(_, b)| rank > *b) {
                    best = Some((why, rank));
                }
            }
        }
    }
    // The speakers are free before the call opens them.
    if let Some(r) = ringback {
        r.stop();
    }
    let Some((link, reader)) = answered else {
        bail!(
            "{}",
            best.map(|(w, _)| w)
                .unwrap_or_else(|| "No device answered".into())
        );
    };
    // The others stop ringing.
    let others: Vec<Arc<Link>> = {
        let mut links = c.links.lock().unwrap_or_else(|e| e.into_inner());
        let others = links
            .iter()
            .filter(|l| !Arc::ptr_eq(l, &link))
            .cloned()
            .collect();
        *links = vec![link.clone()];
        others
    };
    for l in others {
        match send(&l, &Msg::End) {
            Ok(()) => log::info!("call: answered elsewhere: another device told to stop ringing"),
            Err(e) => log::warn!("call: answered elsewhere: telling another device failed: {e:#}"),
        }
        l.close();
    }
    talk(home, link, reader, c)
}

/// Rings one device, telling `said` what becomes of it.
fn ring_one(
    home: &std::path::Path,
    device: &str,
    c: &Arc<Control>,
    said: &dyn Fn(Rang),
) -> Result<()> {
    let link = Arc::new(Link::open(home, device, SERVICE)?);
    c.links
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(link.clone());
    send(
        &link,
        &Msg::Offer {
            codecs: vec![wire::Codec::OpusRtp],
        },
    )?;
    let mut reader = link.reader();
    loop {
        if c.hung_up.load(Ordering::Relaxed) {
            said(Rang::No(String::new(), 0));
            return Ok(());
        }
        match read::<Msg>(&mut reader) {
            Ok(Msg::Ringing) => said(Rang::Ringing),
            Ok(Msg::Accept) => {
                said(Rang::Accepted(link, reader));
                return Ok(());
            }
            Ok(Msg::Decline(why)) => {
                said(Rang::No(format!("Declined{}", sep(&why)), 3));
                return Ok(());
            }
            Ok(Msg::Busy) => {
                said(Rang::No("In another call".into(), 2));
                return Ok(());
            }
            Ok(Msg::NoAnswer) => {
                said(Rang::No("No answer".into(), 1));
                return Ok(());
            }
            Ok(_) => {}
            Err(_) => bail!("{device}: the call ended before it was answered"),
        }
    }
}

fn sep(why: &str) -> String {
    if why.is_empty() {
        String::new()
    } else {
        format!(": {why}")
    }
}
