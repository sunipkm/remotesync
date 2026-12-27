//! The Mac's speakers silenced for a session where the output has no mute
//! control (many monitors): a Core Audio process tap takes the programs'
//! sound before it reaches any output, and the session sends the tap's.
//!
//! A tap needs a permission of its own (System Audio Recording), and one
//! without it delivers silence instead of an error. So a tap first listens
//! beside the session's usual capture, and mutes only once it heard a sound:
//! a session never loses its sound to a tap.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_audio::{
    AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID,
    AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareCreateProcessTap, AudioHardwareDestroyAggregateDevice,
    AudioHardwareDestroyProcessTap, AudioObjectID, CATapDescription, CATapMuteBehavior,
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePropertyNominalSampleRate,
    kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectSystemObject,
    kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, kAudioTapPropertyFormat,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

use super::audio::{Feed, RATE, address, can_mute, default_device, get, get_for, interleaved, uid};

/// How often the output and the tap are looked at.
const LOOK_EVERY: Duration = Duration::from_millis(200);

/// How much sound the usual capture hears before a tap that heard none is
/// one without the permission.
const DEAF_AFTER: Duration = Duration::from_secs(3);

/// How long a tap may go without a call (it is called in silence as well).
const STALLED_AFTER: Duration = Duration::from_secs(3);

/// The wait before the next tap, after one that failed or heard nothing.
const AGAIN: Duration = Duration::from_secs(10);

