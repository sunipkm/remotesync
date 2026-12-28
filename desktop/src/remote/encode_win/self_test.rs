//! `remotesync encoder-test`: each encoder and adapter tried.

use std::time::Duration;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
};
use windows::Win32::Media::MediaFoundation::{
    MFT_ENUM_ADAPTER_LUID, MFT_TRANSFORM_CLSID_Attribute,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use super::Encoder;
use super::choice::{encoders, friendly_name};

/// An encoder's class and named adapter, for the encoder test's listing.
fn identity(activate: &IMFActivate) -> String {
    // SAFETY: attributes of the encoder's activation object.
    let (luid, class) = unsafe {
        (
            activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).unwrap_or(0),
            activate
                .GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
                .map(|g| format!("{g:?}"))
                .unwrap_or_default(),
        )
    };
    format!("{luid:016x} {class}")
}

/// `remotesync encoder-test`: each kind of encoder (hardware, software) on
/// five seconds of moving pictures, and what came out. With `rates`
/// (`--bitrate`), also the bitrate at each frame rate, of the one that
/// sessions use.
pub fn self_test(rates: bool) -> String {
    // SAFETY: COM for this thread, for the encoders' listing.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut report = String::new();
    let hardware = encoders(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)
        .map(|l| l.len())
        .unwrap_or(0);
    report.push_str(&format!("{hardware} hardware H.264 encoder(s):\n"));
    if let Ok(list) = encoders(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER) {
        for (i, a) in list.iter().enumerate() {
            // The encoder itself may say its adapter, where its activation
            // object doesn't.
            // SAFETY: an encoder made for reading its attributes, then let go.
            let own = unsafe {
                a.ActivateObject::<IMFTransform>()
                    .and_then(|t| t.GetAttributes())
                    .and_then(|at| at.GetUINT64(&MFT_ENUM_ADAPTER_LUID))
                    .map(|l| format!("{l:016x}"))
                    .unwrap_or_else(|e| format!("none ({e})"))
            };
            // SAFETY: as above.
            let _ = unsafe { a.ShutdownObject() };
            report.push_str(&format!(
                "  #{i} {}: {}, its own adapter {own}\n",
                friendly_name(a).unwrap_or_default(),
                identity(a)
            ));
        }
    }
    // SAFETY: DXGI enumeration; descriptions copied out.
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for i in 0.. {
                let Ok(a) = factory.EnumAdapters1(i) else {
                    break;
                };
                if let Ok(d) = a.GetDesc1() {
                    let l = d.AdapterLuid;
                    let len = d.Description.iter().position(|&c| c == 0).unwrap_or(0);
                    report.push_str(&format!(
                        "  adapter {i}: {:016x} {}\n",
                        (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart),
                        String::from_utf16_lossy(d.Description.get(..len).unwrap_or_default())
                    ));
                }
            }
        }
    }
    let mut trials: Vec<(String, Vec<(&str, String)>)> = Vec::new();
    // Each encoder with a device on each adapter but Microsoft's software
    // one (the last).
    let adapters = adapter_count().saturating_sub(1);
    for i in 0..hardware {
        for j in 0..adapters {
            trials.push((
                format!("encoder #{i} on adapter {j}"),
                vec![
                    ("REMOTESYNC_ENCODER", "hardware".into()),
                    ("REMOTESYNC_ENCODER_INDEX", i.to_string()),
                    ("REMOTESYNC_ENCODER_ADAPTER", j.to_string()),
                ],
            ));
        }
    }
    trials.push((
        "software".into(),
        vec![("REMOTESYNC_ENCODER", "software".into())],
    ));
    // As a session picks (the silent ones recorded above left out).
    trials.push(("automatic".into(), Vec::new()));
    for (label, vars) in trials {
        for (k, v) in &vars {
            // SAFETY: set before the encoder's thread starts, read there.
            unsafe { std::env::set_var(k, v) };
        }
        report.push_str(&format!("{label}: {}\n", trial()));
        for (k, _) in &vars {
            // SAFETY: as above.
            unsafe { std::env::remove_var(k) };
        }
    }
    if rates {
        report.push_str(&bitrates());
    }
    report
}

/// What the encoder that sessions use gives at 5 Mbit/s, at each frame rate.
fn bitrates() -> String {
    const KBPS: u32 = 5_000;
    let size = (1280, 720);
    let mut report = String::new();
    for fps in [30, 60, 120] {
        report.push_str(&match Encoder::start(size, size, fps, KBPS) {
            Ok(enc) => {
                let (kbps, came) = crate::remote::measure::bitrate(&enc, size, fps);
                format!(
                    "{KBPS} kbit/s at {fps} frames a second: {} gave {kbps} kbit/s ({came} frames a second)\n",
                    enc.name
                )
            }
            Err(e) => format!("{fps} frames a second: did not start: {e:#}\n"),
        });
    }
    report
}

/// How many adapters DXGI lists.
fn adapter_count() -> usize {
    // SAFETY: DXGI enumeration; nothing kept.
    unsafe {
        CreateDXGIFactory1::<IDXGIFactory1>()
            .map(|f| (0..).take_while(|&i| f.EnumAdapters1(i).is_ok()).count())
            .unwrap_or(0)
    }
}

/// Four seconds of moving pictures through the encoder the environment
/// picks: what came out.
fn trial() -> String {
    let enc = match Encoder::start((640, 360), (640, 360), 30, 2000) {
        Ok(e) => e,
        Err(e) => return format!("did not start: {e:#}"),
    };
    let (mut frames, mut keys, mut first) = (0, 0, String::new());
    let mut failed = None;
    for i in 0..120u32 {
        let shade = (i * 3) as u8;
        let _ = enc.push(vec![shade; 640 * 360 * 4]);
        std::thread::sleep(Duration::from_millis(33));
        loop {
            match enc.next(Duration::ZERO) {
                Ok(Some(f)) => {
                    if frames == 0 {
                        let units: Vec<u8> = crate::remote::nal_types(&f.data).collect();
                        first = format!(", first {} bytes, units {units:?}", f.data.len());
                    }
                    frames += 1;
                    keys += u32::from(f.keyframe);
                }
                Ok(None) => break,
                Err(e) => {
                    failed = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        if failed.is_some() {
            break;
        }
    }
    format!(
        "{} gave {frames} frames ({keys} keyframes){first}{}",
        enc.name,
        failed.map(|e| format!("; then: {e}")).unwrap_or_default()
    )
}
