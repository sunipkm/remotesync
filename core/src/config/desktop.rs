//! The settings of remote desktops and calls, which other processes read on
//! their own.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::yes;
use super::{CONFIG_FILE, CallDevice};

/// Remote desktop, to this device and from it, in `config.toml`
/// (`[remote_desktop]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteDesktop {
    /// The account's other devices may view and control this screen.
    #[serde(default = "yes")]
    pub allow: bool,
    /// The screen locks when the last session that controlled it ends.
    #[serde(default = "yes")]
    pub lock_on_disconnect: bool,
    /// What this device asks of the ones it views: the picture's and the
    /// sound's bitrate, in kbit/s.
    #[serde(default = "default_video_kbps")]
    pub video_kbps: u32,
    #[serde(default = "default_audio_kbps")]
    pub audio_kbps: u32,
    /// Frames per second, at most, asked of them.
    #[serde(default = "default_fps")]
    pub fps: u32,
}

fn default_video_kbps() -> u32 {
    20_000
}

fn default_audio_kbps() -> u32 {
    128
}

fn default_fps() -> u32 {
    30
}

impl RemoteDesktop {
    /// The frame rates that can be set.
    pub const FPS: std::ops::RangeInclusive<u32> = 10..=120;
    /// The bitrates that can be set, in kbit/s.
    pub const VIDEO_KBPS: std::ops::RangeInclusive<u32> = 500..=50_000;
    pub const AUDIO_KBPS: std::ops::RangeInclusive<u32> = 32..=256;

    /// The settings in `home`, for a program that isn't the node (remote
    /// desktop's viewer): only read, and the defaults if they can't be.
    pub fn read(home: &Path) -> RemoteDesktop {
        #[derive(Default, Deserialize)]
        struct File {
            #[serde(default)]
            remote_desktop: RemoteDesktop,
        }
        std::fs::read_to_string(home.join(CONFIG_FILE))
            .ok()
            .and_then(|text| toml::from_str::<File>(&text).ok())
            .unwrap_or_default()
            .remote_desktop
    }
}

impl Default for RemoteDesktop {
    fn default() -> Self {
        RemoteDesktop {
            allow: true,
            lock_on_disconnect: true,
            video_kbps: default_video_kbps(),
            audio_kbps: default_audio_kbps(),
            fps: default_fps(),
        }
    }
}

/// The microphone, speakers and camera of calls, in `config.toml`
/// (`[calls]`); none: the system's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<CallDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speakers: Option<CallDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<CallDevice>,
}

impl Calls {
    /// The settings in `home`, for a program that isn't the node (the one
    /// that holds the call): only read; `None` if they can't be.
    pub fn read(home: &Path) -> Option<Calls> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            calls: Calls,
        }
        let text = std::fs::read_to_string(home.join(CONFIG_FILE)).ok()?;
        Some(toml::from_str::<File>(&text).ok()?.calls)
    }
}
