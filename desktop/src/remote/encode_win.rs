//! H.264 from Media Foundation: BGRx pictures in (converted to NV12 here),
//! Annex B access units out, the parameter sets before each keyframe, no
//! B-frames. A hardware encoder is used where there is one (these run
//! asynchronously, driven by their events), else Microsoft's software
//! encoder.
//!
//! Media Foundation's objects stay on one thread: the encoder runs on its
//! own, fed and read through channels.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFDXGIDeviceManager, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFT_ENUM_ADAPTER_LUID, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_TRANSFORM_CLSID_Attribute,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::bgrx_to_nv12;

/// One encoded frame.
pub struct Encoded {
    /// Capture time from the session's start.
    pub micros: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

enum Cmd {
    Frame(Arc<Vec<u8>>),
    Keyframe,
    /// A new target bitrate, in kbit/s.
    Bitrate(u32),
}

/// A running encoder (its thread).
pub struct Encoder {
    cmds: SyncSender<Cmd>,
    /// The picture handed over last (see [`Encoder::again`]).
    last: Mutex<Option<Arc<Vec<u8>>>>,
    out: Mutex<Receiver<Result<Encoded>>>,
    /// The encoder's kind and name, for the log.
    pub name: String,
}

impl Encoder {
    /// Starts an encoder for BGRx pictures of `input` size, scaled to
    /// `output`.
    pub fn start(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Encoder> {
        let fps = fps.clamp(1, super::wire::FPS_MOST);
        let (cmds, from_session) = mpsc::sync_channel(2);
        let (to_session, out) = mpsc::sync_channel(16);
        let (ready, started) = mpsc::channel::<Result<String>>();
        std::thread::Builder::new()
            .name("desktop-encode".into())
            .spawn(move || {
                let mut mft = match Mft::open(input, output, fps, kbps) {
                    Ok(m) => {
                        let _ = ready.send(Ok(m.name.clone()));
                        m
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = mft.run(&from_session, &to_session) {
                    let _ = to_session.send(Err(e));
                }
            })?;
        let name = started.recv().context("the encoder stopped")??;
        Ok(Encoder {
            cmds,
            last: Mutex::new(None),
            out: Mutex::new(out),
            name,
        })
    }

    /// Hands over one BGRx picture (dropped if the encoder is behind).
    pub fn push(&self, bgrx: Vec<u8>) -> Result<()> {
        let picture = Arc::new(bgrx);
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture.clone());
        self.encode(picture)
    }

    /// Hands over the last picture again (nothing changed since, and the
    /// viewer needs a frame).
    #[cfg_attr(not(feature = "viewer"), allow(dead_code))]
    pub fn again(&self) -> Result<()> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
        last.map_or(Ok(()), |p| self.encode(p))
    }

    fn encode(&self, bgrx: Arc<Vec<u8>>) -> Result<()> {
        match self.cmds.try_send(Cmd::Frame(bgrx)) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => bail!("the encoder stopped"),
        }
    }

    /// Makes the next frame a keyframe.
    pub fn keyframe(&self) {
        let _ = self.cmds.send(Cmd::Keyframe);
    }

    /// Changes the target bitrate while it runs (kbit/s): a hint, which
    /// most encoders take at once.
    pub fn set_kbps(&self, kbps: u32) -> Result<()> {
        self.cmds
            .send(Cmd::Bitrate(kbps))
            .map_err(|_| anyhow::anyhow!("the encoder stopped"))
    }

    /// The next encoded frame, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Result<Option<Encoded>> {
        let out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        match out.recv_timeout(wait) {
            Ok(r) => r.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("the encoder stopped"),
        }
    }
}

/// The adapter (LUID) whose monitor is captured: its hardware encoders are
/// tried first (set by the capture, which opens before the encoder).
pub static PREFERRED_ADAPTER: AtomicU64 = AtomicU64::new(0);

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

