//! A session's sound.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
use super::sound_user;
use super::{SoundOf, put};
use crate::remote::wire::{self, ToViewer};
use crate::remote::{audio, mute};

/// The session's sound: captured on a thread of its own, packets waiting
/// for the connection (dropped when it falls behind), the speakers muted.
pub(super) struct Sound {
    pub(super) codec: wire::AudioCodec,
    /// The codec's configuration (AAC's AudioSpecificConfig).
    config: Vec<u8>,
    pub(super) packets: mpsc::Receiver<(u64, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    /// (None: the user's process mutes.)
    _muted: Option<mute::MuteGuard>,
    #[cfg(target_os = "linux")]
    line: Option<sound_user::Line>,
}

impl Sound {
    /// The sound of user `uid`, from a process of theirs. It may still fail
    /// to start: its packets then end.
    #[cfg(target_os = "linux")]
    fn of(uid: u32, codec: wire::AudioCodec, kbps: u32, home: &std::path::Path) -> Result<Sound> {
        let (tx, packets) = mpsc::channel(100);
        let line = sound_user::start(uid, codec, kbps, home, tx)?;
        Ok(Sound {
            codec,
            config: Vec::new(),
            packets,
            stop: Arc::default(),
            _muted: None,
            line: Some(line),
        })
    }

    /// Whose sound this is, while it goes on: None for this process's user's.
    #[cfg(target_os = "linux")]
    pub(super) fn user(&self) -> Option<u32> {
        self.line
            .as_ref()
            .filter(|_| !self.packets.is_closed())
            .map(|l| l.uid)
    }

    fn start(codec: wire::AudioCodec, kbps: u32, home: &std::path::Path) -> Result<Sound> {
        let mut capture = audio::AudioCapture::start(codec, kbps)?;
        let config = capture.config();
        let muted = mute::mute(home);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, packets) = mpsc::channel(100);
        let (halt, follows) = (stop.clone(), home.to_path_buf());
        std::thread::Builder::new()
            .name("desktop-sound".into())
            .spawn(move || {
                while !halt.load(Ordering::Relaxed) {
                    mute::follow(&follows);
                    match capture.next(Duration::from_millis(100)) {
                        Ok(Some(p)) => {
                            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(p) {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("desktop: {e:#}");
                            match again(codec, kbps, &halt) {
                                Some(c) => capture = c,
                                None => break,
                            }
                        }
                    }
                }
            })?;
        Ok(Sound {
            codec,
            config,
            packets,
            stop,
            _muted: Some(muted),
            #[cfg(target_os = "linux")]
            line: None,
        })
    }
}

/// Capture that failed (the sound server started again, say), started again
/// as soon as it can be: None once the session ended.
fn again(codec: wire::AudioCodec, kbps: u32, halt: &AtomicBool) -> Option<audio::AudioCapture> {
    let mut wait = Duration::from_secs(1);
    loop {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if halt.load(Ordering::Relaxed) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        match audio::AudioCapture::start(codec, kbps) {
            Ok(c) => {
                log::info!("desktop: sound capture started again");
                return Some(c);
            }
            Err(e) => log::debug!("desktop: sound capture: {e:#}"),
        }
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts the session's sound in `codec` and announces it: None (logged)
/// if it doesn't start, or there's no user on the display whose it is.
pub(super) async fn open_sound(
    codec: wire::AudioCodec,
    kbps: u32,
    home: &std::path::Path,
    of: SoundOf,
    wr: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<Option<Sound>> {
    let home = home.to_path_buf();
    let start = move || match of {
        SoundOf::Mine => Sound::start(codec, kbps, &home).map(Some),
        #[cfg(target_os = "linux")]
        SoundOf::Display(user) => user()
            .map(|uid| Sound::of(uid, codec, kbps, &home))
            .transpose(),
    };
    match tokio::task::spawn_blocking(start).await? {
        Ok(None) => Ok(None),
        Ok(Some(s)) => {
            put(
                wr,
                &ToViewer::AudioFormat {
                    codec: s.codec,
                    rate: audio::RATE,
                    channels: audio::CHANNELS,
                    config: s.config.clone(),
                },
            )
            .await?;
            Ok(Some(s))
        }
        Err(e) => {
            log::info!("desktop: no sound: {e:#}");
            Ok(None)
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Needs PipeWire: a session's sound goes on for `REMOTESYNC_TEST_SECONDS`
    /// (2), while outputs may be connected and removed by hand; then the
    /// process stays for `REMOTESYNC_TEST_AFTER` (0) more, for an output
    /// unplugged while muted to be connected again.
    #[test]
    #[ignore = "mutes this computer's speakers"]
    fn a_sessions_sound_goes_on_as_outputs_change() {
        let secs = |name, or| {
            let s = std::env::var(name).map_or(or, |s| s.parse().unwrap());
            Duration::from_secs(s)
        };
        let home = tempfile::tempdir().unwrap();
        let mut sound = Sound::start(wire::AudioCodec::Opus, 128, home.path()).unwrap();
        let mut each = Vec::new();
        let until = Instant::now() + secs("REMOTESYNC_TEST_SECONDS", 2);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_secs(1));
            // (A packet of silence has a few bytes.)
            let (mut all, mut heard) = (0, 0);
            while let Ok((_, p)) = sound.packets.try_recv() {
                all += 1;
                heard += usize::from(p.len() > 100);
            }
            each.push((all, heard));
        }
        println!("packets a second, and those with sound: {each:?}");
        assert!(each.iter().skip(1).all(|(all, _)| *all >= 30));
        drop(sound);
        std::thread::sleep(secs("REMOTESYNC_TEST_AFTER", 0));
    }
}
