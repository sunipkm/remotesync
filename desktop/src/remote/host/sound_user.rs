//! The sound of whoever's session is on the display, for a session that
//! runs as root (a host device's, or the login-screen helper's): their
//! sound server admits its own user only, so a process of that user
//! ([`SOUND_COMMAND`]) captures it and mutes their speakers. It writes the
//! session's messages (`ToViewer`) to its standard output, and ends, with
//! the speakers on again, once its standard input closes: also when the
//! session's process stops without a word.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;

use crate::console::{SOUND_COMMAND, command_as};
use crate::remote::wire::{self, AudioCodec, ToViewer};
use crate::remote::{audio, mute};

/// The user's process: it ends when this is dropped.
pub(super) struct Line {
    pub(super) uid: u32,
    _stdin: ChildStdin,
}

/// Starts capturing user `uid`'s sound: its packets go to `tx`, which
/// closes when it stops (why goes to the log). `home`: root's directory, in
/// which the user's process gets one of its own.
pub(super) fn start(
    uid: u32,
    codec: AudioCodec,
    kbps: u32,
    home: &Path,
    tx: mpsc::Sender<(u64, Vec<u8>)>,
) -> Result<Line> {
    use std::os::unix::fs::{DirBuilderExt as _, chown};
    let own = home.join(format!("sound-{uid}"));
    if !own.is_dir() {
        std::fs::DirBuilder::new().mode(0o700).create(&own)?;
    }
    chown(&own, Some(uid), None).context("the sound's directory")?;
    let mut child = command_as(uid)?
        .args(SOUND_COMMAND)
        .arg(match codec {
            AudioCodec::Opus => "opus",
            AudioCodec::Pcm => "pcm",
            AudioCodec::Aac => bail!("this computer sends Opus or uncompressed sound"),
        })
        .arg(kbps.to_string())
        .arg(&own)
        .env("HOME", &own)
        .env("GST_REGISTRY", own.join("gstreamer-registry.bin"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the sound's process")?;
    let stdin = child.stdin.take().context("no line to the process")?;
    let stdout = child.stdout.take().context("no line from the process")?;
    std::thread::Builder::new()
        .name("desktop-sound".into())
        .spawn(move || {
            let mut from = std::io::BufReader::new(stdout);
            loop {
                match wire::read_viewer(&mut from) {
                    Ok(ToViewer::Audio { micros, data }) => {
                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                            tx.try_send((micros, data))
                        {
                            break;
                        }
                    }
                    Ok(ToViewer::Ended(why)) => {
                        log::info!("desktop: no sound: {why}");
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            // The session looks at it to start the sound again.
            drop(tx);
            drop(from);
            let _ = child.wait();
        })?;
    Ok(Line { uid, _stdin: stdin })
}

/// [`SOUND_COMMAND`]: `<opus|pcm> <kbit/s> <directory>`. The exit code.
pub fn run(args: &[String]) -> i32 {
    let (Some(codec), Some(kbps), Some(home)) = (args.first(), args.get(1), args.get(2)) else {
        return 2;
    };
    let codec = match codec.as_str() {
        "opus" => AudioCodec::Opus,
        "pcm" => AudioCodec::Pcm,
        _ => return 2,
    };
    let Ok(kbps) = kbps.parse::<u32>() else {
        return 2;
    };
    remotesync_core::cli::log_to(Path::new(home), "sound.log");
    // The unit's processes all get SIGTERM as it stops: this one ends with
    // its line instead, after it unmuted the speakers.
    // SAFETY: only ignores a signal; no handler of ours runs.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    let code = match capture(codec, kbps, Path::new(home)) {
        Ok(()) => 0,
        Err(e) => {
            // (Nobody reads it if the session is gone.)
            let _ = tell(&ToViewer::Ended(format!("{e:#}")));
            1
        }
    };
    // (Only if closing the sound hangs.)
    let _ = super::agent::end_within(Duration::from_secs(10));
    code
}

/// The sound to standard output, until standard input closes.
fn capture(codec: AudioCodec, kbps: u32, home: &Path) -> Result<()> {
    let over = Arc::new(AtomicBool::new(false));
    let ends = over.clone();
    std::thread::Builder::new()
        .name("sound-line".into())
        .spawn(move || {
            let _ = std::io::stdin().read(&mut [0u8; 1]);
            ends.store(true, Ordering::Relaxed);
        })?;
    let capture = audio::AudioCapture::start(codec, kbps)?;
    let mut muted = mute::mute_shared(home)
        .map_err(|e| log::info!("desktop: the speakers stay on: {e:#}"))
        .ok();
    while !over.load(Ordering::Relaxed) {
        if let Some(m) = &mut muted {
            m.follow();
        }
        if let Some((micros, data)) = capture.next(Duration::from_millis(100))?
            && tell(&ToViewer::Audio { micros, data }).is_err()
        {
            break;
        }
    }
    Ok(())
}

fn tell(msg: &ToViewer) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(&wire::frame(msg)?)?;
    out.flush()?;
    Ok(())
}

/// Starts the sound as users come and go: a sound server may start after its
/// user's session shows, or start again, so a failed start is repeated.
#[derive(Default)]
pub(super) struct Follow {
    user: Option<u32>,
    tries: u32,
    /// Seconds until the next try.
    wait: u32,
    /// Seconds the sound has gone on.
    going: u32,
}

/// What [`Follow`] wants done.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Keep,
    Stop,
    Start,
}

impl Follow {
    const TRIES: u32 = 5;
    const PAUSE: u32 = 4;

    /// Once a second: `user` is on the display, and `playing`'s sound goes
    /// on.
    pub(super) fn second(&mut self, user: Option<u32>, playing: Option<u32>) -> Change {
        if self.user != user {
            *self = Follow {
                user,
                ..Follow::default()
            };
        }
        if playing == user {
            self.going += 1;
            if self.going > 60 {
                self.tries = 0;
            }
            return Change::Keep;
        }
        self.going = 0;
        if user.is_none() {
            return Change::Stop;
        }
        if self.wait > 0 {
            self.wait -= 1;
            return Change::Keep;
        }
        if self.tries >= Self::TRIES {
            return Change::Keep;
        }
        self.tries += 1;
        self.wait = Self::PAUSE;
        Change::Start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_follows_the_user_on_the_display() {
        let mut f = Follow::default();
        assert_eq!(f.second(None, None), Change::Keep, "the login screen");
        assert_eq!(f.second(Some(1), None), Change::Start, "logged in");
        assert_eq!(f.second(Some(1), Some(1)), Change::Keep);
        assert_eq!(f.second(Some(2), Some(1)), Change::Start, "another user");
        assert_eq!(f.second(None, Some(2)), Change::Stop, "logged out");
    }

    #[test]
    fn a_sound_that_does_not_start_is_tried_a_few_times() {
        let mut f = Follow::default();
        let starts = |f: &mut Follow, secs| {
            (0..secs)
                .filter(|_| f.second(Some(1), None) == Change::Start)
                .count()
        };
        assert_eq!(starts(&mut f, 100), 5);
        for _ in 0..100 {
            f.second(Some(1), Some(1));
        }
        assert_eq!(starts(&mut f, 100), 5, "again after it went on for a while");
    }
}
