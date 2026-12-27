//! Which encoder runs: a hardware one that was found to work with an
//! adapter, else the software one.

use anyhow::{Context, Result, bail};
use std::sync::atomic::Ordering;
use std::time::Duration;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MF_VERSION, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};

use super::PREFERRED_ADAPTER;
use super::mft::{Mft, Params, Started};

/// Where hardware encoders that started and gave nothing are recorded
/// (when, their adapter and name, a line each), so they aren't tried again
/// for a while: a
/// computer may list several (windows-pc lists three AMD ones, the first
/// of which takes one picture and stops).
fn duds_file() -> std::path::PathBuf {
    std::env::temp_dir().join("remotesync-silent-encoders.txt")
}

/// How long a silent encoder is left out: a day (one may stall only now
/// and then, and drivers change).
const DUD_SECONDS: u64 = 24 * 60 * 60;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The encoders recorded as silent within the last day.
fn duds() -> Vec<String> {
    let now = now_secs();
    std::fs::read_to_string(duds_file())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(at, _)| {
            at.parse::<u64>()
                .is_ok_and(|t| now.saturating_sub(t) < DUD_SECONDS)
        })
        .map(|(_, key)| key.to_string())
        .collect()
}

pub(super) fn record_dud(key: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(duds_file())
    {
        let _ = writeln!(f, "{} {key}", now_secs());
    }
}

/// A hardware encoder's pairing with an adapter, in [`duds_file`] and
/// [`good_file`]: its place in Windows' list, and the adapter's LUID.
/// (windows-pc lists three AMD encoders of one class, naming no adapter,
/// each of which works only with a device on the integrated GPU.)
fn pair_key(index: usize, luid: u64) -> String {
    format!("{index} {luid:016x}")
}

/// Where the hardware encoder and adapter found to work are kept: tried
/// first, without probing.
fn good_file() -> std::path::PathBuf {
    std::env::temp_dir().join("remotesync-encoder.txt")
}

fn good() -> Option<(usize, u64)> {
    let text = std::fs::read_to_string(good_file()).ok()?;
    let (i, l) = text.trim().split_once(' ')?;
    Some((i.parse().ok()?, u64::from_str_radix(l, 16).ok()?))
}

fn set_good(index: usize, luid: u64) {
    let _ = std::fs::write(good_file(), pair_key(index, luid));
}

pub(super) fn forget_good() {
    let _ = std::fs::remove_file(good_file());
}

/// The real adapters (not Microsoft's software renderer), as (DXGI index,
/// LUID): `preferred` first.
fn hardware_adapters(preferred: u64) -> Vec<(u32, u64)> {
    use windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_FLAG_SOFTWARE;
    let mut out = Vec::new();
    // SAFETY: DXGI enumeration; descriptions copied out.
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for i in 0.. {
                let Ok(a) = factory.EnumAdapters1(i) else {
                    break;
                };
                let Ok(d) = a.GetDesc1() else { continue };
                if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let l = d.AdapterLuid;
                out.push((
                    i,
                    (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart),
                ));
            }
        }
    }
    out.sort_by_key(|(_, luid)| *luid != preferred);
    out
}

