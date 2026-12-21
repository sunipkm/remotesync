//! The viewer's sound, on Windows: the host's packets decoded by Media
//! Foundation (Opus, AAC) and played by WASAPI, on a thread of its own.
//!
//! Playback starts once a little is queued, and packets are dropped while
//! too much is, so the sound neither stutters at the start nor drifts
//! behind the picture.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_Float, MFAudioFormat_Opus,
    MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_CATEGORY_AUDIO_DECODER,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};

use super::wire::AudioCodec;

/// Queued before playing starts, in milliseconds.
const START_AFTER: usize = 40;
/// Queued at most: packets beyond it are dropped, in milliseconds.
const QUEUE_AT_MOST: usize = 100;

/// What this computer plays, preferred first.
pub fn codecs() -> Vec<AudioCodec> {
    // On a thread of its own: its COM isn't the window's.
    let found = std::thread::spawn(|| {
        let _started = Started::new()?;
        let mut out = Vec::new();
        for codec in [AudioCodec::Opus, AudioCodec::Aac] {
            if find(codec).is_ok() {
                out.push(codec);
            }
        }
        anyhow::Ok(out)
    });
    let mut out = found.join().ok().and_then(Result::ok).unwrap_or_default();
    out.push(AudioCodec::Pcm);
    out
}

/// The host's sound, playing on its thread.
pub struct Player {
    packets: SyncSender<Vec<u8>>,
}

impl Player {
    pub fn new(codec: AudioCodec, rate: u32, channels: u8, config: &[u8]) -> Result<Player> {
        let (packets, from) = mpsc::sync_channel(16);
        let (ready, started) = mpsc::channel::<Result<()>>();
        let config = config.to_vec();
        std::thread::Builder::new()
            .name("viewer-sound".into())
            .spawn(move || {
                let opened = Started::new().and_then(|s| {
                    let sound = Sound::new(codec, rate, channels, &config)?;
                    Ok((sound, Output::open(rate, channels)?, s))
                });
                match opened {
                    // (In this order: Media Foundation ends last.)
                    Ok((mut sound, output, _started)) => {
                        let _ = ready.send(Ok(()));
                        if let Err(e) = play(&mut sound, &output, &from) {
                            log::warn!("viewer: sound: {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                    }
                }
            })?;
        started.recv().context("the sound's thread stopped")??;
        Ok(Player { packets })
    }

    /// Queues one packet (dropped if too much waits).
    pub fn play(&mut self, data: &[u8]) {
        let _ = self.packets.try_send(data.to_vec());
    }
}

/// Plays until the player is dropped.
fn play(sound: &mut Sound, output: &Output, packets: &Receiver<Vec<u8>>) -> Result<()> {
    let per_ms = output.rate / 1000 * output.channels;
    let mut queue: VecDeque<i16> = VecDeque::new();
    let mut playing = false;
    loop {
        match packets.recv_timeout(Duration::from_millis(5)) {
            Ok(p) => {
                let samples = match sound.decode(&p) {
                    Ok(s) => s,
                    Err(e) => {
                        log::debug!("viewer: sound: {e:#}");
                        continue;
                    }
                };
                let waiting = queue.len() + output.waiting()? * output.channels;
                if waiting <= QUEUE_AT_MOST * per_ms {
                    queue.extend(samples);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        output.fill(&mut queue)?;
        if !playing && queue.len() + output.waiting()? * output.channels >= START_AFTER * per_ms {
            output.start()?;
            playing = true;
        }
    }
}

/// COM and Media Foundation on this thread.
struct Started;

impl Started {
    fn new() -> Result<Started> {
        // SAFETY: COM for the calling thread, Media Foundation until `drop`.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
        }
        Ok(Started)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: ends what `new` started.
        let _ = unsafe { MFShutdown() };
    }
}

/// The default output, through WASAPI (Windows converts the rate).
struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    /// Its buffer, in frames.
    size: usize,
    rate: usize,
    channels: usize,
}

impl Output {
    fn open(rate: u32, channels: u8) -> Result<Output> {
        let block = u16::from(channels) * 2;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: u16::from(channels),
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: COM calls on this thread; the format outlives Initialize.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).context("audio devices")?;
            let output = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("no sound output")?;
            let client: IAudioClient = output.Activate(CLSCTX_ALL, None)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    // 100 ms of buffer, in 100 ns.
                    1_000_000,
                    0,
                    &format,
                    None,
                )
                .context("the sound output")?;
            Ok(Output {
                render: client.GetService()?,
                size: client.GetBufferSize()? as usize,
                client,
                rate: rate as usize,
                channels: usize::from(channels.max(1)),
            })
        }
    }

    fn start(&self) -> Result<()> {
        // SAFETY: this thread's client.
        unsafe { self.client.Start()? };
        Ok(())
    }

    /// Frames given and not played yet.
    fn waiting(&self) -> Result<usize> {
        // SAFETY: as above.
        Ok(unsafe { self.client.GetCurrentPadding()? } as usize)
    }

    /// Hands over what fits.
    fn fill(&self, queue: &mut VecDeque<i16>) -> Result<()> {
        let room = self.size.saturating_sub(self.waiting()?);
        let frames = room.min(queue.len() / self.channels);
        if frames == 0 {
            return Ok(());
        }
        let samples: Vec<i16> = queue.drain(..frames * self.channels).collect();
        let count = u32::try_from(frames)?;
        // SAFETY: the buffer given has room for `count` frames of 16-bit
        // samples, as many as are copied, before it is released.
        unsafe {
            let to = self.render.GetBuffer(count)?;
            std::ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), to, samples.len() * 2);
            self.render.ReleaseBuffer(count, 0)?;
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: stops what `start` started, on its thread.
        let _ = unsafe { self.client.Stop() };
    }
}

