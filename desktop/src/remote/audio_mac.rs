//! The host's sound, on macOS: what the Mac plays, through ScreenCaptureKit,
//! as Opus (AVAudioConverter) or uncompressed; and the default output muted
//! while a session takes it. ScreenCaptureKit takes the sound from the
//! programs, before the output's volume, so the session still hears it.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCommonFormat, AVAudioCompressedBuffer, AVAudioConverter,
    AVAudioConverterInputStatus, AVAudioConverterOutputStatus, AVAudioFormat, AVAudioPCMBuffer,
    AVAudioPacketCount,
};
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectSetPropertyData, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyMute,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{AudioBuffer, AudioStreamBasicDescription, kAudioFormatOpus};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTime};
use objc2_screen_capture_kit::{SCStreamConfiguration, SCStreamOutputType};

use super::stream_mac::{Stream, displays};
use super::wire::AudioCodec;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;
/// Samples (both channels) in a packet of 20 ms.
const PACKET: usize = RATE as usize / 50 * CHANNELS as usize;

/// The codec this host sends for a viewer that plays `wanted` (preferred
/// first): Opus or uncompressed, whatever the route.
pub fn choose(wanted: &[AudioCodec], _relayed: bool) -> Option<AudioCodec> {
    static OPUS: OnceLock<bool> = OnceLock::new();
    wanted.iter().copied().find(|c| match c {
        AudioCodec::Opus => *OPUS.get_or_init(|| Opus::new(128).is_ok()),
        AudioCodec::Pcm => true,
        AudioCodec::Aac => false,
    })
}

type Packet = (u64, Vec<u8>);

/// The Mac's sound, encoded.
pub struct AudioCapture {
    packets: Mutex<Receiver<Packet>>,
    stream: Stream,
}

impl AudioCapture {
    pub fn start(codec: AudioCodec, kbps: u32) -> Result<AudioCapture> {
        let mut packer = Packer {
            waiting: Vec::new(),
            packets: 0,
            opus: match codec {
                AudioCodec::Opus => Some(Opus::new(kbps)?),
                AudioCodec::Pcm => None,
                AudioCodec::Aac => bail!("this computer sends Opus or uncompressed sound"),
            },
        };
        let all = displays()?;
        // Any display: the sound is the whole Mac's.
        let display = all.first().context("no display")?;
        // SAFETY: a new configuration, set up before it's used.
        let configuration = unsafe {
            let c = SCStreamConfiguration::new();
            c.setCapturesAudio(true);
            c.setSampleRate(RATE as isize);
            c.setChannelCount(isize::from(CHANNELS));
            // A viewer in this same program isn't sent back.
            c.setExcludesCurrentProcessAudio(true);
            // As little of a picture as there can be: none is taken.
            c.setWidth(2);
            c.setHeight(2);
            c.setMinimumFrameInterval(CMTime::new(1, 1));
            c
        };
        let (tx, packets) = mpsc::sync_channel(100);
        let packer = Mutex::new(move |samples: Vec<i16>| packer.add(samples));
        let stream = Stream::start(
            display,
            &configuration,
            SCStreamOutputType::Audio,
            move |sample| {
                let packed = samples(sample).and_then(|s| {
                    let mut add = packer.lock().unwrap_or_else(|e| e.into_inner());
                    add(s)
                });
                match packed {
                    // A full queue drops them (the session is behind).
                    Ok(packed) => packed.into_iter().for_each(|p| {
                        let _ = tx.try_send(p);
                    }),
                    Err(e) => log::debug!("desktop: sound: {e:#}"),
                }
            },
        )?;
        Ok(AudioCapture {
            packets: Mutex::new(packets),
            stream,
        })
    }

    /// The codec's configuration: none for Opus and samples.
    pub fn config(&self) -> Vec<u8> {
        Vec::new()
    }

