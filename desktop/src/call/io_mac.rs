//! A call's microphone and speakers on macOS: one `AVAudioEngine`, with a
//! tap on its input for the microphone and a source node pulling what to
//! play. Where both are used, its input has voice processing (echo
//! cancellation and noise suppression, which needs the engine's own output
//! to cancel). The engine stops when the system's devices change: the
//! devices are then opened again.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_audio_toolbox::{
    AudioUnitSetProperty, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global,
};
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use objc2_avf_audio::{
    AVAudioEngine, AVAudioFormat, AVAudioIONode, AVAudioPCMBuffer, AVAudioSourceNode, AVAudioTime,
};
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyIsHidden,
    kAudioDevicePropertyStreams, kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::{CFRetained, CFString};

use super::super::devices::{Chosen, Device, Listed, Plan};
use super::{Captured, Open, Pull, Sound};

const RATE: f64 = 48_000.0;

/// The input tap's block, and the source node's render block.
type Tap = dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>);
type Render = dyn Fn(NonNull<Bool>, NonNull<AudioTimeStamp>, u32, NonNull<AudioBufferList>) -> i32;

pub struct System;

impl Sound for System {
    fn list(&self) -> Listed {
        let devices = devices();
        let side = |scope: u32, default: u32| {
            let of: Vec<Device> = devices
                .iter()
                .filter(|(id, _)| size(*id, address(kAudioDevicePropertyStreams, scope)) > 0)
                .map(|(_, d)| d.clone())
                .collect();
            let default = value::<AudioObjectID>(SYSTEM, global(default))
                .and_then(|id| text(id, kAudioDevicePropertyDeviceUID));
            (of, default)
        };
        let (mut microphones, default_microphone) = side(
            kAudioObjectPropertyScopeInput,
            kAudioHardwarePropertyDefaultInputDevice,
        );
        if !permitted() {
            microphones.clear();
        }
        let (speakers, default_speakers) = side(
            kAudioObjectPropertyScopeOutput,
            kAudioHardwarePropertyDefaultOutputDevice,
        );
        Listed {
            microphones,
            speakers,
            default_microphone,
            default_speakers,
        }
    }

    fn open(&self, plan: &Plan, captured: Captured, pull: Pull) -> Box<dyn Open> {
        let captured = Arc::new(Mutex::new((captured, Resampler::default())));
        let pull = Arc::new(Mutex::new((pull, Vec::<i16>::new())));
        let (m, s) = (plan.microphone.as_ref(), plan.speakers.as_ref());
        let open = |m: Option<&Chosen>, s: Option<&Chosen>| {
            if m.is_none() && s.is_none() {
                return None;
            }
            Io::open(m, s, &captured, &pull)
                .inspect_err(|e| {
                    log::warn!(
                        "call: {}: {e:#}",
                        match (m, s) {
                            (Some(_), Some(_)) => "the microphone and speakers",
                            (Some(_), None) => "the microphone",
                            _ => "the speakers",
                        }
                    );
                })
                .ok()
        };
        // Together; else each on its own (without echo cancellation).
        if let Some(both) = open(m, s) {
            return Box::new(Opened(vec![both]));
        }
        Box::new(Opened(if m.is_some() && s.is_some() {
            [open(None, s), open(m, None)]
                .into_iter()
                .flatten()
                .collect()
        } else {
            Vec::new()
        }))
    }
}

/// Whether macOS lets this app use the microphone, or has not asked the user
/// yet (it does when the microphone opens).
fn permitted() -> bool {
    // SAFETY: AVFoundation's constant, and a plain query.
    unsafe {
        AVMediaTypeAudio.is_some_and(|audio| {
            let status = AVCaptureDevice::authorizationStatusForMediaType(audio);
            status == AVAuthorizationStatus::Authorized
                || status == AVAuthorizationStatus::NotDetermined
        })
    }
}

const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn global(selector: u32) -> AudioObjectPropertyAddress {
    address(selector, kAudioObjectPropertyScopeGlobal)
}

/// The size in bytes of an audio object's property (0: it has none).
fn size(object: AudioObjectID, address: AudioObjectPropertyAddress) -> u32 {
    let mut size = 0u32;
    // SAFETY: the size goes to a local.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if status == 0 { size } else { 0 }
}

/// A property that is a number, an ID or a pointer.
fn value<T: Copy>(object: AudioObjectID, address: AudioObjectPropertyAddress) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = u32::try_from(size_of::<T>()).ok()?;
    // SAFETY: Core Audio writes at most `size` bytes into the value, which
    // is zeroed (valid for the integers and pointers asked for here).
    unsafe {
        let status = AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        );
        (status == 0).then(|| value.assume_init())
    }
}

fn text(object: AudioObjectID, selector: u32) -> Option<String> {
    let text = NonNull::new(value::<*mut CFString>(object, global(selector))?)?;
    // SAFETY: Core Audio gives this string to its caller (+1).
    Some(unsafe { CFRetained::from_raw(text) }.to_string())
}

