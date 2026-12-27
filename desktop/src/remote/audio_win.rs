//! The host's sound, on Windows: what the default output plays, through
//! WASAPI loopback capture (Windows converts it to 48 kHz 16-bit stereo),
//! sent uncompressed over direct connections and as AAC (Media
//! Foundation's encoder) through the relay; and the output muted while a
//! session takes it. Loopback capture is taken before the output's
//! volume, so the session still hears what the speakers no longer play.
//!
//! COM objects stay on the thread that made them: capture runs on its own.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
    WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFSTARTUP_NOSOCKET, MFShutdown,
    MFStartup, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::core::{HSTRING, PCWSTR};

use super::wire::AudioCodec;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;
/// Bytes a frame (16-bit stereo).
const FRAME: usize = 4;
/// Samples are sent 20 ms at a time.
const CHUNK: usize = RATE as usize / 50 * FRAME;

/// The codec this host sends for a viewer that plays `wanted`: AAC
/// through the relay, uncompressed otherwise (where the viewer plays it).
pub fn choose(wanted: &[AudioCodec], relayed: bool) -> Option<AudioCodec> {
    let first = if relayed {
        AudioCodec::Aac
    } else {
        AudioCodec::Pcm
    };
    let other = if relayed {
        AudioCodec::Pcm
    } else {
        AudioCodec::Aac
    };
    [first, other].into_iter().find(|c| wanted.contains(c))
}

/// A packet of sound: its time (µs) and bytes.
type Packet = (u64, Vec<u8>);

/// The default output's sound, encoded, on a thread of its own.
pub struct AudioCapture {
    packets: Mutex<Receiver<Result<Packet>>>,
    config: Vec<u8>,
    stop: Arc<AtomicBool>,
}