    /// The next packet (its time, its bytes), waiting at most `wait`; an
    /// error once capture stopped.
    pub fn next(&self, wait: Duration) -> Result<Option<Packet>> {
        if let Some(why) = self.stream.stopped() {
            bail!("sound capture: {why}");
        }
        let packets = self.packets.lock().unwrap_or_else(|e| e.into_inner());
        match packets.recv_timeout(wait) {
            Ok(p) => Ok(Some(p)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("sound capture stopped"),
        }
    }
}

/// Samples into packets of 20 ms.
struct Packer {
    waiting: Vec<i16>,
    packets: u64,
    opus: Option<Opus>,
}

impl Packer {
    fn add(&mut self, samples: Vec<i16>) -> Result<Vec<Packet>> {
        self.waiting.extend(samples);
        let mut out = Vec::new();
        while self.waiting.len() >= PACKET {
            let packet: Vec<i16> = self.waiting.drain(..PACKET).collect();
            let micros = self.packets * 20_000;
            self.packets += 1;
            let bytes = match &self.opus {
                Some(o) => o.encode(&packet)?,
                None => packet.iter().flat_map(|s| s.to_le_bytes()).collect(),
            };
            // (An encoder may keep the first packet to itself.)
            if !bytes.is_empty() {
                out.push((micros, bytes));
            }
        }
        Ok(out)
    }
}

/// Room for the sound's two channels, laid out as an `AudioBufferList`.
#[repr(C)]
struct Buffers {
    count: u32,
    buffers: [AudioBuffer; 2],
}

/// A sample's sound, as interleaved 16-bit samples. ScreenCaptureKit gives
/// 32-bit floats, each channel in a buffer of its own.
fn samples(sample: &CMSampleBuffer) -> Result<Vec<i16>> {
    let empty = AudioBuffer {
        mNumberChannels: 0,
        mDataByteSize: 0,
        mData: std::ptr::null_mut(),
    };
    let mut list = Buffers {
        count: 0,
        buffers: [empty, empty],
    };
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: `list` has the layout and the size given; the block that owns
    // the sound is kept (+1) while it's read.
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            (&raw mut list).cast(),
            size_of::<Buffers>(),
            None,
            None,
            0,
            &mut block,
        )
    };
    // SAFETY: as above.
    let _block = NonNull::new(block).map(|b| unsafe { CFRetained::from_raw(b) });
    if status != 0 {
        bail!("a sample's sound could not be read ({status})");
    }
    let floats = |b: &AudioBuffer| -> &[f32] {
        if b.mData.is_null() {
            return &[];
        }
        // SAFETY: the buffer's bytes, which the block above keeps; Core
        // Audio aligns samples.
        unsafe { std::slice::from_raw_parts(b.mData.cast(), b.mDataByteSize as usize / 4) }
    };
    let to = |v: &f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
    let [first, second] = &list.buffers;
    Ok(match (list.count, first.mNumberChannels) {
        (2, _) => floats(first)
            .iter()
            .zip(floats(second))
            .flat_map(|(l, r)| [to(l), to(r)])
            .collect(),
        (1, 2) => floats(first).iter().map(to).collect(),
        (1, 1) => floats(first).iter().flat_map(|m| [to(m); 2]).collect(),
        (n, c) => bail!("sound in {n} buffers of {c} channels"),
    })
}

/// The system's Opus encoder: 20 ms a packet.
struct Opus {
    converter: Retained<AVAudioConverter>,
    input: Retained<AVAudioFormat>,
    output: Retained<AVAudioFormat>,
}

// SAFETY: used by one thread at a time (behind a lock); these objects are
// not tied to the thread that made them.
unsafe impl Send for Opus {}

impl Opus {
    fn new(kbps: u32) -> Result<Opus> {
        let description = AudioStreamBasicDescription {
            mSampleRate: f64::from(RATE),
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: RATE / 50,
            mBytesPerFrame: 0,
            mChannelsPerFrame: u32::from(CHANNELS),
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        // SAFETY: complete descriptions of both formats.
        unsafe {
            let input = AVAudioFormat::initWithCommonFormat_sampleRate_channels_interleaved(
                AVAudioFormat::alloc(),
                AVAudioCommonFormat::PCMFormatInt16,
                f64::from(RATE),
                u32::from(CHANNELS),
                true,
            )
            .context("no format for samples")?;
            let output = AVAudioFormat::initWithStreamDescription(
                AVAudioFormat::alloc(),
                NonNull::from(&description),
            )
            .context("no format for Opus")?;
            let converter = AVAudioConverter::initFromFormat_toFormat(
                AVAudioConverter::alloc(),
                &input,
                &output,
            )
            .context("no Opus encoder")?;
            converter.setBitRate(kbps as isize * 1000);
            Ok(Opus {
                converter,
                input,
                output,
            })
        }
    }

    /// One packet of samples ([`PACKET`]) as Opus; empty while the encoder
    /// fills up.
    fn encode(&self, samples: &[i16]) -> Result<Vec<u8>> {
        let frames = u32::try_from(samples.len() / usize::from(CHANNELS))?;
        // SAFETY: new buffers of the converter's formats; the samples are
        // copied within the input's capacity, and the output is read within
        // the length the converter gave it.
        unsafe {
            let from = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                &self.input,
                frames,
            )
            .context("no input buffer")?;
            let memory = from.int16ChannelData();
            if memory.is_null() {
                bail!("no sample memory");
            }
            // Interleaved: one buffer holds both channels.
            std::ptr::copy_nonoverlapping(samples.as_ptr(), memory.read().as_ptr(), samples.len());
            from.setFrameLength(frames);
            let input: Retained<AVAudioBuffer> = Retained::into_super(from);
            let to = AVAudioCompressedBuffer::initWithFormat_packetCapacity_maximumPacketSize(
                AVAudioCompressedBuffer::alloc(),
                &self.output,
                1,
                self.converter.maximumOutputPacketSize().max(1500),
            );
            // Hands the samples over once, then says there's nothing more.
            let given = std::cell::Cell::new(false);
            let feed = RcBlock::new(
                move |_: AVAudioPacketCount, status: NonNull<AVAudioConverterInputStatus>| {
                    if given.replace(true) {
                        status.write(AVAudioConverterInputStatus::NoDataNow);
                        std::ptr::null_mut()
                    } else {
                        status.write(AVAudioConverterInputStatus::HaveData);
                        Retained::as_ptr(&input).cast_mut()
                    }
                },
            );
            let mut error = None;
            let status = self.converter.convertToBuffer_error_withInputFromBlock(
                &to,
                Some(&mut error),
                RcBlock::as_ptr(&feed),
            );
            if status == AVAudioConverterOutputStatus::Error {
                bail!(
                    "encoding: {}",
                    error.map_or_else(String::new, |e| e.localizedDescription().to_string())
                );
            }
            if to.packetCount() == 0 {
                return Ok(Vec::new());
            }
            let data: NonNull<c_void> = to.data();
            Ok(
                std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), to.byteLength() as usize)
                    .to_vec(),
            )
        }
    }
}

