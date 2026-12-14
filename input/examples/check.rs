//! Exercises this computer's input backend: bounds, warping, injecting,
//! then capturing for a few seconds and printing what arrives. Run it on a
//! test display (e.g. Xvfb) while something else types and moves there:
//!
//!     DISPLAY=:99 cargo run -p remotesync-input --example check

use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_input::{Button, Event, open};

fn main() -> anyhow::Result<()> {
    let d = open()?;
    let b = d.bounds()?;
    println!("bounds {b:?}, access {:?}", d.access());
    d.warp(100, 100)?;
    println!("after warp(100, 100): {:?}", d.pointer()?);
    println!(
        "inject motion +50,+20 -> {:?}",
        d.inject(&Event::Motion { dx: 50, dy: 20 })?
    );
    println!(
        "inject motion far past the edge -> {:?}",
        d.inject(&Event::Motion { dx: -100000, dy: 0 })?
    );
    d.inject(&Event::Key {
        usage: 0x04,
        down: true,
    })?; // A
    d.inject(&Event::Button {
        button: Button::Left,
        down: true,
    })?;
    d.release_all();
    println!("injected a key and a button, released all");

    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let got = got.clone();
        Box::new(move |e: Event| got.lock().unwrap_or_else(|p| p.into_inner()).push(e))
    };
    let capture = d.capture(sink)?;
    println!("capturing for 3 s");
    std::thread::sleep(Duration::from_secs(3));
    drop(capture);
    let got = got.lock().unwrap_or_else(|p| p.into_inner());
    println!("captured {} events:", got.len());
    for e in got.iter().take(40) {
        println!("  {e:?}");
    }
    println!("pointer after capture: {:?}", d.pointer()?);
    Ok(())
}
