//! `remotesync call …`, the command line's calls.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Control, Event, Events, answer, decline, place};

/// `remotesync call …`, in the app's program (the node must run): `None`
/// when the arguments aren't a call's.
pub fn main_if_call(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("call") {
        return None;
    }
    let home = remotesync_core::config::home_dir();
    let arg = |i: usize| args.get(i).map(String::as_str);
    let id = |i: usize| arg(i).and_then(|v| v.parse::<u64>().ok());
    let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
    let lacking = Lacking::default();
    let events: Events = Arc::new(move |e| match e {
        Event::Ended { why } => {
            let _ = done_tx.send(why);
        }
        e => print(e, &lacking),
    });
    let started = Instant::now();
    let control = match (arg(2), arg(3)) {
        (Some("answer"), _) => match id(3) {
            Some(id) => answer(&home, id, events),
            None => return Some(usage("remotesync call answer <id>")),
        },
        (Some("decline"), _) => {
            return Some(match id(3).map(|i| decline(&home, i)) {
                Some(Ok(())) => {
                    println!("Declined.");
                    0
                }
                Some(Err(e)) => {
                    eprintln!("error: {e:#}");
                    1
                }
                None => usage("remotesync call decline <id>"),
            });
        }
        (Some(device), _) if !device.starts_with('-') => {
            let devices: Vec<String> = args.iter().skip(2).cloned().collect();
            place(&home, &devices, events)
        }
        _ => {
            return Some(usage(
                "remotesync call <device>… (each device rings, and the first to answer takes the call) | answer <id> | decline <id>",
            ));
        }
    };
    {
        let (c, home) = (control.clone(), home.clone());
        let _ = std::thread::Builder::new()
            .name("call-keys".into())
            .spawn(move || read_keys(&c, &home));
    }
    let why = done_rx.recv().unwrap_or_default();
    // A share ends with the call: given a moment to tell its viewer, before
    // this process (and the share's thread) ends.
    control.stop_sharing();
    let until = Instant::now() + Duration::from_secs(2);
    while control.is_sharing() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let secs = started.elapsed().as_secs();
    Some(if why.is_empty() {
        println!("Call ended after {}:{:02}.", secs / 60, secs % 60);
        0
    } else {
        eprintln!("{why}");
        1
    })
}

/// No microphone, no speakers, as last said.
type Lacking = Mutex<(bool, bool)>;

/// Says what became of the call.
fn print(e: Event, lacking: &Lacking) {
    match e {
        Event::Ringing => println!("Ringing…"),
        Event::Connected { datagrams } => println!(
            "Connected{}. Type m and Enter to mute or unmute, s and Enter to share a screen or stop sharing, v and Enter to turn the camera on or off. Enter alone hangs up.",
            if datagrams {
                " (media as datagrams)"
            } else {
                " (media on the stream)"
            }
        ),
        Event::PeerSound(s) => {
            println!(
                "{}",
                if s.no_microphone {
                    "The other device has no microphone."
                } else if s.muted {
                    "The other device is muted."
                } else {
                    "The other device's microphone is on."
                }
            );
            if s.no_speakers {
                println!("The other device has no speakers.");
            }
        }
        Event::Devices(d) => {
            let now = (d.microphone.is_none(), d.speaker.is_none());
            let before =
                std::mem::replace(&mut *lacking.lock().unwrap_or_else(|e| e.into_inner()), now);
            if now.0 && !before.0 {
                println!("No microphone: the other device does not hear this one.");
            }
            if now.1 && !before.1 {
                println!("No speakers: the other device is not heard.");
            }
        }
        Event::Sharing { on: true, .. } => println!("Sharing."),
        Event::Sharing { on: false, why } if why.is_empty() => println!("Sharing stopped."),
        Event::Sharing { on: false, why } => println!("{why}."),
        Event::ControlRequested => println!(
            "The other device asks to control the shared screen. Type c and Enter to allow, or d and Enter to decline."
        ),
        Event::Controlled { on: true } => println!(
            "The other device controls the shared screen. Type t and Enter, or press both Shift keys, to take control back."
        ),
        Event::Controlled { on: false } => println!("Control of the shared screen ended."),
        Event::Camera { on: true, .. } => println!("The camera is sent."),
        Event::Camera { on: false, why } if why.is_empty() => println!("The camera is off."),
        Event::Camera { on: false, why } => println!("{why}."),
        // (The end is told as the command ends.)
        Event::Ended { .. } | Event::PeerVideo { .. } => {}
    }
}

/// The user's keys, a line each, until one hangs up.
fn read_keys(c: &Arc<Control>, home: &std::path::Path) {
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::stdin().read_line(&mut line) {
            Ok(_) if line.trim() == "m" => {
                let muted = !c.muted();
                c.set_muted(muted);
                println!("{}", if muted { "Muted." } else { "Unmuted." });
            }
            Ok(_) if line.trim() == "c" || line.trim() == "d" => {
                if let Err(e) = c.answer_control(line.trim() == "c") {
                    eprintln!("{e:#}.");
                }
            }
            Ok(_) if line.trim() == "t" => c.take_back_control(),
            Ok(_) if line.trim() == "v" => {
                if let Err(e) = c.set_camera(home, !c.camera_on()) {
                    eprintln!("{e:#}.");
                }
            }
            Ok(_) if line.trim() == "s" => {
                if c.is_sharing() {
                    c.stop_sharing();
                } else if let Err(e) = c.share(home) {
                    eprintln!("{e:#}.");
                }
            }
            _ => {
                c.hang_up();
                break;
            }
        }
    }
}

fn usage(u: &str) -> i32 {
    eprintln!("usage: {u}");
    2
}
