//! The host's sound on Windows: not captured yet (sessions from a Windows
//! host are silent); the same interface as Linux's `audio.rs`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use super::wire::AudioCodec;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;

/// No sound from here yet.
pub fn choose(_wanted: &[AudioCodec]) -> Option<AudioCodec> {
    None
}

pub fn restore_after_crash(_home: &Path) {}

pub struct MuteGuard;

pub fn mute(_home: &Path) -> MuteGuard {
    MuteGuard
}

pub struct AudioCapture;

impl AudioCapture {
    pub fn start(_codec: AudioCodec) -> Result<AudioCapture> {
        bail!("no sound from Windows yet")
    }

    pub fn next(&self, _wait: Duration) -> Result<Option<(u64, Vec<u8>)>> {
        Ok(None)
    }
}