/// Silences outputs without a mute control until `stop`: for a thread of
/// the capture's that `feed` belongs to.
pub(super) fn silence(feed: &Arc<Feed>, stop: &AtomicBool) {
    let mut tap: Option<Tap> = None;
    let mut permitted = false;
    let mut again = Instant::now();
    let mut told = false;
    while !stop.load(Ordering::Relaxed) {
        let output = Output::to_silence();
        let next = match &tap {
            None if output.is_some() && Instant::now() >= again => Next::Start,
            None => Next::Keep,
            Some(t) => next(&t.seen(output.as_ref(), feed)),
        };
        if next != Next::Keep {
            // The usual capture goes on, until the next tap hears something.
            drop(tap.take());
            feed.back_to_stream();
        }
        match next {
            Next::Keep | Next::End => {}
            Next::Start | Next::Mute => {
                permitted |= next == Next::Mute;
                match output.map(|o| Tap::start(o, permitted, feed)).transpose() {
                    Ok(t) => {
                        if permitted && t.is_some() {
                            log::info!("desktop: the speakers are silenced through a tap");
                        }
                        tap = t;
                    }
                    Err(e) => {
                        log::warn!("desktop: the speakers stay on: {e:#}");
                        again = Instant::now() + AGAIN;
                    }
                }
            }
            Next::Deaf => {
                if !std::mem::replace(&mut told, true) {
                    log::warn!(
                        "desktop: the speakers stay on: macOS does not permit RemoteSync to record the system's audio"
                    );
                }
                permitted = false;
                again = Instant::now() + AGAIN;
            }
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

/// What to do about the tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Keep,
    /// Another one in its place.
    Start,
    /// It heard a sound, so it may: another one that mutes.
    Mute,
    /// It isn't permitted to hear: none for now.
    Deaf,
    /// The output can be muted by itself.
    End,
}

/// What shows how a tap does.
struct Seen {
    /// The default output has to be silenced by a tap.
    needed: bool,
    /// It is the one the tap was started for.
    same: bool,
    mutes: bool,
    heard: bool,
    /// The sound the usual capture heard since.
    elsewhere: Duration,
    /// Since the tap's last call.
    quiet: Duration,
}

fn next(tap: &Seen) -> Next {
    if !tap.needed {
        Next::End
    } else if !tap.same || tap.quiet >= STALLED_AFTER {
        Next::Start
    } else if tap.heard {
        if tap.mutes { Next::Keep } else { Next::Mute }
    } else if tap.elsewhere >= DEAF_AFTER {
        Next::Deaf
    } else {
        Next::Keep
    }
}

/// An output, as it matters to a tap.
#[derive(Clone, PartialEq)]
struct Output {
    uid: String,
    rate: f64,
}

impl Output {
    /// The default output, if there is one and it has no mute control.
    fn to_silence() -> Option<Output> {
        let device = default_device().ok()?;
        if can_mute(device) {
            return None;
        }
        Some(Output {
            uid: uid(device).ok()?,
            rate: get(device, address(kAudioDevicePropertyNominalSampleRate)).ok()?,
        })
    }
}

/// What a tap's calls leave.
struct Calls {
    heard: AtomicBool,
    last: Mutex<Instant>,
}

/// A running tap of what all programs but this one play; it ends when
/// dropped, and with this process.
struct Tap {
    output: Output,
    mutes: bool,
    calls: Arc<Calls>,
    // Ended in this order.
    _running: Running,
    _device: Aggregate,
    _tap: ProcessTap,
}

impl Tap {
    fn start(output: Output, mutes: bool, feed: &Arc<Feed>) -> Result<Tap> {
        let (tap, id) = ProcessTap::new(mutes)?;
        let format: AudioStreamBasicDescription =
            get(tap.0, address(kAudioTapPropertyFormat)).context("the tap's format")?;
        if format.mSampleRate < 1.0 {
            bail!("a tap without a sample rate");
        }
        let device = Aggregate::of(&id)?;
        let calls = Arc::new(Calls {
            heard: AtomicBool::new(false),
            last: Mutex::new(Instant::now()),
        });
        feed.listen_anew();
        let (called, to) = (calls.clone(), feed.clone());
        let resampler = Mutex::new(Resampler::new(format.mSampleRate / f64::from(RATE)));
        let running = Running::start(&device, move |list| {
            *called.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            // SAFETY: Core Audio's buffers, valid during this call.
            let samples = match unsafe { interleaved(list) } {
                Ok(s) => s,
                Err(e) => return log::debug!("desktop: a tap's sound: {e:#}"),
            };
            if samples.iter().any(|s| *s != 0) {
                called.heard.store(true, Ordering::Relaxed);
            }
            if mutes && called.heard.load(Ordering::Relaxed) {
                let mut resampler = resampler.lock().unwrap_or_else(|e| e.into_inner());
                to.tapped(resampler.resample(samples));
            }
        })?;
        Ok(Tap {
            output,
            mutes,
            calls,
            _running: running,
            _device: device,
            _tap: tap,
        })
    }

    fn seen(&self, output: Option<&Output>, feed: &Feed) -> Seen {
        let last = *self.calls.last.lock().unwrap_or_else(|e| e.into_inner());
        Seen {
            needed: output.is_some(),
            same: output == Some(&self.output),
            mutes: self.mutes,
            heard: self.calls.heard.load(Ordering::Relaxed),
            elsewhere: feed.heard(),
            quiet: last.elapsed(),
        }
    }
}

fn done(status: i32, what: &str) -> Result<()> {
    if status != 0 {
        bail!("{what}: Core Audio error {status}");
    }
    Ok(())
}

/// The tap itself, which only this process sees.
struct ProcessTap(AudioObjectID);

impl ProcessTap {
    /// The tap and its UID.
    fn new(mutes: bool) -> Result<(ProcessTap, Retained<NSString>)> {
        // A viewer in this same program isn't sent back, as in the usual
        // capture. (Unknown, 0: this process plays nothing.)
        let own: AudioObjectID = get_for(
            kAudioObjectSystemObject as AudioObjectID,
            address(kAudioHardwarePropertyTranslatePIDToProcessObject),
            i32::try_from(std::process::id())?,
        )
        .unwrap_or(0);
        let own: Vec<_> = (own != 0)
            .then(|| NSNumber::new_u32(own))
            .into_iter()
            .collect();
        let mut id: AudioObjectID = 0;
        // SAFETY: a new description, set up before it's used; the ID is
        // written to a valid place.
        unsafe {
            let tap = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &NSArray::from_retained_slice(&own),
            );
            tap.setName(&NSString::from_str("RemoteSync"));
            tap.setPrivate(true);
            tap.setMuteBehavior(if mutes {
                CATapMuteBehavior::MutedWhenTapped
            } else {
                CATapMuteBehavior::Unmuted
            });
            done(
                AudioHardwareCreateProcessTap(Some(&tap), &mut id),
                "a tap of the sound",
            )?;
            Ok((ProcessTap(id), tap.UUID().UUIDString()))
        }
    }
}

impl Drop for ProcessTap {
    fn drop(&mut self) {
        // SAFETY: the tap made above, ended once.
        unsafe { AudioHardwareDestroyProcessTap(self.0) };
    }
}

/// The device a tap is read through, which only this process sees.
struct Aggregate(AudioObjectID);

impl Aggregate {
    fn of(tap: &NSString) -> Result<Aggregate> {
        let key = |k: &std::ffi::CStr| NSString::from_str(&k.to_string_lossy());
        let yes = NSNumber::new_bool(true);
        let taps =
            NSArray::from_retained_slice(&[NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    &*key(kAudioSubTapUIDKey),
                    &*key(kAudioSubTapDriftCompensationKey),
                ],
                &[tap.as_ref(), yes.as_ref()],
            )]);
        let name = NSString::from_str("RemoteSync");
        let uid = NSUUID::new().UUIDString();
        let description = NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                &*key(kAudioAggregateDeviceNameKey),
                &*key(kAudioAggregateDeviceUIDKey),
                &*key(kAudioAggregateDeviceIsPrivateKey),
                &*key(kAudioAggregateDeviceTapAutoStartKey),
                &*key(kAudioAggregateDeviceTapListKey),
            ],
            &[
                name.as_ref(),
                uid.as_ref(),
                yes.as_ref(),
                yes.as_ref(),
                taps.as_ref(),
            ],
        );
        let mut id: AudioObjectID = 0;
        // SAFETY: NSDictionary and CFDictionary are the same objects
        // (toll-free bridged); the ID is written to a valid place.
        unsafe {
            let description = &*Retained::as_ptr(&description).cast::<CFDictionary>();
            done(
                AudioHardwareCreateAggregateDevice(description, NonNull::from(&mut id)),
                "a device for the tap",
            )?;
        }
        Ok(Aggregate(id))
    }
}