fn record_dud(key: &str) {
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

fn forget_good() {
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
/// five seconds of moving pictures, and what came out.
pub fn self_test() -> String {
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
                        let units: Vec<u8> = super::nal_types(&f.data).collect();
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

/// An encoder's name, as Windows lists it.
fn friendly_name(activate: &IMFActivate) -> Option<String> {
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

/// Two 32-bit values in one Media Foundation attribute (sizes, rates).
fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// What an encoder is set up for.
#[derive(Clone, Copy)]
struct Params {
    input: (u32, u32),
    output: (u32, u32),
    fps: u32,
    kbps: u32,
}

/// The encoder itself, on its thread.
struct Mft {
    transform: IMFTransform,
    /// A hardware encoder's events (it says when it wants input and has
    /// output); None for a synchronous one.
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    name: String,
    input: (u32, u32),
    output: (u32, u32),
    /// The sequence and picture parameter sets, for keyframes without them.
    header: Vec<u8>,
    /// Output samples come from the encoder (else this allocates them).
    provides: bool,
    out_size: u32,
    /// The next sample's time and each one's duration, in 100 ns.
    time: i64,
    duration: i64,
    /// Frames out so far.
    produced: u64,
    /// A hardware encoder's Direct3D device: pictures go to it as textures.
    gpu: Option<Gpu>,
    /// A hardware encoder's key, to record it if it gives nothing.
    key: Option<String>,
    /// Kept by the encoder chosen (dropped after the fields above).
    started: Option<Started>,
}

/// A Direct3D 11 device on a hardware encoder's adapter, handed to it
/// through a DXGI device manager (AMD's encoder takes one picture from
/// memory and then waits without it).
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    /// A device on DXGI's adapter `index`, else on the one `activate`
    /// names, else on the default one.
    fn for_encoder(activate: &IMFActivate, index: Option<u32>) -> Result<Gpu> {
        // SAFETY: DXGI and Direct3D calls; out-pointers to locals.
        unsafe {
            let luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
            let mut adapter: Option<IDXGIAdapter1> = None;
            // `REMOTESYNC_ENCODER_ADAPTER`: DXGI's adapter of that index
            // (for tests).
            let forced = std::env::var("REMOTESYNC_ENCODER_ADAPTER")
                .ok()
                .and_then(|j| j.parse::<u32>().ok());
            if let Some(j) = forced.or(index) {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                adapter = Some(factory.EnumAdapters1(j)?);
            } else if let Some(luid) = luid {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                for i in 0.. {
                    let Ok(a) = factory.EnumAdapters1(i) else {
                        break;
                    };
                    let l = a.GetDesc1()?.AdapterLuid;
                    if (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart) == luid {
                        adapter = Some(a);
                        break;
                    }
                }
            }
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                adapter.as_deref(),
                if adapter.is_some() {
                    D3D_DRIVER_TYPE_UNKNOWN
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Direct3D for the encoder")?;
            let device = device.context("no Direct3D device")?;
            let context = context.context("no Direct3D context")?;
            // The encoder uses it from its own threads.
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&device, token)?;
            Ok(Gpu {
                device,
                context,
                manager,
            })
        }
    }

    /// An NV12 picture as a texture, in a buffer for a sample.
    fn upload(
        &self,
        nv12: &[u8],
        (w, h): (u32, u32),
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaBuffer> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        if nv12.len() < (w as usize) * (h as usize) * 3 / 2 {
            bail!("a short picture");
        }
        // SAFETY: a new texture of the picture's size, filled from a
        // buffer that holds both of NV12's planes (pitch `w`).
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("an NV12 texture")?;
            let texture = texture.context("no NV12 texture")?;
            self.context
                .UpdateSubresource(&texture, 0, None, nv12.as_ptr().cast(), w, 0);
            // The encoder reads it on its own threads: the upload goes to
            // the GPU now, not with this context's next batch.
            self.context.Flush();
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)?;
            let len = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(len)?;
            Ok(buffer)
        }
    }
}

impl Mft {
    fn open(input: (u32, u32), output: (u32, u32), fps: u32, kbps: u32) -> Result<Mft> {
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

    fn configure(
        activate: &IMFActivate,
        flags: MFT_ENUM_FLAG,
        name: String,
        params: Params,
        adapter: Option<u32>,
    ) -> Result<Mft> {
        let Params {
            input,
            output,
            fps,
            kbps,
        } = params;
        let (w, h) = output;
        // SAFETY: Media Foundation calls on this thread; every pointer is
        // to a local.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let hardware = flags.0 & MFT_ENUM_FLAG_HARDWARE.0 != 0;
            let events = if hardware {
                transform
                    .GetAttributes()?
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };
            // Before the media types: pictures as textures of its device.
            let gpu = if hardware {
                let g = Gpu::for_encoder(activate, adapter)?;
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.manager.as_raw() as usize)?;
                Some(g)
            } else {
                None
            };
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, kbps.saturating_mul(1000))?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &out_type, 0)?;
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &in_type, 0)?;
            // `REMOTESYNC_ENCODER_HINTS=0`: none of the settings below
            // (for tests).
            let hints = std::env::var("REMOTESYNC_ENCODER_HINTS").map_or(true, |v| v != "0");
            let codec = transform.cast::<ICodecAPI>().ok().filter(|_| hints);
            if let Some(c) = &codec {
                // Each is a hint: an encoder without it still works.
                let set = |api, value: VARIANT| {
                    let _ = c.SetValue(&api, &value);
                };
                set(CODECAPI_AVLowLatencyMode, VARIANT::from(true));
                set(
                    CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                set(
                    CODECAPI_AVEncCommonMeanBitRate,
                    VARIANT::from(kbps.saturating_mul(1000)),
                );
                set(CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * 4));
                set(CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
            }
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let mut m = Mft {
                transform,
                events,
                codec,
                name,
                input,
                output,
                header: Vec::new(),
                provides: false,
                out_size: 0,
                time: 0,
                duration: 10_000_000 / i64::from(fps),
                produced: 0,
                gpu,
                key: None,
                started: None,
            };
            m.output_changed()?;
            Ok(m)
        }
    }

    /// Reads what the output type says: the parameter sets, and who
    /// allocates output samples.
    fn output_changed(&mut self) -> Result<()> {
        // SAFETY: as in `configure`.
        unsafe {
            self.header.clear();
            if let Ok(t) = self.transform.GetOutputCurrentType(0)
                && let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
            {
                let mut blob = vec![0u8; size as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                    .is_ok()
                {
                    self.header = blob;
                }
            }
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides = info.dwFlags & provides != 0;
            self.out_size = info.cbSize.max(
                self.output
                    .0
                    .saturating_mul(self.output.1)
                    .saturating_mul(2),
            );
        }
        Ok(())
    }

    /// Encodes until the session goes away.
    fn run(&mut self, cmds: &Receiver<Cmd>, out: &SyncSender<Result<Encoded>>) -> Result<()> {
        let Some(events) = self.events.clone() else {
            // Synchronous: in, then out until it wants more.
            loop {
                match cmds.recv_timeout(Duration::from_millis(100)) {
                    Ok(Cmd::Frame(bgrx)) => {
                        self.feed(&bgrx, out)?;
                        while self.drain(out)? {}
                    }
                    Ok(Cmd::Keyframe) => self.force_keyframe(),
                    Ok(Cmd::Bitrate(kbps)) => self.set_bitrate(kbps),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        };
        // Asynchronous: the encoder's events say when.
        let mut wanted = 0u32;
        let mut waiting: Option<Arc<Vec<u8>>> = None;
        let started = std::time::Instant::now();
        let (mut asked, mut ready, mut given) = (0u32, 0u32, 0u32);
        // Any other event (an error's), for the failure's message.
        let mut other: Option<String> = None;
        loop {
            // Nothing out of it after a while: this hardware encoder doesn't
            // work here. It's recorded, and the session starts again with
            // the next one (in the end, the software one).
            if self.produced == 0 && started.elapsed() > Duration::from_secs(3) {
                if let Some(key) = &self.key {
                    record_dud(key);
                    forget_good();
                }
                bail!(
                    "{} gave nothing in 3 s ({asked} input requests, {ready} output events, \
                     {given} pictures given{}): trying the next encoder",
                    self.name,
                    other
                        .as_deref()
                        .map(|o| format!(", then {o}"))
                        .unwrap_or_default()
                );
            }
            loop {
                // SAFETY: this encoder's events, on its thread.
                match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        // SAFETY: as above.
                        let kind = unsafe { event.GetType()? };
                        if kind == METransformNeedInput.0 as u32 {
                            wanted += 1;
                            asked += 1;
                        } else if kind == METransformHaveOutput.0 as u32 {
                            ready += 1;
                            self.drain(out)?;
                        } else {
                            // SAFETY: as above.
                            let status = unsafe { event.GetStatus() }.map_or(0, |h| h.0);
                            let what = format!("event {kind} (status 0x{:08X})", status as u32);
                            if other.is_none() {
                                log::warn!("desktop: {}: {what}", self.name);
                            }
                            other = Some(what);
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if wanted > 0
                && let Some(bgrx) = waiting.take()
            {
                self.feed(&bgrx, out)?;
                wanted -= 1;
                given += 1;
            }
            match cmds.recv_timeout(Duration::from_millis(2)) {
                // The newest picture waits for the encoder (an older one
                // still waiting is dropped).
                Ok(Cmd::Frame(bgrx)) => waiting = Some(bgrx),
                Ok(Cmd::Keyframe) => self.force_keyframe(),
                Ok(Cmd::Bitrate(kbps)) => self.set_bitrate(kbps),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    /// Feeds grey pictures as asked until one comes out (true) or `wait`
    /// passes.
    fn probe(&mut self, wait: Duration) -> bool {
        let Some(events) = self.events.clone() else {
            return false;
        };
        let (tx, _rx) = mpsc::sync_channel(64);
        let grey = vec![128u8; self.input.0 as usize * self.input.1 as usize * 4];
        let started = std::time::Instant::now();
        while self.produced == 0 && started.elapsed() < wait {
            // SAFETY: this encoder's events, on its thread.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    // SAFETY: as above.
                    let kind = unsafe { event.GetType() }.unwrap_or(0);
                    let done = if kind == METransformNeedInput.0 as u32 {
                        self.feed(&grey, &tx)
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.drain(&tx).map(|_| ())
                    } else {
                        Ok(())
                    };
                    if done.is_err() {
                        return false;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return false,
            }
        }
        self.produced > 0
    }

    fn force_keyframe(&self) {
        if let Some(c) = &self.codec {
            // SAFETY: this encoder's interface, on its thread.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
    }

    fn set_bitrate(&self, kbps: u32) {
        if let Some(c) = &self.codec {
            // SAFETY: this encoder's interface, on its thread.
            let r = unsafe {
                c.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(kbps.saturating_mul(1000)),
                )
            };
            if let Err(e) = r {
                log::info!("desktop: {}: the bitrate was not taken: {e}", self.name);
            }
        }
    }

    /// Converts and hands over one picture.
    fn feed(&mut self, bgrx: &[u8], out: &SyncSender<Result<Encoded>>) -> Result<()> {
        let nv12 = bgrx_to_nv12(bgrx, self.input, self.output);
        // SAFETY: a new sample of one buffer, filled within its length
        // between Lock and Unlock.
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = match &self.gpu {
                Some(g) => g.upload(&nv12, self.output)?,
                None => {
                    let len = u32::try_from(nv12.len())?;
                    let buffer = MFCreateMemoryBuffer(len)?;
                    let mut data = std::ptr::null_mut();
                    buffer.Lock(&mut data, None, None)?;
                    std::ptr::copy_nonoverlapping(nv12.as_ptr(), data, nv12.len());
                    buffer.Unlock()?;
                    buffer.SetCurrentLength(len)?;
                    buffer
                }
            };
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.duration)?;
            self.time += self.duration;
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Output first, then this again.
                    while self.drain(out)? {}
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                r => r?,
            }
        }
        Ok(())
    }

    /// Takes one output sample, if there is one: false when the encoder
    /// wants more input.
    fn drain(&mut self, out: &SyncSender<Result<Encoded>>) -> Result<bool> {
        // SAFETY: the output buffer's sample and events are taken out of
        // their ManuallyDrop wrappers exactly once, after the call.
        unsafe {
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
            let [buffer] = &mut buffers;
            let sample = ManuallyDrop::take(&mut buffer.pSample);
            drop(ManuallyDrop::take(&mut buffer.pEvents));
            match result {
                Ok(()) => {
                    if let Some(s) = sample {
                        let encoded = self.encoded(&s)?;
                        self.produced += 1;
                        if out.send(Ok(encoded)).is_err() {
                            bail!("the session ended");
                        }
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    self.output_changed()?;
                    Ok(true)
                }
                Err(e) => Err(e.into()),
            }
        }
    }

    fn encoded(&self, sample: &IMFSample) -> Result<Encoded> {
        // SAFETY: the sample's contiguous buffer, read between Lock and
        // Unlock within its current length.
        unsafe {
            let keyframe = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .is_ok_and(|v| v != 0);
            let time = sample.GetSampleTime().unwrap_or(0);
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
            buffer.Unlock()?;
            // Some encoders don't mark keyframes: an IDR slice is one.
            let keyframe = keyframe || super::nal_types(&bytes).any(|t| t == 5);
            // A keyframe without its parameter sets gets them in front.
            let has_sps = super::nal_types(&bytes).any(|t| t == 7);
            let bytes = if keyframe && !has_sps && !self.header.is_empty() {
                [self.header.as_slice(), &bytes].concat()
            } else {
                bytes
            };
            Ok(Encoded {
                micros: u64::try_from(time / 10).unwrap_or(0),
                keyframe,
                data: bytes,
            })
        }
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        // SAFETY: ends this encoder's stream, on its thread.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

/// Media Foundation, started for the encoder's thread and shut down with
/// the encoder chosen (probes made along the way don't shut it down).
struct Started;

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: ends what `Mft::open` started, on the same thread.
        let _ = unsafe { MFShutdown() };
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
fn encoders(flags: MFT_ENUM_FLAG) -> Result<Vec<IMFActivate>> {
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