impl AudioCapture {
    pub fn start(codec: AudioCodec, kbps: u32) -> Result<AudioCapture> {
        if codec == AudioCodec::Opus {
            bail!("this computer sends AAC or uncompressed sound");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, packets) = mpsc::sync_channel(100);
        let (ready, started) = mpsc::channel::<Result<Vec<u8>>>();
        let halt = stop.clone();
        std::thread::Builder::new()
            .name("desktop-sound-capture".into())
            .spawn(move || {
                let opened = match codec {
                    AudioCodec::Aac => Aac::open(kbps).map(Some),
                    _ => Ok(None),
                };
                let mut aac = match opened {
                    Ok(aac) => {
                        let config = aac.as_ref().map(|a| a.config.clone()).unwrap_or_default();
                        let _ = ready.send(Ok(config));
                        aac
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                // (None: it starts once there is one.)
                let loopback = Loopback::open()
                    .inspect_err(|e| log::info!("desktop: no sound output to capture: {e:#}"))
                    .ok();
                if let Err(e) = run(loopback, aac.as_mut(), &tx, &halt) {
                    let _ = tx.send(Err(e));
                }
            })?;
        let config = started.recv().context("sound capture stopped")??;
        Ok(AudioCapture {
            packets: Mutex::new(packets),
            config,
            stop,
        })
    }

    /// The codec's configuration (AAC's AudioSpecificConfig; none for
    /// samples).
    pub fn config(&self) -> Vec<u8> {
        self.config.clone()
    }

    /// The next packet (its time, its bytes), waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Result<Option<Packet>> {
        let packets = self.packets.lock().unwrap_or_else(|e| e.into_inner());
        match packets.recv_timeout(wait) {
            Ok(p) => p.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("sound capture stopped"),
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Captures until stopped: samples in 20 ms packets, or AAC's. It follows
/// the default output as that changes, and waits while there is none.
fn run(
    mut loopback: Option<Loopback>,
    mut aac: Option<&mut Aac>,
    tx: &SyncSender<Result<Packet>>,
    stop: &AtomicBool,
) -> Result<()> {
    let mut pcm: Vec<u8> = Vec::new();
    // Frames handed on, for the packets' times.
    let mut frames: u64 = 0;
    let mut looked = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if let Some(l) = &loopback
            && let Err(e) = l.read(&mut pcm)
        {
            // Most likely its output was unplugged.
            log::info!("desktop: sound capture: {e:#}");
            loopback = None;
        }
        if looked.elapsed() >= LOOK_EVERY {
            looked = Instant::now();
            follow(&mut loopback);
        }
        while pcm.len() >= CHUNK {
            let chunk: Vec<u8> = pcm.drain(..CHUNK).collect();
            let micros = frames * 1_000_000 / u64::from(RATE);
            frames += (CHUNK / FRAME) as u64;
            let out = match aac.as_deref_mut() {
                Some(a) => a.encode(&chunk, micros)?,
                None => vec![(micros, chunk)],
            };
            for p in out {
                // A full queue drops the packet (the session is behind).
                if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(Ok(p)) {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// How often the default output is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Captures the default output if `loopback` is not of it (any more).
fn follow(loopback: &mut Option<Loopback>) {
    let now = current_output().ok();
    if now.as_deref() == loopback.as_ref().map(|l| l.output.as_str()) {
        return;
    }
    *loopback = None;
    if now.is_none() {
        return;
    }
    match Loopback::open() {
        Ok(l) => {
            log::info!("desktop: the sound is captured from another output now");
            *loopback = Some(l);
        }
        // (Tried again: Windows may still be changing outputs.)
        Err(e) => log::debug!("desktop: sound capture after a change: {e:#}"),
    }
}

/// COM on this thread (multithreaded); fine to ask again.
fn com() {
    // SAFETY: initializes COM for the calling thread; a thread already
    // initialized keeps its mode.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

fn devices() -> Result<IMMDeviceEnumerator> {
    com();
    // SAFETY: a COM call on an initialized thread.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("audio devices")
}

fn default_output() -> Result<IMMDevice> {
    // SAFETY: a COM call on an initialized thread.
    unsafe { devices()?.GetDefaultAudioEndpoint(eRender, eConsole) }.context("no sound output")
}

/// WASAPI loopback capture of the default output.
struct Loopback {
    /// The output's device ID.
    output: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl Loopback {
    fn open() -> Result<Loopback> {
        let output = default_output()?;
        let id = id_of(&output)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: u16::from(CHANNELS),
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * FRAME as u32,
            nBlockAlign: FRAME as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: COM calls on this thread; the format outlives Initialize.
        unsafe {
            let client: IAudioClient = output.Activate(CLSCTX_ALL, None)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    // 200 ms of buffer, in 100 ns.
                    2_000_000,
                    0,
                    &format,
                    None,
                )
                .context("loopback capture")?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Loopback {
                output: id,
                client,
                capture,
            })
        }
    }

    /// Appends what was captured since the last call.
    fn read(&self, pcm: &mut Vec<u8>) -> Result<()> {
        // SAFETY: each buffer is read within its frame count, between
        // GetBuffer and ReleaseBuffer.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let len = frames as usize * FRAME;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    pcm.resize(pcm.len() + len, 0);
                } else {
                    pcm.extend_from_slice(std::slice::from_raw_parts(data, len));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: stops what `open` started, on its thread.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Media Foundation's AAC encoder: 16-bit stereo in, raw AAC-LC access
/// units out.
struct Aac {
    transform: IMFTransform,
    /// The AudioSpecificConfig.
    config: Vec<u8>,
    provides: bool,
    out_size: u32,
}

impl Aac {
    fn open(kbps: u32) -> Result<Aac> {
        com();
        // SAFETY: Media Foundation on this thread (shut down in `Drop`);
        // every pointer is to a local.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
            let transform = aac_encoder()?.ActivateObject::<IMFTransform>()?;
            let audio = |subtype| -> Result<_> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(CHANNELS))?;
                Ok(t)
            };
            let input = audio(&MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, FRAME as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * FRAME as u32)?;
            transform.SetInputType(0, &input, 0)?;
            let output = audio(&MFAudioFormat_AAC)?;
            // Raw access units (no ADTS headers), at one of the encoder's
            // bitrates: 96, 128 or 192 kbit/s, in bytes.
            let bytes = match kbps {
                0..112 => 12_000,
                112..160 => 16_000,
                _ => 24_000,
            };
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            transform.SetOutputType(0, &output, 0)?;
            // The output type's user data: 12 bytes of HEAACWAVEINFO, then
            // the AudioSpecificConfig.
            let current = transform.GetOutputCurrentType(0)?;
            let size = current.GetBlobSize(&MF_MT_USER_DATA)?;
            let mut user = vec![0u8; size as usize];
            current.GetBlob(&MF_MT_USER_DATA, &mut user, None)?;
            let config = user.get(12..).unwrap_or_default().to_vec();
            if config.is_empty() {
                bail!("the AAC encoder gave no configuration");
            }
            let info = transform.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Aac {
                transform,
                config,
                provides: info.dwFlags & provides != 0,
                out_size: info.cbSize.max(8192),
            })
        }
    }

    /// Encodes `pcm`; the access units it completed, with their times.
    fn encode(&mut self, pcm: &[u8], micros: u64) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        // SAFETY: as in `open`; buffers are filled and read between Lock
        // and Unlock within their lengths, and the output buffer's sample
        // and events are taken out of their wrappers once.
        unsafe {
            let sample = MFCreateSample()?;
            let len = u32::try_from(pcm.len())?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), data, pcm.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(i64::try_from(micros * 10)?)?;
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
                        let time = s.GetSampleTime().unwrap_or(0);
                        let contiguous = s.ConvertToContiguousBuffer()?;
                        let mut data = std::ptr::null_mut();
                        let mut len = 0u32;
                        contiguous.Lock(&mut data, None, Some(&mut len))?;
                        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
                        contiguous.Unlock()?;
                        out.push((u64::try_from(time / 10).unwrap_or(0), bytes));
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(out)
    }
}

impl Drop for Aac {
    fn drop(&mut self) {
        // SAFETY: ends what `open` started, on its thread.
        let _ = unsafe { MFShutdown() };
    }
}

/// Media Foundation's AAC encoder (the first that takes 16-bit samples).
fn aac_encoder() -> Result<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_PCM,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Media Foundation allocates the list; each entry is taken
    // (released when dropped) and the list freed once.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            bail!("no AAC encoder");
        }
        let entries = std::slice::from_raw_parts_mut(list, count as usize);
        let first = entries.iter_mut().find_map(Option::take);
        // The rest are released with the list's entries.
        for e in entries.iter_mut() {
            drop(e.take());
        }
        CoTaskMemFree(Some(list.cast_const().cast()));
        first.context("no AAC encoder")
    }
}

/// Mutes the default output: its device ID if this muted it, None if it
/// was muted already.
pub fn mute_output() -> Result<Option<String>> {
    let output = default_output()?;
    let id = id_of(&output)?;
    // SAFETY: COM calls on an initialized thread.
    unsafe {
        let volume: IAudioEndpointVolume = output.Activate(CLSCTX_ALL, None)?;
        if volume.GetMute()?.as_bool() {
            return Ok(None);
        }
        volume.SetMute(true, std::ptr::null())?;
    }
    Ok(Some(id))
}

/// Unmutes the output with this device ID: an error while it is unplugged.
pub fn unmute_output(id: &str) -> Result<()> {
    let id = HSTRING::from(id);
    // SAFETY: COM calls on an initialized thread; `id` outlives them.
    unsafe {
        let device = devices()?.GetDevice(PCWSTR(id.as_ptr()))?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
        volume.SetMute(false, std::ptr::null())?;
    }
    Ok(())
}

/// The default output's device ID.
pub fn current_output() -> Result<String> {
    id_of(&default_output()?)
}

fn id_of(output: &IMMDevice) -> Result<String> {
    // SAFETY: a COM call on an initialized thread; the string is freed once
    // copied.
    unsafe {
        let raw = output.GetId()?;
        let id = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast_const().cast()));
        Ok(id?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a sound output: the capture opens it when there was none, and
    /// when it was another one's.
    #[test]
    #[ignore = "needs a sound output"]
    fn the_capture_follows_the_default_output() {
        let default = current_output().unwrap();
        let mut l = None;
        follow(&mut l);
        assert_eq!(l.as_ref().unwrap().output, default);
        l.as_mut().unwrap().output = "another".into();
        follow(&mut l);
        let l = l.unwrap();
        assert_eq!(l.output, default);
        l.read(&mut Vec::new()).unwrap();
    }

    #[test]
    fn aac_goes_through_the_relay_and_samples_go_direct() {
        let all = [AudioCodec::Opus, AudioCodec::Aac, AudioCodec::Pcm];
        assert_eq!(choose(&all, false), Some(AudioCodec::Pcm));
        assert_eq!(choose(&all, true), Some(AudioCodec::Aac));
        assert_eq!(
            choose(&[AudioCodec::Pcm], true),
            Some(AudioCodec::Pcm),
            "what the viewer plays"
        );
        assert_eq!(choose(&[AudioCodec::Opus], false), None);
    }
}
