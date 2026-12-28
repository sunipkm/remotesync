//! The shared pictures, encoded and sent as the viewer keeps up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use remotesync_core::service::relay::Link;

use super::control::Controls;
use super::{FPS, KBPS, MAX_SIZE, keys, source};
use crate::remote::encode::Encoder;
use crate::remote::pace::{Pacer, Pass};
use crate::remote::wire::{Codec, Monitor, ToViewer, frame};

/// The bitrate through the relay, which other devices share (the calls
/// proposal's decision): less sharp, and slower to settle after a change.
const RELAY_KBPS: u32 = 500;

/// The picture's size as sent: `size` within [`MAX_SIZE`], keeping its
/// shape, in even numbers (H.264's chroma).
pub(super) fn sent_size(size: (u32, u32)) -> (u32, u32) {
    let (w, h) = (size.0.max(2), size.1.max(2));
    let scale = (f64::from(MAX_SIZE.0) / f64::from(w))
        .min(f64::from(MAX_SIZE.1) / f64::from(h))
        .min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

/// How the share is sent as its viewer keeps up.
pub(super) struct Pace {
    pub(super) pacer: Mutex<Pacer>,
    /// A keyframe is needed: the viewer asked, or frames were dropped.
    pub(super) keyframe: AtomicBool,
}

impl Pace {
    pub(super) fn pacer(&self) -> std::sync::MutexGuard<'_, Pacer> {
        self.pacer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An encoder and the thread that sends its frames, until stopped.
struct Encoding {
    encoder: Arc<Encoder>,
    input: (u32, u32),
    halt: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Encoding {
    fn start(
        link: &Arc<Link>,
        input: (u32, u32),
        kbps: u32,
        stop: &Arc<AtomicBool>,
        pace: &Arc<Pace>,
    ) -> Result<Encoding> {
        let output = sent_size(input);
        let encoder = Arc::new(Encoder::start(input, output, FPS, kbps)?);
        let halt = Arc::new(AtomicBool::new(false));
        let (enc, link, own, all) = (encoder.clone(), link.clone(), halt.clone(), stop.clone());
        let pace = pace.clone();
        pace.pacer().restarted();
        let thread = std::thread::Builder::new()
            .name("call-share-send".into())
            .spawn(move || {
                // Drained until this encoder is finished, even once the share
                // stops or a send fails: an encoder whose output nobody takes
                // may block the picture handed to it (Media Foundation's
                // does), and the share would never see that it stopped.
                let mut sending = true;
                while !own.load(Ordering::Relaxed) {
                    let frame_sent = match enc.next(Duration::from_millis(100)) {
                        Ok(Some(f)) if sending && !all.load(Ordering::Relaxed) => {
                            let pass = {
                                let (mut pacer, now) = (pace.pacer(), Instant::now());
                                let pass = pacer.pass(f.keyframe, now);
                                if pass == Pass::Send {
                                    pacer.sent(f.micros, f.data.len(), now);
                                }
                                pass
                            };
                            match pass {
                                Pass::Send => frame(&ToViewer::Frame {
                                    micros: f.micros,
                                    keyframe: f.keyframe,
                                    data: f.data,
                                })
                                .and_then(|bytes| Ok(link.send(&bytes)?)),
                                Pass::Drop => Ok(()),
                                Pass::DropAndAsk => {
                                    pace.keyframe.store(true, Ordering::Relaxed);
                                    Ok(())
                                }
                            }
                        }
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = frame_sent {
                        log::info!("share: {e:#}");
                        all.store(true, Ordering::Relaxed);
                        sending = false;
                    }
                }
            })?;
        Ok(Encoding {
            encoder,
            input,
            halt,
            thread: Some(thread),
        })
    }

    /// Stops its thread, and waits for it.
    fn finish(self) {}
}

/// However the share ends, its thread ends with it: nothing else stops it.
impl Drop for Encoding {
    fn drop(&mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The source's pictures, encoded, to the viewer: its size first, and a new
/// encoder whenever the picture's size changes (a window resized).
pub(super) fn send_pictures(
    link: &Arc<Link>,
    source: &mut dyn source::Source,
    stop: &Arc<AtomicBool>,
    controls: &Arc<Controls>,
    pace: &Arc<Pace>,
    acks: bool,
) -> Result<()> {
    let first = loop {
        if stop.load(Ordering::Relaxed) || source.finished() {
            return Ok(());
        }
        if let Some(p) = source.next(Duration::from_millis(200))? {
            break p;
        }
    };
    let (picture, size) = first;
    let (width, height) = sent_size(size);
    link.send(&frame(&ToViewer::Granted {
        codec: Codec::H264,
        width,
        height,
        input: false,
        platform: std::env::consts::OS.into(),
        monitor: 0,
        monitors: vec![Monitor {
            name: "Shared".into(),
            width,
            height,
            primary: true,
        }],
        live: false,
        acks,
        fps_most: 0,
        clipboard: false,
    })?)?;
    let screen = controls
        .screen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    link.send(&frame(&ToViewer::Controllable(screen))?)?;
    // Through the relay, at its bitrate; at the full one again once the path
    // is direct (the link hears its path as it is read). Lower while the
    // viewer does not keep up.
    let wanted = |link: &Link| {
        let limit = if link.relayed() { RELAY_KBPS } else { KBPS };
        pace.pacer().kbps(limit, Instant::now())
    };
    let mut kbps = wanted(link);
    log::info!("share: at {kbps} kbit/s");
    let mut encoding = Encoding::start(link, size, kbps, stop, pace)?;
    encoding.encoder.push(picture)?;
    while !stop.load(Ordering::Relaxed) && !source.finished() {
        // Both Shift keys at once take control back (the sharer's own
        // typing does not, so that a password prompt can be answered).
        if controls.granted.load(Ordering::Relaxed) && keys::both_shifts() {
            log::info!("share: both Shift keys pressed");
            controls.revoke();
        }
        let now = wanted(link);
        if now != kbps {
            kbps = now;
            log::info!("share: at {kbps} kbit/s");
            if let Err(e) = encoding.encoder.set_kbps(kbps) {
                log::info!("share: the bitrate: {e:#}");
            }
        }
        let asked = pace.keyframe.swap(false, Ordering::Relaxed);
        if asked {
            encoding.encoder.keyframe();
        }
        let Some((picture, size)) = source.next(Duration::from_millis(200))? else {
            // Nothing changed on the screen: the viewer still needs the
            // picture it asked for, or whose frame was dropped.
            if asked || pace.pacer().owes_picture() {
                encoding.encoder.again()?;
            }
            continue;
        };
        if size != encoding.input {
            encoding.finish();
            let (width, height) = sent_size(size);
            link.send(&frame(&ToViewer::Resized { width, height })?)?;
            encoding = Encoding::start(link, size, kbps, stop, pace)?;
        }
        encoding.encoder.push(picture)?;
    }
    encoding.finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Large pictures fit within the limit, in even sizes, keeping their
    /// shape; small ones are kept.
    #[test]
    fn pictures_fit_the_limit() {
        assert_eq!(sent_size((3840, 2160)), (1920, 1080));
        assert_eq!(sent_size((2560, 1600)), (1728, 1080));
        assert_eq!(sent_size((801, 601)), (800, 600));
        assert_eq!(sent_size((0, 0)), (2, 2));
    }
}