/// Every sound device, but the ones the system makes for voice processing.
fn devices() -> Vec<(AudioObjectID, Device)> {
    let all = global(kAudioHardwarePropertyDevices);
    let mut size = size(SYSTEM, all);
    let mut ids = vec![0 as AudioObjectID; size as usize / size_of::<AudioObjectID>()];
    if ids.is_empty() {
        return Vec::new();
    }
    // SAFETY: at most `size` bytes, which `ids` holds.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM,
            NonNull::from(&all),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(ids.as_mut_slice()).cast(),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    // Fewer, if one went in between.
    ids.truncate(size as usize / size_of::<AudioObjectID>());
    ids.into_iter()
        .filter(|id| value::<u32>(*id, global(kAudioDevicePropertyIsHidden)).unwrap_or(0) == 0)
        .filter_map(|id| {
            let uid = text(id, kAudioDevicePropertyDeviceUID)?;
            let name = text(id, kAudioObjectPropertyName).unwrap_or_else(|| uid.clone());
            Some((id, Device { id: uid, name }))
        })
        .filter(|(_, d)| {
            !["VPAUAggregateAudioDevice", "CADefaultDeviceAggregate"]
                .iter()
                .any(|own| d.id.starts_with(own) || d.name.starts_with(own))
        })
        .collect()
}

/// Uses the device chosen for `node`'s side, `element` of its audio unit
/// (0: the output, 1: the input; voice processing has both in one). The
/// system's default is what it uses without this.
///
/// # Safety
/// The node's engine exists and is stopped.
unsafe fn choose(node: &AVAudioIONode, chosen: &Chosen, element: u32) -> Result<()> {
    if chosen.default {
        return Ok(());
    }
    let (id, _) = devices()
        .into_iter()
        .find(|(_, d)| d.id == chosen.id)
        .context("the device is gone")?;
    // SAFETY: the node's own unit, and a property of a device's ID, given
    // with its size.
    let status = unsafe {
        AudioUnitSetProperty(
            node.audioUnit(),
            kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Global,
            element,
            std::ptr::from_ref(&id).cast::<c_void>(),
            u32::try_from(size_of::<AudioObjectID>())?,
        )
    };
    if status != 0 {
        bail!("the device could not be chosen ({status})");
    }
    Ok(())
}

type Capturing = Arc<Mutex<(Captured, Resampler)>>;
type Playing = Arc<Mutex<(Pull, Vec<i16>)>>;

/// One engine for both sides, or one each.
struct Opened(Vec<Io>);

impl Open for Opened {
    fn microphone(&self) -> bool {
        self.0.iter().any(|io| io.tap.is_some() && io.runs())
    }
    fn speakers(&self) -> bool {
        self.0.iter().any(|io| io.source.is_some() && io.runs())
    }
}

struct Io {
    engine: Retained<AVAudioEngine>,
    source: Option<(Retained<AVAudioSourceNode>, RcBlock<Render>)>,
    tap: Option<RcBlock<Tap>>,
    voice: bool,
}

impl Io {
    fn open(
        microphone: Option<&Chosen>,
        speakers: Option<&Chosen>,
        captured: &Capturing,
        pull: &Playing,
    ) -> Result<Io> {
        // SAFETY: AVFAudio's documented calls, in order: voice processing
        // and devices set before the engine starts, nodes attached and
        // connected before it starts, blocks kept alive by `Io`. What was
        // set up is undone by its drop, also after an error.
        unsafe {
            let mut io = Io {
                engine: AVAudioEngine::new(),
                source: None,
                tap: None,
                voice: false,
            };
            // (Its input is not touched where only the speakers are wanted:
            // macOS would ask for the microphone.)
            if let Some(m) = microphone {
                let input = io.engine.inputNode();
                if let Some(s) = speakers {
                    input
                        .setVoiceProcessingEnabled_error(true)
                        .map_err(|e| anyhow!("voice processing: {}", e.localizedDescription()))?;
                    io.voice = true;
                    choose(&input, s, 0)?;
                    choose(&input, m, 1)?;
                } else {
                    choose(&input, m, 0)?;
                }
                io.tap = Some(tap(&input, captured.clone())?);
            } else if let Some(s) = speakers {
                choose(&io.engine.outputNode(), s, 0)?;
            }
            if speakers.is_some() {
                io.source = Some(source(&io.engine, pull.clone())?);
            }
            io.engine
                .startAndReturnError()
                .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            Ok(io)
        }
    }

    fn runs(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { self.engine.isRunning() }
    }
}

