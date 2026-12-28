//! The remote desktop's messages, on the one reliable stream of a session
//! (see docs/proposals/remotesync/remote-desktop.md, "Protocol"): each a
//! 4-byte big-endian length, then the message in postcard.
//!
//! 1. The viewer sends [`Hello`]: what it decodes, and its limits.
//! 2. The host answers [`ToViewer::Granted`] or [`ToViewer::Refused`].
//! 3. The host sends [`ToViewer::Frame`]s; the viewer sends input and
//!    requests ([`ToHost`]).

use remotesync_core::protocol::closed;
use serde::{Deserialize, Serialize};

/// How long a session may run through the relay, in all: the relay is
/// shared, and a screen is far more than it is for.
pub const RELAY_SECONDS: u32 = 5 * 60;

/// The largest message either side accepts (a keyframe at 10 Mbit/s is far
/// smaller).
pub const MESSAGE_MAX: usize = 16 * 1024 * 1024;

/// A video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    /// H.264, as an Annex B byte stream: one access unit per frame, the
    /// sequence and picture parameter sets before each keyframe, no
    /// B-frames.
    H264,
}

/// An audio codec. Sound is 48 kHz stereo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    /// Opus, one packet (20 ms) a message.
    Opus,
    /// AAC-LC, one raw access unit (1024 samples) a message; the
    /// AudioSpecificConfig comes in [`ToViewer::AudioFormat`].
    Aac,
    /// Uncompressed: 16-bit signed little-endian samples, interleaved.
    Pcm,
}

/// One of the host's monitors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    /// The system's name for it (`HDMI-1`, `\\.\DISPLAY1`).
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// The viewer's opening message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// What the viewer decodes, preferred first.
    pub codecs: Vec<Codec>,
    /// The largest picture it wants, in pixels; 0: the screen's own size.
    pub max_width: u32,
    pub max_height: u32,
    /// Frames per second, at most.
    pub fps: u32,
    /// The target bitrate, in kbit/s.
    pub kbps: u32,
    /// It wants to send input (the host may still refuse it).
    pub control: bool,
    /// The sound it plays, preferred first; empty: no sound.
    pub audio: Vec<AudioCodec>,
    /// The size for a virtual display, should the host need one (it has no
    /// display turned on): the viewer's screen, in its logical pixels;
    /// (0, 0): the host's choice.
    pub display: (u32, u32),
    /// The monitor to show (an index into [`ToViewer::Granted`]'s list);
    /// None: the primary. Each monitor is a session of its own.
    pub monitor: Option<u32>,
    /// The bitrate of compressed sound, in kbit/s; 0: the host's choice.
    /// (Added later: see [`hello`].)
    pub audio_kbps: u32,
    /// It acknowledges each frame it has taken ([`ToHost::Received`]), to
    /// a host that says it takes them (`acks` in [`ToViewer::Granted`]).
    /// (Added later: see [`hello`].)
    pub acks: bool,
    /// It shares the clipboard's text ([`ToHost::Clipboard`],
    /// [`ToViewer::Clipboard`]), if it controls the host. (Added later: see
    /// [`hello`].)
    pub clipboard: bool,
}

/// The most frames a second a host sends, whatever the viewer asks for.
pub const FPS_MOST: u32 = 120;

/// Fields added at the end of a message since the first version, at most
/// (`audio_kbps`, `acks` and `clipboard` in [`Hello`]; `live`, `acks`,
/// `fps_most` and `clipboard` in [`ToViewer::Granted`]).
const ADDED: usize = 4;

