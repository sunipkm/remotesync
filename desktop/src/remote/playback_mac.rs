//! The viewer's sound, on macOS: the host's packets decoded by
//! AVAudioConverter (Opus, AAC, or 16-bit samples) and played by
//! AVAudioEngine.
//!
//! A reliable stream delivers every packet, late or not: playback starts
//! once a little is queued, and packets are dropped while too much is,
//! so the sound neither stutters at the start nor drifts behind the
//! picture.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCommonFormat, AVAudioCompressedBuffer, AVAudioConverter,
    AVAudioConverterInputStatus, AVAudioConverterOutputStatus, AVAudioEngine, AVAudioFormat,
    AVAudioPCMBuffer, AVAudioPacketCount, AVAudioPlayerNode,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, AudioStreamPacketDescription, kAudioFormatMPEG4AAC,
    kAudioFormatOpus,
};
use objc2_foundation::NSData;

use super::wire::AudioCodec;

/// Queued before playing starts (absorbs uneven arrival), in seconds.
const START_AFTER: f64 = 0.04;
/// Queued at most: packets beyond it are dropped, in seconds. Playback
/// takes sound at the rate it arrives, so a queue that filled once stays
/// full: kept short, the sound stays with the picture (a late burst costs
/// a short gap instead).
const QUEUE_AT_MOST: f64 = 0.1;

/// What this computer plays, preferred first.
pub fn codecs() -> Vec<AudioCodec> {
    vec![AudioCodec::Opus, AudioCodec::Aac, AudioCodec::Pcm]
}

pub struct Player {
    engine: Retained<AVAudioEngine>,
    node: Retained<AVAudioPlayerNode>,
    converter: Retained<AVAudioConverter>,
    input: Retained<AVAudioFormat>,
    output: Retained<AVAudioFormat>,
    codec: AudioCodec,
    rate: f64,
    channels: usize,
    /// Frames scheduled and not played yet.
    queued: Arc<AtomicI64>,
    playing: bool,
}

impl Player {
    pub fn new(codec: AudioCodec, rate: u32, channels: u8, config: &[u8]) -> Result<Player> {
        let rate_f = f64::from(rate);
        let input = match codec {
            AudioCodec::Pcm => unsafe {
                AVAudioFormat::initWithCommonFormat_sampleRate_channels_interleaved(
                    AVAudioFormat::alloc(),
                    AVAudioCommonFormat::PCMFormatInt16,
                    rate_f,
                    u32::from(channels),
                    true,
                )
            },
            AudioCodec::Opus | AudioCodec::Aac => {
                let (id, frames) = match codec {
                    AudioCodec::Opus => (kAudioFormatOpus, rate / 50),
                    _ => (kAudioFormatMPEG4AAC, 1024),
                };
                let asbd = AudioStreamBasicDescription {
                    mSampleRate: rate_f,
                    mFormatID: id,
                    mFormatFlags: 0,
                    mBytesPerPacket: 0,
                    mFramesPerPacket: frames,
                    mBytesPerFrame: 0,
                    mChannelsPerFrame: u32::from(channels),
                    mBitsPerChannel: 0,
                    mReserved: 0,
                };
                // SAFETY: a complete description of a compressed format.
                let format = unsafe {
                    AVAudioFormat::initWithStreamDescription(
                        AVAudioFormat::alloc(),
                        NonNull::from(&asbd),
                    )
                };
                if let Some(f) = &format
                    && !config.is_empty()
                {
                    // SAFETY: the codec's configuration, copied.
                    unsafe { f.setMagicCookie(Some(&NSData::with_bytes(config))) };
                }
                format
            }
        }
        .context("the remote computer's sound format is not supported on this device")?;
        // SAFETY: a standard format (32-bit float, deinterleaved).
        let output = unsafe {
            AVAudioFormat::initStandardFormatWithSampleRate_channels(
                AVAudioFormat::alloc(),
                rate_f,
                u32::from(channels),
            )
        }
        .context("no output format")?;
        // SAFETY: both formats valid; the converter is used on one thread.
        let converter = unsafe {
            AVAudioConverter::initFromFormat_toFormat(AVAudioConverter::alloc(), &input, &output)
        }
        .context("no decoder supports the remote computer's sound")?;
        // SAFETY: a new engine and player, connected before starting, all
        // on this (the main) thread.
        let (engine, node) = unsafe {
            let engine = AVAudioEngine::new();
            let node = AVAudioPlayerNode::new();
            engine.attachNode(&node);
            engine.connect_to_format(&node, &engine.mainMixerNode(), Some(&output));
            engine.startAndReturnError().map_err(|e| {
                anyhow!(
                    "the sound output did not start: {}",
                    e.localizedDescription()
                )
            })?;
            (engine, node)
        };
        Ok(Player {
            engine,
            node,
            converter,
            input,
            output,
            codec,
            rate: rate_f,
            channels: usize::from(channels.max(1)),
            queued: Arc::new(AtomicI64::new(0)),
            playing: false,
        })
    }

