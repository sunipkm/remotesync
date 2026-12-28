//! The bitrate an encoder gives, measured: for `remotesync encoder-test`
//! and the tests.

use std::time::{Duration, Instant};

use super::encode::Encoder;

/// How long is measured, after [`SETTLES`].
const MEASURES: Duration = Duration::from_secs(4);
/// The first keyframe and what follows it are not counted.
const SETTLES: Duration = Duration::from_secs(1);

/// The bitrate of `enc` (kbit/s) on pictures of `size` that all differ,
/// given `fps` times a second: more than fits, so that the encoder's limit
/// shows. And the frames that came, a second: where this computer makes
/// fewer, the bitrate is what `fps` of them would take.
pub(super) fn bitrate(enc: &Encoder, size: (u32, u32), fps: u32) -> (u32, u32) {
    let pictures: Vec<Vec<u8>> = (1..=8).map(|seed| blocks(size, seed)).collect();
    let every = Duration::from_secs(1) / fps.max(1);
    let started = Instant::now();
    let mut next = started;
    let (mut bytes, mut frames) = (0u64, 0u32);
    for picture in pictures.iter().cycle() {
        if started.elapsed() >= SETTLES + MEASURES || enc.push(picture.clone()).is_err() {
            break;
        }
        next += every;
        loop {
            let left = next.saturating_duration_since(Instant::now());
            match enc.next(left) {
                Ok(Some(f)) if started.elapsed() >= SETTLES => {
                    bytes += f.data.len() as u64;
                    frames += 1;
                }
                Ok(Some(_)) => {}
                Ok(None) if !left.is_zero() => {}
                Ok(None) | Err(_) => break,
            }
        }
    }
    let seconds = MEASURES.as_secs().max(1);
    let kbps = bytes * 8 * u64::from(fps) / 1000 / u64::from(frames.max(1));
    (
        u32::try_from(kbps).unwrap_or(u32::MAX),
        frames / seconds as u32,
    )
}

/// A BGRx picture of blocks in soft shades that `seed` picks: at the lowest
/// quality it takes far less than the bitrates measured. (Finer or stronger
/// ones do not fit at any quality, and every encoder goes over its limit.)
fn blocks((w, h): (u32, u32), seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            let n = (x / 16)
                .wrapping_mul(0x9E37_79B1)
                .wrapping_add((y / 16).wrapping_mul(0x85EB_CA77))
                .wrapping_add(seed.wrapping_mul(0xC2B2_AE3D));
            let n = (n ^ (n >> 15)).wrapping_mul(0x2C1B_3C6D);
            // Fine grain, which only a high quality keeps.
            let grain = (n ^ (x * 7 + y * 13 + seed * 5).wrapping_mul(0x9E37_79B1)) >> 28;
            let shade = 96 + ((n >> 24) & 31) as u8 + grain as u8;
            out.extend_from_slice(&[shade, shade, shade, 255]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an H.264 encoder (GStreamer's on Linux).
    #[test]
    #[ignore]
    fn the_bitrate_holds_at_every_frame_rate() {
        const KBPS: u32 = 5_000;
        let size = (1280, 720);
        let mut rates = Vec::new();
        for fps in [30, 60, 120] {
            let enc = Encoder::start(size, size, fps, KBPS).unwrap();
            let (kbps, came) = bitrate(&enc, size, fps);
            println!(
                "{}: {kbps} kbit/s at {fps} frames a second ({came} came)",
                enc.name
            );
            rates.push(kbps);
        }
        assert!(
            rates.iter().all(|r| (KBPS / 2..KBPS * 5 / 4).contains(r)),
            "{rates:?}"
        );
    }
}
