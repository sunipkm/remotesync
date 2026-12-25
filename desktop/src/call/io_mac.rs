//! A call's microphone and speakers on macOS: one `AVAudioEngine` with
//! voice processing on its input (echo cancellation and noise
//! suppression, which needs the engine's own output to cancel), a tap on
//! the input for the microphone, and a source node pulling what to play.

use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_avf_audio::{
    AVAudioEngine, AVAudioFormat, AVAudioPCMBuffer, AVAudioSourceNode, AVAudioTime,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};

use super::{Captured, Pull};

const RATE: f64 = 48_000.0;

/// The input tap's block, and the source node's render block.
type Tap = dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>);
type Render = dyn Fn(NonNull<Bool>, NonNull<AudioTimeStamp>, u32, NonNull<AudioBufferList>) -> i32;

pub struct Io {
    engine: Retained<AVAudioEngine>,
    _source: Retained<AVAudioSourceNode>,
    _tap: RcBlock<Tap>,
    _render: RcBlock<Render>,
}

// SAFETY: the engine and its nodes may be used from any thread (AVAudioEngine
// is thread-safe for these calls); the blocks only touch their own state,
// behind locks.
unsafe impl Send for Io {}

impl Io {
    pub fn open(captured: Captured, pull: Pull) -> Result<Io> {
        let captured = Arc::new(Mutex::new((captured, Resampler::default())));
        let pull = Arc::new(Mutex::new((pull, Vec::<i16>::new())));
        // SAFETY: AVFAudio's documented calls, in order: voice processing
        // set before the engine starts, nodes attached and connected
        // before it starts, blocks kept alive by `Io`.
        unsafe {
            let engine = AVAudioEngine::new();
            let input = engine.inputNode();
            input
                .setVoiceProcessingEnabled_error(true)
                .map_err(|e| anyhow!("voice processing: {}", e.localizedDescription()))?;
            let in_format = input.outputFormatForBus(0);
            let in_rate = in_format.sampleRate();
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
                        let out = r.resample(samples, in_rate);
                        f(&out);
                    }
                },
            );
            input.installTapOnBus_bufferSize_format_block(
                0,
                (in_rate / 50.0) as u32,
                Some(&in_format),
                RcBlock::as_ptr(&tap),
            );
            let out_format = AVAudioFormat::initStandardFormatWithSampleRate_channels(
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
                &out_format,
                RcBlock::as_ptr(&render),
            );
            engine.attachNode(&source);
            engine.connect_to_format(&source, &engine.mainMixerNode(), Some(&out_format));
            engine
                .startAndReturnError()
                .map_err(|e| anyhow!("the microphone or speakers: {}", e.localizedDescription()))?;
            Ok(Io {
                engine,
                _source: source,
                _tap: tap,
                _render: render,
            })
        }
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        // Voice processing off as well: while it is on, macOS keeps the
        // devices in their call mode (Bluetooth headphones in their headset
        // profile, at a lower quality), even with the engine stopped.
        // SAFETY: the engine and its nodes, as above.
        unsafe {
            let input = self.engine.inputNode();
            input.removeTapOnBus(0);
            self.engine.stop();
            if let Err(e) = input.setVoiceProcessingEnabled_error(false) {
                log::info!("call: voice processing off: {}", e.localizedDescription());
            }
            if let Err(e) = self
                .engine
                .outputNode()
                .setVoiceProcessingEnabled_error(false)
            {
                log::info!("call: voice processing off: {}", e.localizedDescription());
            }
            self.engine.detachNode(&self._source);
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