impl Drop for Aggregate {
    fn drop(&mut self) {
        // SAFETY: the device made above, ended once.
        unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
    }
}

/// A device's calls with its sound; none come once this is dropped.
struct Running {
    device: AudioObjectID,
    calls: AudioDeviceIOProcID,
}

impl Running {
    fn start(
        device: &Aggregate,
        on_sound: impl Fn(NonNull<AudioBufferList>) + 'static,
    ) -> Result<Running> {
        let block = RcBlock::new(
            move |_: NonNull<AudioTimeStamp>,
                  input: NonNull<AudioBufferList>,
                  _: NonNull<AudioTimeStamp>,
                  _: NonNull<AudioBufferList>,
                  _: NonNull<AudioTimeStamp>| on_sound(input),
        );
        let queue = dispatch2::DispatchQueue::new("remotesync.tap", None);
        let mut running = Running {
            device: device.0,
            calls: None,
        };
        // SAFETY: Core Audio copies the block and keeps the queue; what the
        // block holds may be used from any thread (locks and atomics).
        unsafe {
            done(
                AudioDeviceCreateIOProcIDWithBlock(
                    NonNull::from(&mut running.calls),
                    running.device,
                    Some(&queue),
                    RcBlock::as_ptr(&block),
                ),
                "reading the tap",
            )?;
            done(
                AudioDeviceStart(running.device, running.calls),
                "starting the tap",
            )?;
        }
        Ok(running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.calls.is_some() {
            // SAFETY: the calls registered above, ended once.
            unsafe {
                AudioDeviceStop(self.device, self.calls);
                AudioDeviceDestroyIOProcID(self.device, self.calls);
            }
        }
    }
}

/// Stereo samples at the output's rate to the session's, linearly.
struct Resampler {
    /// Input frames for each output frame.
    step: f64,
    /// Where the next output frame falls, in input frames after `last`.
    at: f64,
    last: [i16; 2],
}

impl Resampler {
    fn new(step: f64) -> Resampler {
        Resampler {
            step,
            at: 1.0,
            last: [0; 2],
        }
    }

