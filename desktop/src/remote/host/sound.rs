//! A session's sound.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
use super::sound_user;
use super::{SoundOf, put};
use crate::remote::audio;
use crate::remote::wire::{self, ToViewer};

/// The session's sound: captured on a thread of its own, packets waiting
/// for the connection (dropped when it falls behind), the speakers muted.
pub(super) struct Sound {
    pub(super) codec: wire::AudioCodec,
    /// The codec's configuration (AAC's AudioSpecificConfig).
    config: Vec<u8>,
    pub(super) packets: mpsc::Receiver<(u64, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    /// (None: the user's process mutes.)
    _muted: Option<audio::MuteGuard>,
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
        let capture = audio::AudioCapture::start(codec, kbps)?;
        let config = capture.config();
        let muted = audio::mute(home);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, packets) = mpsc::channel(100);
        let halt = stop.clone();
        std::thread::Builder::new()
            .name("desktop-sound".into())
            .spawn(move || {
                while !halt.load(Ordering::Relaxed) {
                    match capture.next(Duration::from_millis(100)) {
                        Ok(Some(p)) => {
                            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(p) {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("desktop: {e:#}");
                            break;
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