/// Sessions taking sound now, and the output this Mac muted for them (its
/// UID).
static MUTED: Mutex<(usize, Option<String>)> = Mutex::new((0, None));

/// The file that records a mute made here, undone by the next start if
/// RemoteSync stops first ([`restore_after_crash`]).
fn marker(home: &Path) -> PathBuf {
    home.join("remote-desktop-muted")
}

/// Mutes the default output for a session; dropping the guard unmutes it
/// once no session takes sound. An output muted already stays as it was.
pub struct MuteGuard {
    home: PathBuf,
}

pub fn mute(home: &Path) -> MuteGuard {
    let mut m = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    m.0 += 1;
    if m.0 == 1 {
        m.1 = mute_default_output()
            .map_err(|e| log::info!("desktop: the speakers stay on: {e:#}"))
            .ok()
            .flatten();
        if let Some(uid) = &m.1 {
            let _ = std::fs::write(marker(home), uid);
        }
    }
    MuteGuard {
        home: home.to_path_buf(),
    }
}

impl Drop for MuteGuard {
    fn drop(&mut self) {
        let mut m = MUTED.lock().unwrap_or_else(|e| e.into_inner());
        m.0 = m.0.saturating_sub(1);
        if m.0 == 0
            && let Some(uid) = m.1.take()
        {
            unmute(&uid);
            let _ = std::fs::remove_file(marker(&self.home));
        }
    }
}

/// Unmutes what a RemoteSync that stopped mid-session left muted.
pub fn restore_after_crash(home: &Path) {
    if let Ok(uid) = std::fs::read_to_string(marker(home)) {
        log::info!("desktop: unmuting the speakers a session left muted");
        unmute(&uid);
        let _ = std::fs::remove_file(marker(home));
    }
}

/// Mutes the default output: its UID if this muted it, None if it was
/// muted already.
fn mute_default_output() -> Result<Option<String>> {
    let device: AudioObjectID = get(
        kAudioObjectSystemObject as AudioObjectID,
        address(kAudioHardwarePropertyDefaultOutputDevice),
        None,
    )
    .context("no sound output")?;
    let muted: u32 = get(device, mute_address(), None).context("it cannot be muted")?;
    if muted != 0 {
        return Ok(None);
    }
    let uid: *mut CFString = get(device, address(kAudioDevicePropertyDeviceUID), None)?;
    let uid = NonNull::new(uid).context("an output without a name")?;
    // SAFETY: Core Audio gives this string to its caller (+1).
    let uid = unsafe { CFRetained::from_raw(uid) }.to_string();
    set_mute(device, true)?;
    Ok(Some(uid))
}

fn unmute(uid: &str) {
    let name = CFString::from_str(uid);
    let name: *const CFString = &*name;
    let device = get::<AudioObjectID>(
        kAudioObjectSystemObject as AudioObjectID,
        address(kAudioHardwarePropertyTranslateUIDToDevice),
        Some(name),
    );
    if let Err(e) = device.and_then(|d| set_mute(d, false)) {
        log::warn!("desktop: unmuting the speakers: {e:#}");
    }
}

fn address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn mute_address() -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mScope: kAudioObjectPropertyScopeOutput,
        ..address(kAudioDevicePropertyMute)
    }
}

/// A plain value (a number, an ID or a pointer) of an audio object's;
/// `named`: the name some properties look up.
fn get<T: Copy>(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    named: Option<*const CFString>,
) -> Result<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = u32::try_from(size_of::<T>())?;
    let (name_size, name) = match &named {
        Some(n) => (
            u32::try_from(size_of::<*const CFString>())?,
            std::ptr::from_ref(n).cast::<c_void>(),
        ),
        None => (0, std::ptr::null()),
    };
    // SAFETY: Core Audio writes at most `size` bytes into the value, which
    // is zeroed (valid for the integers and pointers asked for here).
    unsafe {
        let status = AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            name_size,
            name,
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        );
        if status != 0 {
            bail!("Core Audio: error {status}");
        }
        Ok(value.assume_init())
    }
}

fn set_mute(device: AudioObjectID, mute: bool) -> Result<()> {
    let address = mute_address();
    let mut value = u32::from(mute);
    // SAFETY: the property is a u32, given with its size.
    let status = unsafe {
        AudioObjectSetPropertyData(
            device,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            4,
            NonNull::from(&mut value).cast(),
        )
    };
    if status != 0 {
        bail!("Core Audio: error {status}");
    }
    Ok(())
}