    /// Decodes and queues one packet.
    pub fn play(&mut self, data: &[u8]) {
        let queued = self.queued.load(Ordering::Relaxed) as f64 / self.rate;
        if queued > QUEUE_AT_MOST || data.is_empty() {
            return;
        }
        let decoded = match self.decode(data) {
            Ok(b) => b,
            Err(e) => {
                log::debug!("viewer: sound: {e:#}");
                return;
            }
        };
        // SAFETY: a buffer of the player's output format, on its thread.
        let frames = unsafe { decoded.frameLength() };
        if frames == 0 {
            return;
        }
        self.queued.fetch_add(i64::from(frames), Ordering::Relaxed);
        let queued = self.queued.clone();
        let done = RcBlock::new(move || {
            queued.fetch_sub(i64::from(frames), Ordering::Relaxed);
        });
        // SAFETY: as above; the block only counts.
        unsafe {
            self.node
                .scheduleBuffer_completionHandler(&decoded, RcBlock::as_ptr(&done));
            if !self.playing
                && self.queued.load(Ordering::Relaxed) as f64 / self.rate >= START_AFTER
            {
                self.node.play();
                self.playing = true;
            }
        }
    }

    fn decode(&self, data: &[u8]) -> Result<Retained<AVAudioPCMBuffer>> {
        // Up to 2048 frames out of one packet (AAC has 1024, Opus 960).
        let capacity: u32 = match self.codec {
            AudioCodec::Pcm => {
                let frame = 2 * self.channels;
                u32::try_from(data.len() / frame)?
            }
            _ => 2048,
        };
        // SAFETY: a new buffer of the output format.
        let out = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                &self.output,
                capacity,
            )
        }
        .context("no output buffer")?;
        let input: Retained<AVAudioBuffer> = match self.codec {
            AudioCodec::Pcm => {
                // SAFETY: a new buffer of the input format, filled with
                // `capacity` frames of interleaved 16-bit samples (its one
                // channel buffer holds them all).
                unsafe {
                    let b = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                        AVAudioPCMBuffer::alloc(),
                        &self.input,
                        capacity,
                    )
                    .context("no input buffer")?;
                    let channels = b.int16ChannelData();
                    if channels.is_null() {
                        bail!("no sample memory");
                    }
                    let first = channels.read();
                    let bytes = capacity as usize * 2 * self.channels;
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        first.as_ptr().cast::<u8>(),
                        bytes.min(data.len()),
                    );
                    b.setFrameLength(capacity);
                    Retained::into_super(b)
                }
            }
            AudioCodec::Opus | AudioCodec::Aac => {
                let len = u32::try_from(data.len())?;
                // SAFETY: a new buffer for one packet of `len` bytes, filled
                // and described before use.
                unsafe {
                    let b =
                        AVAudioCompressedBuffer::initWithFormat_packetCapacity_maximumPacketSize(
                            AVAudioCompressedBuffer::alloc(),
                            &self.input,
                            1,
                            data.len() as isize,
                        );
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        b.data().as_ptr().cast::<u8>(),
                        data.len(),
                    );
                    let desc = b.packetDescriptions();
                    if !desc.is_null() {
                        desc.write(AudioStreamPacketDescription {
                            mStartOffset: 0,
                            mVariableFramesInPacket: 0,
                            mDataByteSize: len,
                        });
                    }
                    b.setPacketCount(1 as AVAudioPacketCount);
                    b.setByteLength(len);
                    Retained::into_super(b)
                }
            }
        };
        // Hands the packet over once, then says there's nothing more now.
        let given = std::cell::Cell::new(false);
        let feed = RcBlock::new(
            move |_packets: AVAudioPacketCount, status: NonNull<AVAudioConverterInputStatus>| {
                if given.replace(true) {
                    // SAFETY: the converter's own status pointer.
                    unsafe { status.write(AVAudioConverterInputStatus::NoDataNow) };
                    std::ptr::null_mut()
                } else {
                    // SAFETY: as above.
                    unsafe { status.write(AVAudioConverterInputStatus::HaveData) };
                    Retained::as_ptr(&input).cast_mut()
                }
            },
        );
        let mut error = None;
        // SAFETY: an output buffer of the converter's output format; the
        // block returns the input buffer, alive meanwhile.
        let status = unsafe {
            self.converter.convertToBuffer_error_withInputFromBlock(
                &out,
                Some(&mut error),
                RcBlock::as_ptr(&feed),
            )
        };
        if status == AVAudioConverterOutputStatus::Error {
            bail!(
                "decoding: {}",
                error.map_or_else(String::new, |e| e.localizedDescription().to_string())
            );
        }
        Ok(out)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: stops what `new` started, on its thread.
        unsafe {
            self.node.stop();
            self.engine.stop();
        }
    }
}
