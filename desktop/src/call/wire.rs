//! The call service's messages, on its one stream: each a 4-byte big-endian
//! length, then the message in postcard (`remote::wire::frame`).
//!
//! 1. The caller sends [`Msg::Offer`]; the device called answers
//!    [`Msg::Ringing`] (or [`Msg::Busy`]), then, when the user answers,
//!    [`Msg::Accept`] or [`Msg::Decline`], or after a while [`Msg::NoAnswer`].
//! 2. Both send media and [`Msg::Muted`], until either sends [`Msg::End`]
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
    /// The sender's microphone is muted (or not).
    Muted(bool),
    End,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::wire::{frame, read};

    #[test]
    fn messages_round_trip() {
        for m in [
            Msg::Offer {
                codecs: vec![Codec::OpusRtp],
            },
            Msg::Ringing,
            Msg::Decline("busy now".into()),
            Msg::Media(vec![0x80, 96, 0, 1]),
            Msg::Muted(true),
            Msg::End,
        ] {
            let back: Msg = read(&mut frame(&m).unwrap().as_slice()).unwrap();
            assert_eq!(back, m);
        }
    }
}
