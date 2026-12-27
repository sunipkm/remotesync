//! A session's sound.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;

use super::put;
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
    _muted: audio::MuteGuard,
}

impl Sound {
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
            _muted: muted,
        })
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts the session's sound in `codec` and announces it: None (logged)
/// if it doesn't start.
pub(super) async fn open_sound(
    codec: wire::AudioCodec,
    kbps: u32,
    home: &std::path::Path,
    wr: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<Option<Sound>> {
    let home = home.to_path_buf();
    match tokio::task::spawn_blocking(move || Sound::start(codec, kbps, &home)).await? {
        Ok(s) => {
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