    fn resample(&mut self, input: Vec<i16>) -> Vec<i16> {
        if (self.step - 1.0).abs() < 1e-6 {
            return input;
        }
        let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 2);
        let (frames, _) = input.as_chunks::<2>();
        for frame in frames {
            // The output frames between the last input frame and this one.
            while self.at <= 1.0 {
                for (a, b) in self.last.iter().zip(frame) {
                    let (a, b) = (f64::from(*a), f64::from(*b));
                    out.push((a + (b - a) * self.at).round() as i16);
                }
                self.at += self.step;
            }
            self.at -= 1.0;
            self.last = *frame;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen() -> Seen {
        Seen {
            needed: true,
            same: true,
            mutes: false,
            heard: false,
            elsewhere: Duration::ZERO,
            quiet: Duration::ZERO,
        }
    }

    #[test]
    fn a_tap_mutes_only_once_one_heard_a_sound() {
        assert_eq!(next(&seen()), Next::Keep, "silence so far");
        let heard = Seen {
            heard: true,
            elsewhere: DEAF_AFTER,
            ..seen()
        };
        assert_eq!(next(&heard), Next::Mute);
        let muting = Seen {
            mutes: true,
            ..heard
        };
        assert_eq!(next(&muting), Next::Keep);
    }

    #[test]
    fn a_tap_that_does_not_hear_what_plays_ends() {
        for mutes in [false, true] {
            let deaf = Seen {
                mutes,
                elsewhere: DEAF_AFTER,
                ..seen()
            };
            assert_eq!(next(&deaf), Next::Deaf);
        }
    }

    #[test]
    fn a_tap_goes_with_its_output() {
        let other = Seen {
            same: false,
            ..seen()
        };
        assert_eq!(next(&other), Next::Start);
        let stalled = Seen {
            quiet: STALLED_AFTER,
            ..seen()
        };
        assert_eq!(next(&stalled), Next::Start);
        let unneeded = Seen {
            needed: false,
            ..other
        };
        assert_eq!(next(&unneeded), Next::End);
    }

    #[test]
    fn other_rates_become_the_sessions() {
        for rate in [44_100u32, 96_000] {
            let mut r = Resampler::new(f64::from(rate) / f64::from(RATE));
            let mut out = Vec::new();
            // A second of a ramp, the channels opposite, in uneven parts.
            let ramp: Vec<i16> = (0..rate)
                .flat_map(|i| {
                    let v = (f64::from(i) / f64::from(rate) * 30_000.0) as i16;
                    [v, -v]
                })
                .collect();
            for part in ramp.chunks(2 * 441 + 2) {
                out.extend(r.resample(part.to_vec()));
            }
            let frames = out.len() / 2;
            assert!(frames.abs_diff(RATE as usize) <= 2, "{rate}: {frames}");
            for (i, f) in out.chunks(2).enumerate() {
                let due = i as f64 / f64::from(RATE) * 30_000.0;
                assert!((f64::from(f[0]) - due).abs() < 3.0, "{rate}: {i}");
                assert!((f[0] + f[1]).abs() <= 1, "the channels stay apart");
            }
        }
    }

    /// Needs a Mac, not the permission: taps start, are called, and end.
    #[test]
    #[ignore = "taps this Mac's sound for a moment"]
    fn a_tap_is_called() {
        let device = default_device().unwrap();
        let output = Output {
            uid: uid(device).unwrap(),
            rate: get(device, address(kAudioDevicePropertyNominalSampleRate)).unwrap(),
        };
        for mutes in [false, true] {
            let feed = Feed::for_test();
            let started = Instant::now();
            let tap = Tap::start(output.clone(), mutes, &feed).unwrap();
            std::thread::sleep(Duration::from_secs(1));
            let seen = tap.seen(Some(&output), &feed);
            println!(
                "mutes {mutes}: heard {}, last call {:?} ago",
                seen.heard, seen.quiet
            );
            assert!(seen.quiet < Duration::from_millis(500), "called");
            assert!(seen.same && seen.needed);
            drop(tap);
            println!("ended after {:?}", started.elapsed());
        }
    }
}
