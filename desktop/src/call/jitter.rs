//! The jitter buffer: packets in by sequence number, 20 ms frames out at
//! the player's pace, a lost packet recovered from the next one's in-band
//! redundancy, or concealed.

use std::collections::BTreeMap;

use super::opus::Decoder;

/// Packets held before playing starts, and the most held before the oldest
/// are skipped (each is 20 ms).
const START: usize = 3;
const MOST: usize = 10;
/// Frames missing in a row (half a second) after which the sender paused:
/// what comes then starts anew.
const PAUSED: u32 = 25;

pub struct Jitter {
    decoder: Decoder,
    /// Waiting, by sequence number (extended past 16 bits).
    waiting: BTreeMap<u64, Vec<u8>>,
    /// The next to play, once playing.
    next: Option<u64>,
    /// The last sequence number seen, extended.
    last: Option<u64>,
    /// Frames missing in a row.
    missing: u32,
}

impl Jitter {
    pub fn new(decoder: Decoder) -> Jitter {
        Jitter {
            decoder,
            waiting: BTreeMap::new(),
            next: None,
            last: None,
            missing: 0,
        }
    }

    /// A packet arrived (its RTP sequence number and Opus payload).
    pub fn push(&mut self, seq: u16, payload: &[u8]) {
        let seq = match self.last {
            None => u64::from(seq) + (1 << 32),
            Some(last) => {
                // The one nearest the last, across the 16 bits' wrap.
                let base = last & !0xffff;
                [base.wrapping_sub(1 << 16), base, base + (1 << 16)]
                    .into_iter()
                    .map(|b| b + u64::from(seq))
                    .min_by_key(|s| s.abs_diff(last))
                    .unwrap_or(last)
            }
        };
        if self.next.is_some_and(|n| seq < n) {
            return; // Too late: already played or concealed.
        }
        self.last = Some(self.last.map_or(seq, |l| l.max(seq)));
        self.waiting.insert(seq, payload.to_vec());
        // Nothing plays (no speakers): only the latest are kept.
        while self.waiting.len() > MOST * 2 {
            self.waiting.pop_first();
        }
    }