/// Gives the input's samples to `captured`.
///
/// # Safety
/// The input's engine is stopped, and the block returned outlives the tap.
unsafe fn tap(input: &AVAudioIONode, captured: Capturing) -> Result<RcBlock<Tap>> {
    // SAFETY: as the caller promises; each buffer is read within its length.
    unsafe {
        let format = input.outputFormatForBus(0);
        let rate = format.sampleRate();
        // (Installing a tap raises an exception for a device without any.)
        if rate <= 0.0 || format.channelCount() == 0 {
            bail!("the device has no input");
        }
        let tap = RcBlock::new(
            move |buffer: NonNull<AVAudioPCMBuffer>, _: NonNull<AVAudioTime>| {
                let buffer = buffer.as_ref();
                let frames = buffer.frameLength() as usize;
                let channels = buffer.floatChannelData();
                if channels.is_null() || frames == 0 {
                    return;
                }
                let first = (*channels).as_ptr();
                let samples = std::slice::from_raw_parts(first, frames);
                if let Ok(mut c) = captured.lock() {
                    let (f, r) = &mut *c;
                    let out = r.resample(samples, rate);
                    f(&out);
                }
            },
        );
        input.installTapOnBus_bufferSize_format_block(
            0,
            (rate / 50.0) as u32,
            Some(&format),
            RcBlock::as_ptr(&tap),
        );
        Ok(tap)
    }
}

/// Plays what `pull` gives.
///
/// # Safety
/// The engine is stopped, and what is returned is kept while it runs.
unsafe fn source(
    engine: &AVAudioEngine,
    pull: Playing,
) -> Result<(Retained<AVAudioSourceNode>, RcBlock<Render>)> {
    // SAFETY: as the caller promises; the render block writes the frames
    // asked for into the buffer given.
    unsafe {
        let format = AVAudioFormat::initStandardFormatWithSampleRate_channels(
            AVAudioFormat::alloc(),
            RATE,
            1,
        )
        .context("no 48 kHz mono format")?;
        let render = RcBlock::new(
            move |silent: NonNull<Bool>,
                  _: NonNull<AudioTimeStamp>,
                  frames: u32,
                  list: NonNull<AudioBufferList>|
                  -> i32 {
                let list = list.as_ptr();
                let Some(buffer) = (*list).mBuffers.first() else {
                    return 0;
                };
                let data = buffer.mData.cast::<f32>();
                if data.is_null() {
                    return 0;
                }
                let out = std::slice::from_raw_parts_mut(data, frames as usize);
                match pull.lock() {
                    Ok(mut p) => {
                        let (f, scratch) = &mut *p;
                        scratch.resize(frames as usize, 0);
                        f(scratch);
                        for (o, s) in out.iter_mut().zip(scratch.iter()) {
                            *o = f32::from(*s) / 32768.0;
                        }
                        *silent.as_ptr() = Bool::NO;
                    }
                    Err(_) => out.fill(0.0),
                }
                0
            },
        );
        let source = AVAudioSourceNode::initWithFormat_renderBlock(
            AVAudioSourceNode::alloc(),
            &format,
            RcBlock::as_ptr(&render),
        );
        engine.attachNode(&source);
        engine.connect_to_format(&source, &engine.mainMixerNode(), Some(&format));
        Ok((source, render))
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        // Voice processing off as well: while it is on, macOS keeps the
        // devices in their call mode (Bluetooth headphones in their headset
        // profile, at a lower quality), even with the engine stopped.
        // SAFETY: the engine and its nodes, as above.
        unsafe {
            if self.tap.is_some() {
                self.engine.inputNode().removeTapOnBus(0);
            }
            self.engine.stop();
            if self.voice {
                for off in [
                    self.engine
                        .inputNode()
                        .setVoiceProcessingEnabled_error(false),
                    self.engine
                        .outputNode()
                        .setVoiceProcessingEnabled_error(false),
                ] {
                    if let Err(e) = off {
                        log::info!("call: voice processing off: {}", e.localizedDescription());
                    }
                }
            }
            if let Some((source, _)) = &self.source {
                self.engine.detachNode(source);
            }
            self.engine.reset();
        }
    }
}

/// The microphone's samples to 48 kHz 16-bit (voice processing gives its
/// own rate), linearly: enough for voice.
#[derive(Default)]
struct Resampler {
    /// Where the next output sample falls, in input samples.
    at: f64,
    last: f32,
}

impl Resampler {
    fn resample(&mut self, input: &[f32], rate: f64) -> Vec<i16> {
        let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
        if (rate - RATE).abs() < 1.0 {
            return input.iter().map(|v| to_i16(*v)).collect();
        }
        let step = rate / RATE;
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize + 1);
        while self.at < input.len() as f64 {
            let i = self.at.floor() as usize;
            let frac = (self.at - self.at.floor()) as f32;
            let a = if i == 0 {
                self.last
            } else {
                input.get(i - 1).copied().unwrap_or(0.0)
            };
            let b = input.get(i).copied().unwrap_or(a);
            out.push(to_i16(a + (b - a) * frac));
            self.at += step;
        }
        self.at -= input.len() as f64;
        self.last = input.last().copied().unwrap_or(self.last);
        out
    }
}
