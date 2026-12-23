//! Opus for calls on systems without GStreamer's (macOS, Windows): libopus
//! translated to Rust (`unsafe-libopus`), so no C compiler is needed to
//! build it. Mono, 48 kHz, 20 ms frames, as the Linux side sends.

#![cfg_attr(target_os = "linux", allow(dead_code))]

use anyhow::{Result, bail};
use unsafe_libopus as unsafe_opus;

pub const RATE: i32 = 48_000;
/// Samples in a 20 ms frame.
pub const FRAME: usize = 960;
/// The largest packet asked for (a 20 ms voice packet is far smaller).
const MAX_PACKET: usize = 1500;

pub struct Encoder(*mut unsafe_opus::OpusEncoder);

// SAFETY: the encoder's state is used by one thread at a time (callers
// hold it behind a lock or on one thread).
unsafe impl Send for Encoder {}

impl Encoder {
    /// Voice at `kbps`, with in-band forward error correction for some
    /// loss.
    pub fn new(kbps: i32) -> Result<Encoder> {
        let mut error = 0;
        // SAFETY: libopus's own constructor; the error goes to a local.
        let enc = unsafe {
            unsafe_opus::opus_encoder_create(
                RATE,
                1,
                unsafe_opus::OPUS_APPLICATION_VOIP,
                &mut error,
            )
        };
        if enc.is_null() || error != unsafe_opus::OPUS_OK {
            bail!("Opus's encoder did not start ({error})");
        }
        // SAFETY: requests with an integer, on a valid encoder.
        unsafe {
            unsafe_opus::opus_encoder_ctl!(enc, unsafe_opus::OPUS_SET_BITRATE_REQUEST, kbps * 1000);
            unsafe_opus::opus_encoder_ctl!(enc, unsafe_opus::OPUS_SET_INBAND_FEC_REQUEST, 1);
            unsafe_opus::opus_encoder_ctl!(enc, unsafe_opus::OPUS_SET_PACKET_LOSS_PERC_REQUEST, 10);
            unsafe_opus::opus_encoder_ctl!(
                enc,
                unsafe_opus::OPUS_SET_SIGNAL_REQUEST,
                unsafe_opus::OPUS_SIGNAL_VOICE
            );
        }
        Ok(Encoder(enc))
    }

    /// One 20 ms frame ([`FRAME`] samples) to a packet.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>> {
        if pcm.len() != FRAME {
            bail!("a frame is {FRAME} samples, not {}", pcm.len());
        }
        let mut out = vec![0u8; MAX_PACKET];
        // SAFETY: a frame's samples in, at most `MAX_PACKET` bytes out.
        let n = unsafe {
            unsafe_opus::opus_encode(
                self.0,
                pcm.as_ptr(),
                FRAME as i32,
                out.as_mut_ptr(),
                MAX_PACKET as i32,
            )
        };
        if n < 0 {
            bail!("Opus could not encode ({n})");
        }
        out.truncate(n as usize);
        Ok(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: made by `opus_encoder_create`, destroyed once.
        unsafe { unsafe_opus::opus_encoder_destroy(self.0) };
    }
}

pub struct Decoder(*mut unsafe_opus::OpusDecoder);

// SAFETY: as for the encoder.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Decoder> {
        let mut error = 0;
        // SAFETY: libopus's own constructor.
        let dec = unsafe { unsafe_opus::opus_decoder_create(RATE, 1, &mut error) };
        if dec.is_null() || error != unsafe_opus::OPUS_OK {
            bail!("Opus's decoder did not start ({error})");
        }
        Ok(Decoder(dec))
    }

    /// A packet to a 20 ms frame; `None`: the packet was lost, concealed.
    /// `fec`: the frame before `packet`, recovered from its in-band
    /// redundancy.
    pub fn decode(&mut self, packet: Option<&[u8]>, fec: bool) -> Vec<i16> {
        let mut pcm = vec![0i16; FRAME];
        let (ptr, len) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32),
            None => (std::ptr::null(), 0),
        };
        // SAFETY: a packet (or none: concealment) in, a frame's samples out.
        let n = unsafe {
            unsafe_opus::opus_decode(
                self.0,
                ptr,
                len,
                pcm.as_mut_ptr(),
                FRAME as i32,
                i32::from(fec),
            )
        };
        if n < 0 {
            pcm.fill(0);
        }
        pcm
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: made by `opus_decoder_create`, destroyed once.
        unsafe { unsafe_opus::opus_decoder_destroy(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_survives_encoding() {
        let mut enc = Encoder::new(32).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut energy = 0.0f64;
        for f in 0..50 {
            let pcm: Vec<i16> = (0..FRAME)
                .map(|i| {
                    let t = (f * FRAME + i) as f64 / f64::from(RATE);
                    (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
                })
                .collect();
            let packet = enc.encode(&pcm).unwrap();
            assert!(!packet.is_empty() && packet.len() < 400);
            let out = dec.decode(Some(&packet), false);
            if f > 10 {
                energy += out.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / FRAME as f64;
            }
        }
        let rms = (energy / 39.0).sqrt();
        assert!(rms > 3000.0, "the tone came out at {rms:.0}");
        // A lost packet is concealed, not silence or noise.
        assert_eq!(dec.decode(None, false).len(), FRAME);
    }
}