/// `body` as a `T`, with as many fields added at its end as it lacks, each
/// zero: false, 0. (A side from before them ignores what follows the
/// fields it knows.)
fn decode<T: for<'a> Deserialize<'a>>(mut body: Vec<u8>) -> anyhow::Result<T> {
    let mut first = None;
    for _ in 0..=ADDED {
        match postcard::from_bytes(&body) {
            Ok(msg) => return Ok(msg),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
        body.push(0);
    }
    Err(first.map_or_else(|| anyhow::anyhow!("no message"), anyhow::Error::from))
}

/// The viewer's [`Hello`], read from an async stream. One from before
/// `audio_kbps`, `acks` or `clipboard` ends without them: they read as 0 and
/// false.
pub async fn hello(r: &mut (impl tokio::io::AsyncRead + Unpin)) -> anyhow::Result<Hello> {
    decode(body(r).await?)
}

/// From the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToViewer {
    /// The session is on: the picture's size, and whether input is taken.
    Granted {
        codec: Codec,
        width: u32,
        height: u32,
        input: bool,
        /// The host's system (`linux`, `windows`, `macos`).
        platform: String,
        /// The monitor shown (an index into `monitors`).
        monitor: u32,
        /// All the host's monitors: the viewer opens a session for each
        /// other one it shows.
        monitors: Vec<Monitor>,
        /// The host takes the session menu's requests ([`ToHost::Bitrate`],
        /// [`ToHost::Sound`], [`ToHost::Ping`], [`ToHost::SecureAttention`]).
        /// Added later: see [`read_viewer`]; a host from before sends none,
        /// and must not be sent them.
        live: bool,
        /// The host takes [`ToHost::Received`], and holds frames back
        /// while the viewer is behind. Added later, as `live`.
        acks: bool,
        /// The host takes [`ToHost::FrameRate`], up to this many frames a
        /// second. Added later, as `live`: 0 from a host from before, which
        /// must not be sent one (it sends what the [`Hello`] asks for, up
        /// to 60).
        fps_most: u32,
        /// The host shares the clipboard's text with this viewer, which may
        /// send [`ToHost::Clipboard`] and [`ToHost::ShareClipboard`]. Added
        /// later, as `live`.
        clipboard: bool,
    },
    /// No session: why, for the user.
    Refused(String),
    /// The session's path: through the relay, with `seconds_left` before
    /// the host ends it (see [`RELAY_SECONDS`]), or direct again (None).
    Route { seconds_left: Option<u32> },
    /// The sound that follows, until the next of these: its codec, rate
    /// and channels, and the codec's configuration (AAC's
    /// AudioSpecificConfig; empty otherwise). The host's own speakers are
    /// muted while sound is sent.
    AudioFormat {
        codec: AudioCodec,
        rate: u32,
        channels: u8,
        config: Vec<u8>,
    },
    /// One packet of sound, in the last announced format.
    Audio { micros: u64, data: Vec<u8> },
    /// The picture's size changed (the host's resolution did): the frames
    /// from the next keyframe on have this size.
    Resized { width: u32, height: u32 },
    /// One encoded frame. `micros`: when it was captured, on the host's
    /// clock from the session's start.
    Frame {
        micros: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    /// The host ended the session: why.
    Ended(String),
    /// The answer to [`ToHost::Ping`], at once.
    Pong(u64),
    /// From a call's share: whether control may be asked for (a whole
    /// screen is shared, not a window).
    Controllable(bool),
    /// From a call's share: the viewer controls the shared screen from now
    /// on (granted), or no longer (taken back, or ended).
    Control(bool),
    /// Text copied on the host, to a viewer whose [`Hello`] shares the
    /// clipboard.
    Clipboard(String),
}

/// From the viewer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToHost {
    /// The pointer is here: a fraction of the picture's width and height
    /// (0 to 1, from the top left).
    Pointer { x: f32, y: f32 },
    /// A button, the wheel or a key (pointer motion comes as
    /// [`ToHost::Pointer`]).
    Input(remotesync_input::Event),
    /// Let go of every key and button pressed through this session (the
    /// viewer's window lost focus).
    ReleaseAll,
    /// Send a keyframe (the viewer lost its decoder's state).
    Keyframe,
    /// The viewer is done.
    End,
    /// From the node to the console agent hosting the session for it (on
    /// Windows): whether the connection runs through the relay. A
    /// viewer's is ignored.
    Relayed(bool),
    /// From here on, to a host that says it's `live`:
    /// a new target bitrate, in kbit/s (500 to 50 000).
    Bitrate(u32),
    /// Sound on or off: off, the host stops sending it (and its speakers
    /// play again).
    Sound(bool),
    /// Answered with [`ToViewer::Pong`]: the round trip's time.
    Ping(u64),
    /// Ctrl+Alt+Del: Windows' secure attention sequence (the service sends
    /// it); Linux's key combination.
    SecureAttention,
    /// To a call's share that says it is [`ToViewer::Controllable`]: the
    /// viewer asks to control the shared screen; the sharer answers with
    /// [`ToViewer::Control`].
    RequestControl,
    /// The viewer gives control back.
    ReleaseControl,
    /// To a host that says it takes `acks`, from a viewer that said so in
    /// its [`Hello`]: the frame captured at these `micros` (and each one
    /// before it) went to the decoder. The host drops frames while the
    /// oldest one not acknowledged waits too long, so that a viewer that
    /// fell behind (or a path that slowed) shows the live picture again
    /// at once instead of every frame in between.
    Received(u64),
    /// To a host that says it takes it (`fps_most`): frames per second from
    /// here on, at most.
    FrameRate(u32),
    /// To a host that shares the clipboard (`clipboard`): text copied on
    /// the viewer's computer.
    Clipboard(String),
    /// To such a host: sharing on or off (off, the host sends nothing).
    ShareClipboard(bool),
}