impl Mft {
    pub(super) fn open(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Mft> {
        // SAFETY: this thread's COM and Media Foundation, for as long as it
        // runs (shut down with the encoder chosen, see `Started`).
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
        }
        // Not chosen yet: Media Foundation ends with this, unless an
        // encoder takes it over.
        let fallback = Started;
        let params = Params {
            input,
            output,
            fps,
            kbps,
        };
        let kinds = [
            (
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                "Media Foundation (hardware)",
            ),
            (
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                "Media Foundation (software)",
            ),
        ];
        let mut failures = Vec::new();
        let only = std::env::var("REMOTESYNC_ENCODER").unwrap_or_default();
        for (flags, name) in kinds {
            let hardware = flags.0 & MFT_ENUM_FLAG_HARDWARE.0 != 0;
            // `REMOTESYNC_ENCODER` picks one kind, `REMOTESYNC_ENCODER_INDEX`
            // one hardware encoder (for tests).
            if (only == "software" && hardware) || (only == "hardware" && !hardware) {
                continue;
            }
            let pick = std::env::var("REMOTESYNC_ENCODER_INDEX")
                .ok()
                .and_then(|i| i.parse::<usize>().ok());
            let list = encoders(flags)?;
            let label = |a: &IMFActivate| match friendly_name(a) {
                Some(n) => format!("{name}: {n}"),
                None => name.to_string(),
            };
            if !hardware {
                for a in &list {
                    match Mft::configure(a, flags, label(a), params, None) {
                        Ok(mut m) => {
                            m.started = Some(Started);
                            std::mem::forget(fallback);
                            return Ok(m);
                        }
                        Err(e) => failures.push(format!("{}: {e:#}", label(a))),
                    }
                }
                continue;
            }
            // A test's pick: that encoder, on the adapter the test names.
            if let Some(i) = pick {
                if let Some(a) = list.get(i) {
                    match Mft::configure(a, flags, label(a), params, None) {
                        Ok(mut m) => {
                            m.started = Some(Started);
                            std::mem::forget(fallback);
                            return Ok(m);
                        }
                        Err(e) => failures.push(format!("{}: {e:#}", label(a))),
                    }
                }
                continue;
            }
            // The pair found to work before, then each encoder with each
            // adapter (the captured monitor's first), probed.
            let adapters = hardware_adapters(PREFERRED_ADAPTER.load(Ordering::Relaxed));
            let silent = duds();
            let mut pairs: Vec<(usize, u32, u64)> = Vec::new();
            if let Some((i, luid)) = good()
                && let Some(&(j, _)) = adapters.iter().find(|(_, l)| *l == luid)
            {
                pairs.push((i, j, luid));
            }
            for i in 0..list.len() {
                for &(j, luid) in &adapters {
                    if !pairs.contains(&(i, j, luid)) && !silent.contains(&pair_key(i, luid)) {
                        pairs.push((i, j, luid));
                    }
                }
            }
            for (n, (i, j, luid)) in pairs.into_iter().enumerate() {
                let Some(a) = list.get(i) else { continue };
                let remembered = n == 0 && good() == Some((i, luid));
                if !remembered && !probe(i, j) {
                    record_dud(&pair_key(i, luid));
                    continue;
                }
                match Mft::configure(a, flags, label(a), params, Some(j)) {
                    Ok(mut m) => {
                        set_good(i, luid);
                        m.key = Some(pair_key(i, luid));
                        m.started = Some(Started);
                        std::mem::forget(fallback);
                        return Ok(m);
                    }
                    Err(e) => {
                        if remembered {
                            forget_good();
                        }
                        failures.push(format!("{}: {e:#}", label(a)));
                    }
                }
            }
        }
        drop(fallback);
        bail!("no H.264 encoder started ({})", failures.join("; "))
    }
}

/// Whether hardware encoder `index` encodes with a device on DXGI's adapter
/// `adapter`: a few small pictures, 0.7 s at most.
fn probe(index: usize, adapter: u32) -> bool {
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let Ok(list) = encoders(flags) else {
        return false;
    };
    let Some(a) = list.get(index) else {
        return false;
    };
    let params = Params {
        input: (256, 144),
        output: (256, 144),
        fps: 30,
        kbps: 1000,
    };
    let Ok(mut m) = Mft::configure(a, flags, String::new(), params, Some(adapter)) else {
        return false;
    };
    let works = m.probe(Duration::from_millis(700));
    drop(m);
    // SAFETY: lets the probed encoder go.
    let _ = unsafe { a.ShutdownObject() };
    log::info!(
        "desktop: hardware encoder #{index} with adapter {adapter}: {}",
        if works { "works" } else { "gives nothing" }
    );
    works
}

/// The H.264 encoders of a kind (hardware or software), best first.
pub(super) fn encoders(flags: MFT_ENUM_FLAG) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Media Foundation allocates the list; each entry is taken
    // (released when dropped) and the list freed once.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let entries = std::slice::from_raw_parts_mut(list, count as usize);
        let found = entries.iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}

/// An encoder's name, as Windows lists it.
pub(super) fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut text = windows::core::PWSTR::null();
    let mut len = 0u32;
    // SAFETY: a string Media Foundation allocates, copied, then freed once.
    unsafe {
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len)
            .ok()?;
        let name = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast_const().cast()));
        name
    }
}
