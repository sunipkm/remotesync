//! The sound of a call before it is answered: a ringtone on the device
//! called, and a ringback tone for the caller while the other side rings.
//! Both are made here, and play on the speakers that calls use.

use std::f32::consts::TAU;
use std::path::Path;

use anyhow::Result;

use super::audio::{Keeper, Sides, system};
use super::opus::RATE;

/// What plays, over and over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tune {
    /// This device is called.
    Ringtone,
    /// The other side rings.
    Ringback,
}

/// The ringtone's notes: when each starts (seconds) and its pitch (Hz).
const NOTES: [(f32, f32); 8] = [
    (0.00, 659.26),
    (0.16, 830.61),
    (0.32, 987.77),
    (0.48, 1318.51),
    (0.96, 659.26),
    (1.12, 830.61),
    (1.28, 987.77),
    (1.44, 1318.51),
];
/// How long the ringtone and the ringback take before they repeat, and how
/// long the ringback sounds (as telephones in North America do it).
const RINGTONE: f32 = 3.0;
const RINGBACK: f32 = 6.0;
const RINGBACK_ON: f32 = 2.0;

impl Tune {
    /// The sample `n` of it (48 kHz), from -1 to 1.
    fn at(self, n: u64) -> f32 {
        let period = match self {
            Tune::Ringtone => RINGTONE,
            Tune::Ringback => RINGBACK,
        };
        let samples = (period * RATE as f32) as u64;
        let t = (n % samples) as f32 / RATE as f32;
        match self {
            // Struck notes that fade, with a little of their octave.
            Tune::Ringtone => NOTES
                .iter()
                .filter(|(from, _)| t >= *from)
                .map(|(from, hz)| {
                    let t = t - from;
                    let strike = (t / 0.004).min(1.0) * (-t * 5.0).exp();
                    let end = ((period - from - t) / 0.05).clamp(0.0, 1.0);
                    let wave = (TAU * hz * t).sin() + 0.3 * (TAU * 2.0 * hz * t).sin();
                    0.22 * strike * end * wave
                })
                .sum(),
            Tune::Ringback => {
                let edge = (t / 0.01).min((RINGBACK_ON - t) / 0.01).clamp(0.0, 1.0);
                0.08 * edge * ((TAU * 440.0 * t).sin() + (TAU * 480.0 * t).sin())
            }
        }
    }
}

/// A tune playing, until dropped.
pub struct Ring {
    keeper: Keeper,
}

impl Ring {
    pub fn start(home: &Path, tune: Tune) -> Result<Ring> {
        let mut n = 0u64;
        let keeper = Keeper::start(
            system(),
            home,
            Sides {
                microphone: false,
                speakers: true,
            },
            false,
            |_: &[i16]| {},
            move |out: &mut [i16]| {
                for s in out.iter_mut() {
                    *s = (tune.at(n).clamp(-1.0, 1.0) * 32767.0) as i16;
                    n += 1;
                }
            },
        )?;
        Ok(Ring { keeper })
    }

    /// Stops it, and waits until the speakers are free.
    pub fn stop(self) {
        self.keeper.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "plays on this computer's speakers"]
    fn the_tunes_play() {
        for tune in [Tune::Ringtone, Tune::Ringback] {
            let ring = Ring::start(Path::new(""), tune).unwrap();
            std::thread::sleep(std::time::Duration::from_secs(4));
            ring.stop();
        }
    }

    #[test]
    fn the_tunes_sound_and_repeat_without_a_click() {
        for (tune, period) in [(Tune::Ringtone, RINGTONE), (Tune::Ringback, RINGBACK)] {
            let samples = (period * RATE as f32) as u64;
            let all: Vec<f32> = (0..samples * 2).map(|n| tune.at(n)).collect();
            let loudest = all.iter().fold(0.0f32, |l, s| l.max(s.abs()));
            assert!((0.1..0.9).contains(&loudest), "{tune:?}: {loudest}");
            let jump = all
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0, f32::max);
            assert!(jump < 0.12, "{tune:?} jumps by {jump}");
            assert_eq!(all[..samples as usize], all[samples as usize..]);
        }
        // The ringback is silent between its tones.
        assert_eq!(Tune::Ringback.at(3 * RATE as u64), 0.0);
    }
}
