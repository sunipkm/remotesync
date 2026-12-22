//! A call's microphone and speakers on Windows: WASAPI on the default
//! communications devices, as communications audio, which lets Windows
//! apply its echo cancellation and other voice processing; 48 kHz mono
//! 16-bit samples, which Windows converts to and from the devices' formats.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AudioCategory_Communications, AudioClientProperties,
    EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient2, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture,
    eCommunications, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

use super::{Captured, Pull};

/// The microphone and speakers, served by a thread of their own.
pub struct Io {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Io {
    pub fn open(mut captured: Captured, mut pull: Pull) -> Result<Io> {
        let stop = Arc::new(AtomicBool::new(false));
        let (opened, report) = std::sync::mpsc::channel::<Result<()>>();
        let halt = stop.clone();
        let thread = std::thread::Builder::new()
            .name("call-sound".into())
            .spawn(move || {
                // SAFETY: COM for this thread, which every object below
                // stays on.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let devices = match open_devices() {
                    Ok(d) => {
                        let _ = opened.send(Ok(()));
                        d
                    }
                    Err(e) => {
                        let _ = opened.send(Err(e));
                        return;
                    }
                };
                let (mic, speakers) = devices;
                let mut out = Vec::new();
                while !halt.load(Ordering::Relaxed) {
                    if let Err(e) = mic.read(&mut captured) {
                        log::warn!("call: the microphone: {e:#}");
                        break;
                    }
                    if let Err(e) = speakers.write(&mut pull, &mut out) {
                        log::warn!("call: the speakers: {e:#}");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })?;
        report.recv().context("the sound thread stopped")??;
        Ok(Io {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 48 kHz mono 16-bit.
fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 96_000,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// A shared-mode client of the default communications device of `flow`,
/// as communications audio.
///
/// # Safety
/// COM is initialized on this thread.
unsafe fn client(flow: EDataFlow) -> Result<IAudioClient> {
    // SAFETY: as the caller promises; the format outlives Initialize.
    unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).context("audio devices")?;
        let device = devices
            .GetDefaultAudioEndpoint(flow, eCommunications)
            .context(if flow == eCapture {
                "no microphone"
            } else {
                "no speakers"
            })?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // Communications: Windows' voice processing, echo cancellation
        // among it, where the device has it.
        if let Ok(c2) = windows::core::Interface::cast::<IAudioClient2>(&client) {
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: AudioCategory_Communications,
                ..Default::default()
            };
            let _ = c2.SetClientProperties(&props);
        }
        let f = format();
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                // 60 ms of buffer, in 100 ns.
                600_000,
                0,
                &f,
                None,
            )
            .context(if flow == eCapture {
                "the microphone"
            } else {
                "the speakers"
            })?;
        Ok(client)
    }
}

struct Mic {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

struct Speakers {
    client: IAudioClient,
    render: IAudioRenderClient,
    size: u32,
}

fn open_devices() -> Result<(Mic, Speakers)> {
    // SAFETY: COM was initialized on this thread (the caller's).
    unsafe {
        let m = client(eCapture)?;
        let mic = Mic {
            capture: m.GetService()?,
            client: m,
        };
        let s = client(eRender)?;
        let speakers = Speakers {
            render: s.GetService()?,
            size: s.GetBufferSize()?,
            client: s,
        };
        mic.client.Start()?;
        speakers.client.Start()?;
        Ok((mic, speakers))
    }
}

impl Mic {
    /// What the microphone has captured, to `captured`.
    fn read(&self, captured: &mut Captured) -> Result<()> {
        // SAFETY: this thread's client; each buffer is read within its
        // length (`frames` 16-bit samples) before it is released.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if !data.is_null() && frames > 0 {
                    let samples = std::slice::from_raw_parts(data.cast::<i16>(), frames as usize);
                    captured(samples);
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Speakers {
    /// What fits, from `pull`.
    fn write(&self, pull: &mut Pull, out: &mut Vec<i16>) -> Result<()> {
        // SAFETY: this thread's client; the buffer given holds `room`
        // 16-bit samples, as many as are written, before it is released.
        unsafe {
            let waiting = self.client.GetCurrentPadding()?;
            let room = self.size.saturating_sub(waiting);
            // Keep about 40 ms queued: little delay, no gaps.
            let want = room.min(1920u32.saturating_sub(waiting.min(1920)));
            if want == 0 {
                return Ok(());
            }
            out.resize(want as usize, 0);
            pull(out);
            let to = self.render.GetBuffer(want)?;
            std::ptr::copy_nonoverlapping(out.as_ptr().cast::<u8>(), to, out.len() * 2);
            self.render.ReleaseBuffer(want, 0)?;
        }
        Ok(())
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        // SAFETY: stops what `open_devices` started, on its thread.
        let _ = unsafe { self.client.Stop() };
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        // SAFETY: as above.
        let _ = unsafe { self.client.Stop() };
    }
}