/// The host's packets as samples.
enum Sound {
    /// They are samples.
    Samples,
    Decoder(Decoder),
}

impl Sound {
    fn new(codec: AudioCodec, rate: u32, channels: u8, config: &[u8]) -> Result<Sound> {
        Ok(match codec {
            AudioCodec::Pcm => Sound::Samples,
            _ => Sound::Decoder(Decoder::new(codec, rate, channels, config)?),
        })
    }

    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        match self {
            Sound::Samples => Ok(samples(packet)),
            Sound::Decoder(d) => d.decode(packet),
        }
    }
}

fn samples(bytes: &[u8]) -> Vec<i16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|b| i16::from_le_bytes(*b)).collect()
}

/// One of Media Foundation's sound decoders.
struct Decoder {
    transform: IMFTransform,
    /// It gives 32-bit floats (else 16-bit integers).
    float: bool,
    provides: bool,
    out_size: u32,
}

impl Decoder {
    fn new(codec: AudioCodec, rate: u32, channels: u8, config: &[u8]) -> Result<Decoder> {
        // SAFETY: Media Foundation runs on this thread; every pointer is to
        // a local.
        unsafe {
            let transform = find(codec)?.ActivateObject::<IMFTransform>()?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            match codec {
                AudioCodec::Aac => {
                    input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                    // Raw access units; 12 bytes of HEAACWAVEINFO (all
                    // defaults), then the AudioSpecificConfig.
                    input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                    let user = [&[0u8; 12][..], config].concat();
                    input.SetBlob(&MF_MT_USER_DATA, &user)?;
                }
                _ => input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Opus)?,
            }
            transform.SetInputType(0, &input, 0)?;
            let mut d = Decoder {
                transform,
                float: false,
                provides: false,
                out_size: 0,
            };
            d.set_output(rate, channels)?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    /// Takes the first output of 16-bit integers or 32-bit floats at the
    /// host's rate.
    fn set_output(&mut self, rate: u32, channels: u8) -> Result<()> {
        // SAFETY: as in `new`.
        unsafe {
            for i in 0.. {
                let t: IMFMediaType = self
                    .transform
                    .GetOutputAvailableType(0, i)
                    .context("the decoder gives no samples this plays")?;
                let kind = t.GetGUID(&MF_MT_SUBTYPE)?;
                let bits = t.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
                let float = kind == MFAudioFormat_Float && bits == 32;
                if !(float || kind == MFAudioFormat_PCM && bits == 16)
                    || t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? != rate
                    || t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)? != u32::from(channels)
                {
                    continue;
                }
                self.transform.SetOutputType(0, &t, 0)?;
                self.float = float;
                break;
            }
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides = info.dwFlags & provides != 0;
            // An Opus packet has at most 120 ms: 5760 frames of floats.
            self.out_size = info.cbSize.max(5760 * 4 * u32::from(channels));
        }
        Ok(())
    }

    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        let mut out = Vec::new();
        // SAFETY: buffers are filled and read between Lock and Unlock within
        // their lengths, and the output buffer's sample and events are taken
        // out of their wrappers once.
        unsafe {
            let sample = MFCreateSample()?;
            let len = u32::try_from(packet.len())?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), to, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            sample.AddBuffer(&buffer)?;
            self.transform.ProcessInput(0, &sample, 0)?;
            loop {
                let given: Option<IMFSample> = if self.provides {
                    None
                } else {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                    Some(s)
                };
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(given),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let [b] = &mut buffers;
                let produced = ManuallyDrop::take(&mut b.pSample);
                drop(ManuallyDrop::take(&mut b.pEvents));
                match result {
                    Ok(()) => {
                        let Some(s) = produced else { continue };
                        let contiguous = s.ConvertToContiguousBuffer()?;
                        let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                        contiguous.Lock(&mut data, None, Some(&mut len))?;
                        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
                        contiguous.Unlock()?;
                        if self.float {
                            let (floats, _) = bytes.as_chunks::<4>();
                            out.extend(floats.iter().map(|b| {
                                (f32::from_le_bytes(*b).clamp(-1.0, 1.0) * 32767.0) as i16
                            }));
                        } else {
                            out.extend(samples(&bytes));
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        bail!("the sound's format changed")
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(out)
    }
}

/// Media Foundation's decoder for `codec` (the first it lists).
fn find(codec: AudioCodec) -> Result<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: match codec {
            AudioCodec::Opus => MFAudioFormat_Opus,
            AudioCodec::Aac => MFAudioFormat_AAC,
            AudioCodec::Pcm => bail!("samples need no decoder"),
        },
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Media Foundation allocates the list; each entry is taken
    // (released when dropped) and the list freed once.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            bail!("no {codec:?} decoder");
        }
        let entries = std::slice::from_raw_parts_mut(list, count as usize);
        let mut found: Vec<IMFActivate> = entries.iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        if found.is_empty() {
            bail!("no {codec:?} decoder");
        }
        Ok(found.swap_remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 440 Hz tone, 20 ms a packet, each after its length (2 bytes, big
    /// endian): GStreamer's `opusenc`, 48 kHz stereo.
    const TONE: &[u8] = include_bytes!("tone.opus-packets");

    #[test]
    #[ignore = "uses Windows' codecs"]
    fn opus_is_decoded() {
        println!("{:?}", codecs());
        let _started = Started::new().unwrap();
        let mut s = Sound::new(AudioCodec::Opus, 48_000, 2, &[]).unwrap();
        let (mut rest, mut packets, mut out) = (TONE, 0, Vec::new());
        while let Some((len, more)) = rest.split_first_chunk::<2>() {
            let (packet, more) = more.split_at(usize::from(u16::from_be_bytes(*len)));
            out.extend(s.decode(packet).unwrap());
            packets += 1;
            rest = more;
        }
        let peak = out.iter().map(|s| s.unsigned_abs()).max();
        println!("{packets} packets, {} samples, peak {peak:?}", out.len());
        assert!(out.len() >= (packets - 1) * 960 * 2);
        assert!(peak > Some(10_000), "the tone is there");
    }
}
