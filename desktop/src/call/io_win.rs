//! A call's microphone and speakers on Windows: WASAPI, as communications
//! audio, which lets Windows apply its echo cancellation and other voice
//! processing; 48 kHz mono 16-bit samples, which Windows converts to and
//! from the devices' formats. The defaults are those for communications.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AudioCategory_Communications, AudioClientProperties,
    DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient2,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
    WAVEFORMATEX, eCapture, eCommunications, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::core::HSTRING;

use super::super::devices::{Device, Listed, Plan};
use super::{Captured, Open, Pull, Sound};

pub struct System;

impl Sound for System {
    fn list(&self) -> Listed {
        // SAFETY: COM for this thread, which the objects stay on.
        let listed = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            list()
        };
        listed.unwrap_or_else(|e| {
            log::info!("call: the sound devices: {e:#}");
            Listed::default()
        })
    }

    fn open(&self, plan: &Plan, captured: Captured, pull: Pull) -> Box<dyn Open> {
        Box::new(Io::open(plan, captured, pull))
    }
}

/// # Safety
/// COM is initialized on this thread.
unsafe fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: as the caller promises.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("audio devices")
}

/// # Safety
/// COM is initialized on this thread.
unsafe fn list() -> Result<Listed> {
    // SAFETY: as the caller promises; each ID is freed once copied.
    unsafe {
        let all = enumerator()?;
        let id = |d: &IMMDevice| -> Option<String> {
            let id = d.GetId().ok()?;
            let text = id.to_string().ok();
            CoTaskMemFree(Some(id.0 as *const _));
            text
        };
        let side = |flow: EDataFlow| -> Result<(Vec<Device>, Option<String>)> {
            let found = all.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut devices = Vec::new();
            for i in 0..found.GetCount()? {
                let Ok(d) = found.Item(i) else { continue };
                let Some(id) = id(&d) else { continue };
                let name = d
                    .OpenPropertyStore(STGM_READ)
                    .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| id.clone());
                devices.push(Device { id, name });
            }
            // An error where there is none.
            let default = all
                .GetDefaultAudioEndpoint(flow, eCommunications)
                .ok()
                .and_then(|d| id(&d));
            Ok((devices, default))
        };
        let (microphones, default_microphone) = side(eCapture)?;
        let (speakers, default_speakers) = side(eRender)?;
        Ok(Listed {
            microphones,
            speakers,
            default_microphone,
            default_speakers,
        })
    }
}

/// The microphone and speakers, served by a thread of their own.
struct Io {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Whether each works.
    works: Arc<(AtomicBool, AtomicBool)>,
}

impl Io {
    fn open(plan: &Plan, mut captured: Captured, mut pull: Pull) -> Io {
        let stop = Arc::new(AtomicBool::new(false));
        let works = Arc::new((AtomicBool::new(false), AtomicBool::new(false)));
        let (opened, report) = std::sync::mpsc::channel::<()>();
        let (halt, working, plan) = (stop.clone(), works.clone(), plan.clone());
        let thread = std::thread::Builder::new()
            .name("call-sound".into())
            .spawn(move || {
                // SAFETY: COM for this thread, which every object below
                // stays on.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                fn say<T>(what: &str, r: Result<T>) -> Option<T> {
                    r.inspect_err(|e| log::warn!("call: {what}: {e:#}")).ok()
                }
                let mut mic = plan
                    .microphone
                    .and_then(|c| say("the microphone", Mic::open(&c.id)));
                let mut speakers = plan
                    .speakers
                    .and_then(|c| say("the speakers", Speakers::open(&c.id)));
                working.0.store(mic.is_some(), Ordering::Relaxed);
                working.1.store(speakers.is_some(), Ordering::Relaxed);
                let _ = opened.send(());
                let mut out = Vec::new();
                // One that fails (unplugged, say) leaves the other working.
                while !halt.load(Ordering::Relaxed) && (mic.is_some() || speakers.is_some()) {
                    if let Some(m) = &mic
                        && say("the microphone", m.read(&mut captured)).is_none()
                    {
                        mic = None;
                        working.0.store(false, Ordering::Relaxed);
                    }
                    if let Some(s) = &speakers
                        && say("the speakers", s.write(&mut pull, &mut out)).is_none()
                    {
                        speakers = None;
                        working.1.store(false, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .inspect_err(|e| log::warn!("call: the sound's thread: {e}"))
            .ok();
        let _ = report.recv();
        Io {
            stop,
            thread,
            works,
        }
    }
}

impl Open for Io {
    fn microphone(&self) -> bool {
        self.works.0.load(Ordering::Relaxed)
    }
    fn speakers(&self) -> bool {
        self.works.1.load(Ordering::Relaxed)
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

/// A shared-mode client of the device `id`, as communications audio.
///
/// # Safety
/// COM is initialized on this thread.
unsafe fn client(id: &str) -> Result<IAudioClient> {
    // SAFETY: as the caller promises; the format outlives Initialize.
    unsafe {
        let device = enumerator()?.GetDevice(&HSTRING::from(id))?;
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
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            // 60 ms of buffer, in 100 ns.
            600_000,
            0,
            &f,
            None,
        )?;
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

impl Mic {
    fn open(id: &str) -> Result<Mic> {
        // SAFETY: COM was initialized on this thread (the caller's).
        unsafe {
            let client = client(id)?;
            let mic = Mic {
                capture: client.GetService()?,
                client,
            };
            mic.client.Start()?;
            Ok(mic)
        }
    }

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
    fn open(id: &str) -> Result<Speakers> {
        // SAFETY: COM was initialized on this thread (the caller's).
        unsafe {
            let client = client(id)?;
            let speakers = Speakers {
                render: client.GetService()?,
                size: client.GetBufferSize()?,
                client,
            };
            speakers.client.Start()?;
            Ok(speakers)
        }
    }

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
        // SAFETY: stops what `open` started, on its thread.
        let _ = unsafe { self.client.Stop() };
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        // SAFETY: as above.
        let _ = unsafe { self.client.Stop() };
    }
}
