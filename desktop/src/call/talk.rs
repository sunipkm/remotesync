//! The call itself, once accepted.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use remotesync_core::service::relay::Link;

use super::devices::Devices;
use super::wire::{Msg, PeerSound};
use super::{Control, Event, audio, send};
use crate::remote::wire::read_older;

/// The call itself: the microphone to the other side, theirs to the
/// speakers, until either ends it. A missing or failing device does not end
/// it.
pub(super) fn talk(
    home: &std::path::Path,
    link: Arc<Link>,
    mut reader: remotesync_core::service::relay::LinkReader,
    c: &Arc<Control>,
) -> Result<()> {
    let audio = Arc::new(audio::Audio::start(home)?);
    // Media as datagrams where the path carries them (a lost packet is
    // skipped, not waited for), else on the stream; taken either way.
    let datagrams = link.has_datagrams();
    *c.peer.lock().unwrap_or_else(|e| e.into_inner()) = link.peer().map(str::to_string);
    c.say(Event::Connected { datagrams });
    let lost = Arc::new(AtomicBool::new(false));
    // The other side hung up (said so), rather than the connection failing.
    let ended_there = Arc::new(AtomicBool::new(false));
    {
        let (arrived, audio) = (link.datagrams(), audio.clone());
        std::thread::Builder::new()
            .name("call-datagrams".into())
            .spawn(move || {
                while let Ok(rtp) = arrived.recv() {
                    audio.play(&rtp);
                }
            })?;
    }
    {
        let (audio, lost, c) = (audio.clone(), lost.clone(), c.clone());
        let ended_there = ended_there.clone();
        std::thread::Builder::new()
            .name("call-receive".into())
            .spawn(move || {
                loop {
                    match read_older::<Msg>(&mut reader) {
                        Ok(Msg::Media(rtp)) => audio.play(&rtp),
                        Ok(Msg::Sound(sound)) => c.say(Event::PeerSound(sound)),
                        Ok(Msg::End) => {
                            ended_there.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(_) => break,
                        Ok(_) => {}
                    }
                }
                lost.store(true, Ordering::SeqCst);
            })?;
    }
    // What the other side was told of this one's sound, and the windows of
    // its devices.
    let mut told = PeerSound::default();
    let mut shown: Option<Devices> = None;
    let why = loop {
        if c.hung_up.load(Ordering::Relaxed) {
            break String::new();
        }
        // The other side hanging up is an ordinary end, as hanging up here
        // is (no reason given); a failed connection is not.
        if ended_there.load(Ordering::SeqCst) {
            break String::new();
        }
        if lost.load(Ordering::SeqCst) {
            break "The connection to the other device was lost".to_string();
        }
        let devices = audio.devices();
        let lacks = |used: fn(&Devices) -> &Option<String>| {
            devices.as_ref().is_some_and(|d| used(d).is_none())
        };
        let (muted, no_microphone) = (c.muted(), lacks(|d| &d.microphone));
        let sound = PeerSound {
            muted: muted || no_microphone,
            no_microphone,
            no_speakers: lacks(|d| &d.speaker),
        };
        if sound != told {
            told = sound;
            audio.set_muted(muted);
            let _ = send(&link, &Msg::Sound(sound));
        }
        if let Some(d) = devices
            && shown.as_ref() != Some(&d)
        {
            shown = Some(d.clone());
            c.say(Event::Devices(d));
        }
        if let Some(rtp) = audio.capture(Duration::from_millis(100)) {
            let sent = if datagrams {
                link.send_datagram(&rtp).map_err(anyhow::Error::from)
            } else {
                send(&link, &Msg::Media(rtp))
            };
            if sent.is_err() {
                break "The connection was lost".to_string();
            }
        }
    };
    // A hang-up closes the link at once: whatever failed after it (a send,
    // the other side's stream) is the hang-up, not a lost connection.
    let why = if c.hung_up.load(Ordering::Relaxed) {
        String::new()
    } else {
        why
    };
    c.stop_sharing();
    // Its threads may still hold it: stopped here, so that a recording is
    // finished and the echo canceller unloaded before the program ends.
    audio.stop();
    let _ = send(&link, &Msg::End);
    link.close();
    c.end(why);
    Ok(())
}