/// A message from the host, read blocking. A `Granted` from a host from
/// before `live` or `acks` ends without them: they read as false.
pub fn read_viewer(r: &mut impl std::io::Read) -> anyhow::Result<ToViewer> {
    read_older(r)
}

/// As [`read`], of a message that an older version may send without the
/// fields added at its end since: they read as zero.
pub fn read_older<T: for<'a> Deserialize<'a>>(r: &mut impl std::io::Read) -> anyhow::Result<T> {
    let mut prefix = [0u8; 4];
    r.read_exact(&mut prefix).map_err(closed)?;
    let mut body = vec![0u8; length(prefix)?];
    r.read_exact(&mut body).map_err(closed)?;
    decode(body)
}

/// The message as sent: its length, then its bytes.
pub fn frame<T: Serialize>(msg: &T) -> anyhow::Result<Vec<u8>> {
    let body = postcard::to_stdvec(msg)?;
    let len = u32::try_from(body.len())?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// A message's length, from its 4-byte prefix; an error above
/// [`MESSAGE_MAX`].
pub fn length(prefix: [u8; 4]) -> std::io::Result<usize> {
    let len = u32::from_be_bytes(prefix) as usize;
    if len > MESSAGE_MAX {
        return Err(std::io::Error::other(format!("message of {len} bytes")));
    }
    Ok(len)
}

/// Reads one message (blocking).
pub fn read<T: for<'a> Deserialize<'a>>(r: &mut impl std::io::Read) -> anyhow::Result<T> {
    let mut prefix = [0u8; 4];
    r.read_exact(&mut prefix).map_err(closed)?;
    let mut body = vec![0u8; length(prefix)?];
    r.read_exact(&mut body).map_err(closed)?;
    Ok(postcard::from_bytes(&body)?)
}

/// Reads one message from an async stream.
pub async fn read_async<T: for<'a> Deserialize<'a>>(
    r: &mut (impl tokio::io::AsyncRead + Unpin),
) -> anyhow::Result<T> {
    Ok(postcard::from_bytes(&body(r).await?)?)
}

/// One message's bytes.
async fn body(r: &mut (impl tokio::io::AsyncRead + Unpin)) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut prefix = [0u8; 4];
    r.read_exact(&mut prefix).await.map_err(closed)?;
    let mut body = vec![0u8; length(prefix)?];
    r.read_exact(&mut body).await.map_err(closed)?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_the_trip() {
        let hello = Hello {
            codecs: vec![Codec::H264],
            max_width: 1920,
            max_height: 1080,
            fps: 30,
            kbps: 5000,
            control: true,
            audio: vec![AudioCodec::Opus, AudioCodec::Pcm],
            display: (1512, 982),
            monitor: Some(1),
            audio_kbps: 256,
            acks: true,
            clipboard: true,
        };
        let back: Hello = read(&mut frame(&hello).unwrap().as_slice()).unwrap();
        assert_eq!(back, hello);
        let f = ToViewer::Frame {
            micros: 33_333,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67],
        };
        let back: ToViewer = read(&mut frame(&f).unwrap().as_slice()).unwrap();
        assert_eq!(back, f);
        let k = ToHost::Input(remotesync_input::Event::Key {
            usage: 0x04,
            down: true,
        });
        let back: ToHost = read(&mut frame(&k).unwrap().as_slice()).unwrap();
        assert_eq!(back, k);
    }

    /// Sessions between versions from before and after `audio_kbps`.
    #[tokio::test]
    async fn a_hello_without_the_sounds_bitrate_is_understood() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Before {
            codecs: Vec<Codec>,
            max_width: u32,
            max_height: u32,
            fps: u32,
            kbps: u32,
            control: bool,
            audio: Vec<AudioCodec>,
            display: (u32, u32),
            monitor: Option<u32>,
        }
        for monitor in [None, Some(1)] {
            let before = Before {
                codecs: vec![Codec::H264],
                max_width: 0,
                max_height: 0,
                fps: 30,
                kbps: 20_000,
                control: true,
                audio: vec![AudioCodec::Opus, AudioCodec::Pcm],
                display: (1512, 982),
                monitor,
            };
            let sent = frame(&before).unwrap();
            let mut now = hello(&mut sent.as_slice()).await.unwrap();
            assert_eq!(
                (now.kbps, now.monitor, now.audio_kbps),
                (20_000, monitor, 0)
            );
            // And the other way: the new one, by a host from before.
            now.audio_kbps = 256;
            let sent = frame(&now).unwrap();
            assert_eq!(hello(&mut sent.as_slice()).await.unwrap(), now);
            assert_eq!(read::<Before>(&mut sent.as_slice()).unwrap(), before);
        }
    }

    /// A viewer and a host from before and after `live`.
    #[test]
    fn a_grant_without_live_is_understood() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Before {
            Granted {
                codec: Codec,
                width: u32,
                height: u32,
                input: bool,
                platform: String,
                monitor: u32,
                monitors: Vec<Monitor>,
            },
        }
        let before = Before::Granted {
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            input: true,
            platform: "windows".into(),
            monitor: 0,
            monitors: vec![],
        };
        let sent = frame(&before).unwrap();
        let now = read_viewer(&mut sent.as_slice()).unwrap();
        assert!(matches!(
            now,
            ToViewer::Granted {
                live: false,
                width: 1920,
                ..
            }
        ));
        // A viewer from before reads the new one.
        let now = ToViewer::Granted {
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            input: true,
            platform: "windows".into(),
            monitor: 0,
            monitors: vec![],
            live: true,
            acks: true,
            fps_most: 120,
            clipboard: true,
        };
        let sent = frame(&now).unwrap();
        assert_eq!(read::<Before>(&mut sent.as_slice()).unwrap(), before);
        assert_eq!(read_viewer(&mut sent.as_slice()).unwrap(), now);
        // One from before `fps_most` and `clipboard`.
        let mut sent = sent;
        sent.truncate(sent.len() - 2);
        let len = u32::try_from(sent.len() - 4).unwrap();
        sent.splice(..4, len.to_be_bytes());
        assert!(matches!(
            read_viewer(&mut sent.as_slice()).unwrap(),
            ToViewer::Granted {
                live: true,
                acks: true,
                fps_most: 0,
                clipboard: false,
                ..
            }
        ));
    }

    /// A viewer from before `acks` (with `audio_kbps`) and one after.
    #[tokio::test]
    async fn a_hello_without_acks_is_understood() {
        let now = Hello {
            codecs: vec![Codec::H264],
            max_width: 0,
            max_height: 0,
            fps: 30,
            kbps: 20_000,
            control: true,
            audio: vec![AudioCodec::Opus],
            display: (1512, 982),
            monitor: Some(1),
            audio_kbps: 256,
            acks: true,
            clipboard: true,
        };
        let mut sent = frame(&now).unwrap();
        // Without its last bytes (`acks` and `clipboard`), as a viewer from
        // before sends it.
        sent.truncate(sent.len() - 2);
        let len = u32::try_from(sent.len() - 4).unwrap();
        sent.splice(..4, len.to_be_bytes());
        let before = hello(&mut sent.as_slice()).await.unwrap();
        assert_eq!(
            before,
            Hello {
                acks: false,
                clipboard: false,
                ..now.clone()
            }
        );
        let r = ToHost::Received(1_234_567);
        let back: ToHost = read(&mut frame(&r).unwrap().as_slice()).unwrap();
        assert_eq!(back, r);
        let c = ToHost::Clipboard("two\nlines".into());
        let back: ToHost = read(&mut frame(&c).unwrap().as_slice()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn an_oversized_message_is_refused() {
        let mut bytes = (MESSAGE_MAX as u32 + 1).to_be_bytes().to_vec();
        bytes.extend_from_slice(&[0; 8]);
        assert!(read::<ToHost>(&mut bytes.as_slice()).is_err());
    }
}
