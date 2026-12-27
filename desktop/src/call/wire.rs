//! The call service's messages, on its one stream: each a 4-byte big-endian
//! length, then the message in postcard (`remote::wire::frame`).
//!
//! 1. The caller sends [`Msg::Offer`]; the device called answers
//!    [`Msg::Ringing`] (or [`Msg::Busy`]), then, when the user answers,
//!    [`Msg::Accept`] or [`Msg::Decline`], or after a while [`Msg::NoAnswer`].
//! 2. Both send media and [`Msg::Sound`], until either sends [`Msg::End`]
//!    or the stream ends. Media are RTP packets as datagrams of the stream
//!    where its path carries them (QUIC), else [`Msg::Media`] on the stream
//!    (TCP); either side takes both.

use serde::{Deserialize, Serialize};

/// How media are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    /// Opus at 48 kHz, one RTP packet (RFC 7587) a message.
    OpusRtp,
}

/// See [`Msg::Sound`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSound {
    pub muted: bool,
    pub no_microphone: bool,
    pub no_speakers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// A call: what the caller sends, preferred first.
    Offer {
        codecs: Vec<Codec>,
    },
    Ringing,
    Accept,
    /// Why, if the user said.
    Decline(String),
    /// Another call runs.
    Busy,
    /// Nobody answered.
    NoAnswer,
    /// One RTP packet.
    Media(Vec<u8>),
    /// The sender's sound: whether its microphone is muted (also where it
    /// has none), and what it lacks. A version up to 0.3.1 sends and reads
    /// the first alone; read with `read_older`.
    Sound(PeerSound),
    End,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::wire::{frame, read, read_older};

    /// The messages up to 0.3.1.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Before {
        Offer { codecs: Vec<Codec> },
        Ringing,
        Accept,
        Decline(String),
        Busy,
        NoAnswer,
        Media(Vec<u8>),
        Muted(bool),
        End,
    }

    #[test]
    fn older_versions_read_and_send_muted_alone() {
        let none = PeerSound {
            muted: true,
            no_microphone: true,
            no_speakers: true,
        };
        let by_old: Before = read(&mut frame(&Msg::Sound(none)).unwrap().as_slice()).unwrap();
        assert_eq!(by_old, Before::Muted(true));
        let old = frame(&Before::Muted(true)).unwrap();
        let read_old: Msg = read_older(&mut old.as_slice()).unwrap();
        assert_eq!(
            read_old,
            Msg::Sound(PeerSound {
                muted: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn messages_round_trip() {
        for m in [
            Msg::Offer {
                codecs: vec![Codec::OpusRtp],
            },
            Msg::Ringing,
            Msg::Decline("busy now".into()),
            Msg::Media(vec![0x80, 96, 0, 1]),
            Msg::Sound(PeerSound {
                muted: true,
                ..Default::default()
            }),
            Msg::End,
        ] {
            let back: Msg = read(&mut frame(&m).unwrap().as_slice()).unwrap();
            assert_eq!(back, m);
        }
    }
}