    /// The next 20 ms to play: `None` while waiting for the first packets.
    pub fn pop(&mut self) -> Option<Vec<i16>> {
        let next = match self.next {
            Some(n) => n,
            None => {
                if self.waiting.len() < START {
                    return None;
                }
                *self.waiting.keys().next()?
            }
        };
        // Too far behind (a burst after a stall): catch up.
        let mut next = next;
        while self.waiting.len() > MOST {
            let Some((&first, _)) = self.waiting.iter().next() else {
                break;
            };
            self.waiting.remove(&first);
            next = next.max(first + 1);
        }
        if self.waiting.is_empty() {
            self.missing += 1;
            if self.missing >= PAUSED {
                (self.next, self.last, self.missing) = (None, None, 0);
                return None;
            }
        } else {
            self.missing = 0;
        }
        let pcm = match self.waiting.remove(&next) {
            Some(p) => self.decoder.decode(Some(&p), false),
            None => match self.waiting.get(&(next + 1)) {
                // Lost, but the next packet carries it.
                Some(following) => {
                    let f = following.clone();
                    self.decoder.decode(Some(&f), true)
                }
                None => self.decoder.decode(None, false),
            },
        };
        self.next = Some(next + 1);
        Some(pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::super::opus::{Decoder, Encoder, FRAME, RATE};
    use super::*;

    fn tone(f: usize) -> Vec<i16> {
        (0..FRAME)
            .map(|i| {
                let t = (f * FRAME + i) as f64 / f64::from(RATE);
                (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn reordered_and_lost_packets_still_play() {
        let mut enc = Encoder::new(32).unwrap();
        let packets: Vec<Vec<u8>> = (0..60).map(|f| enc.encode(&tone(f)).unwrap()).collect();
        let mut j = Jitter::new(Decoder::new().unwrap());
        let mut played = 0;
        let mut energy = 0.0f64;
        // Pairs swapped, every 7th lost; sequence numbers wrap past 65535.
        let mut order: Vec<usize> = (0..60).collect();
        for pair in order.chunks_mut(2) {
            pair.reverse();
        }
        for (k, &i) in order.iter().enumerate() {
            if i % 7 != 3 {
                j.push((65_500 + i as u32) as u16, &packets[i]);
            }
            if k >= 3
                && let Some(pcm) = j.pop()
            {
                assert_eq!(pcm.len(), FRAME);
                played += 1;
                if played > 10 {
                    energy += pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / FRAME as f64;
                }
            }
        }
        assert!(played >= 50, "{played} frames played");
        let rms = (energy / f64::from(played - 10)).sqrt();
        assert!(rms > 2500.0, "the tone came out at {rms:.0}");
    }

    #[test]
    fn a_sender_that_paused_is_heard_again() {
        let mut enc = Encoder::new(32).unwrap();
        let mut j = Jitter::new(Decoder::new().unwrap());
        let mut heard = |j: &mut Jitter, from: u16| {
            for f in 0..5 {
                j.push(from + f, &enc.encode(&tone(usize::from(f))).unwrap());
            }
            (0..5).filter(|_| j.pop().is_some()).count()
        };
        assert_eq!(heard(&mut j, 100), 5);
        // Concealed for a while, then silence; numbered on as if nothing
        // was missing.
        let concealed = (0..200).filter(|_| j.pop().is_some()).count();
        assert_eq!(concealed as u32, PAUSED - 1);
        assert_eq!(heard(&mut j, 105), 5);
        // Nobody plays: only the latest wait.
        for _ in 0..100 {
            heard(&mut j, 200);
        }
        assert!(j.waiting.len() <= MOST * 2);
    }
}

/// These packets and GStreamer's (a call's on Linux up to 0.3.0) understand
/// each other.
#[cfg(all(test, target_os = "linux"))]
mod interop {
    use super::super::opus::{Decoder, Encoder, FRAME, RATE};
    use super::super::rtp::{Packetizer, parse};
    use super::Jitter;
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    fn rms(pcm: &[i16]) -> f64 {
        (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt()
    }

    #[test]
    fn gstreamer_plays_these_packets_and_these_play_gstreamers() {
        gst::init().unwrap();
        // This side's packets through GStreamer's jitter buffer and decoder.
        let p = gst::parse::launch(
            "appsrc name=src is-live=true format=time do-timestamp=true \
             caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
             ! rtpjitterbuffer latency=60 ! rtpopusdepay ! opusdec ! audioconvert \
             ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! appsink name=out sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let out = p
            .by_name("out")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let (mut enc, mut pk) = (Encoder::new(32).unwrap(), Packetizer::new());
        for f in 0..50 {
            let pcm: Vec<i16> = (0..FRAME)
                .map(|i| {
                    let t = (f * FRAME + i) as f64 / f64::from(RATE);
                    (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
                })
                .collect();
            let rtp = pk.wrap(&enc.encode(&pcm).unwrap(), FRAME as u32);
            src.push_buffer(gst::Buffer::from_slice(rtp)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        src.end_of_stream().unwrap();
        let mut got = Vec::new();
        while let Some(s) = out.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
            let b = s.buffer().unwrap().map_readable().unwrap();
            got.extend(
                b.as_slice()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            );
        }
        p.set_state(gst::State::Null).unwrap();
        assert!(
            got.len() > 30 * FRAME,
            "GStreamer played {} samples",
            got.len()
        );
        assert!(
            rms(&got[got.len() / 2..]) > 2500.0,
            "GStreamer's tone: {:.0}",
            rms(&got)
        );

        // GStreamer's packets (Linux's sender) through this jitter buffer.
        let p = gst::parse::launch(
            "audiotestsrc num-buffers=50 samplesperbuffer=960 freq=440 volume=0.25 \
             ! audio/x-raw,rate=48000,channels=1 ! opusenc bitrate=32000 frame-size=20 \
             audio-type=voice inband-fec=true ! rtpopuspay pt=96 ! appsink name=out sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let out = p
            .by_name("out")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut j = Jitter::new(Decoder::new().unwrap());
        let mut played = Vec::new();
        while let Some(s) = out.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
            let b = s.buffer().unwrap().map_readable().unwrap();
            let packet = parse(b.as_slice()).unwrap();
            j.push(packet.seq, packet.payload);
            if let Some(pcm) = j.pop() {
                played.extend(pcm);
            }
        }
        p.set_state(gst::State::Null).unwrap();
        assert!(played.len() > 30 * FRAME, "played {} samples", played.len());
        assert!(
            rms(&played[played.len() / 2..]) > 2500.0,
            "the tone: {:.0}",
            rms(&played)
        );
    }
}
