//! The camera, for a video call: each system's capture, giving pictures as
//! the screen's capture gives them to the encoder ([`Picture`]), on a
//! thread of its own. Linux: GStreamer's devices (PipeWire's or V4L2's);
//! macOS: AVFoundation; Windows: Media Foundation.
//! `REMOTESYNC_CAMERA_TEST=1`: a test picture instead of the camera.

use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, anyhow};

use super::devices::Device;
use crate::remote::capture::Picture;

/// A picture and its size.
pub type Shot = (Picture, (u32, u32));

/// The largest picture asked of the camera.
pub const LARGEST: (u32, u32) = (1280, 720);

/// The camera's pictures, with their size, until dropped.
pub struct Camera {
    pictures: mpsc::Receiver<Result<Shot, String>>,
    /// (Dropped after `pictures`.) What keeps the capture running (the system's session).
    _kept: Box<dyn Send>,
}

impl Camera {
    /// The next picture, waiting at most `wait`.
    pub fn next(&mut self, wait: Duration) -> Result<Option<Shot>> {
        match self.pictures.recv_timeout(wait) {
            Ok(Ok(p)) => Ok(Some(p)),
            Ok(Err(why)) => Err(anyhow!("{why}")),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow!("The camera stopped")),
        }
    }
}

fn testing() -> bool {
    std::env::var_os("REMOTESYNC_CAMERA_TEST").is_some()
}

/// The cameras, the system's default first.
pub fn list() -> Vec<Device> {
    if testing() {
        return vec![Device {
            id: "test".into(),
            name: "Test Picture".into(),
        }];
    }
    system::list().unwrap_or_else(|e| {
        log::info!("camera: the list: {e:#}");
        Vec::new()
    })
}

/// Opens the camera `chosen` (its ID) if it is connected, else the system's
/// default.
pub fn open(chosen: Option<&str>) -> Result<Camera> {
    system::open(chosen)
}

/// Whether the user declined the camera to this app: the system does not ask
/// again, and only its settings permit it.
pub fn declined() -> bool {
    #[cfg(target_os = "macos")]
    {
        !testing() && system::declined()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::sync::mpsc;

    use anyhow::{Context, Result, anyhow, bail};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use super::{Camera, Device, LARGEST};

    /// Stops the pipeline when the camera is dropped.
    struct Running(gst::Pipeline);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.set_state(gst::State::Null);
        }
    }

    /// The cameras of GStreamer's device providers: PipeWire's where there
    /// are any (it holds libcamera's cameras as well as V4L2's), else the
    /// others'.
    fn devices() -> Result<Vec<gst::Device>> {
        gst::init()?;
        let monitor = gst::DeviceMonitor::new();
        monitor.add_filter(Some("Video/Source"), None);
        monitor.start().context("the camera list")?;
        let mut devices = monitor.devices().into_iter().collect::<Vec<_>>();
        monitor.stop();
        // PipeWire's devices are GstPipeWireDevice.
        let pipewire = |d: &gst::Device| d.type_().name().contains("PipeWire");
        if devices.iter().any(pipewire) {
            devices.retain(pipewire);
        }
        Ok(devices)
    }

    /// What names a camera from one time to the next.
    fn id(d: &gst::Device) -> String {
        let properties = d.properties();
        ["node.name", "device.path", "api.v4l2.path"]
            .into_iter()
            .find_map(|name| properties.as_ref()?.get::<String>(name).ok())
            .unwrap_or_else(|| d.display_name().to_string())
    }

    pub fn list() -> Result<Vec<Device>> {
        Ok(devices()?
            .iter()
            .map(|d| Device {
                id: id(d),
                name: d.display_name().to_string(),
            })
            .collect())
    }

    fn device(chosen: Option<&str>) -> Result<gst::Element> {
        let devices = devices()?;
        let device = devices
            .iter()
            .find(|d| Some(id(d).as_str()) == chosen)
            .or(devices.first())
            .ok_or_else(|| anyhow!("No camera was found"))?;
        log::info!("camera: {}", device.display_name());
        device
            .create_element(None)
            .context("the camera could not be opened")
    }

    pub fn open(chosen: Option<&str>) -> Result<Camera> {
        gst::init()?;
        let (w, h) = LARGEST;
        let tail = format!(
            "videoconvert ! videoscale \
             ! video/x-raw,format=BGRx,pixel-aspect-ratio=1/1,width=[2,{w}],height=[2,{h}] \
             ! appsink name=sink max-buffers=2 drop=true sync=false"
        );
        let pipeline = gst::Pipeline::new();
        let source = if super::testing() {
            gst::parse::bin_from_description(
                "videotestsrc is-live=true pattern=smpte ! capsfilter caps=video/x-raw,width=1280,height=720,framerate=30/1",
                true,
            )?
            .upcast::<gst::Element>()
        } else {
            device(chosen)?
        };
        let rest = gst::parse::bin_from_description(&tail, true)?;
        // Decoded first where the camera sends compressed pictures (MJPEG);
        // the decoder's output appears once it knows what comes, and is
        // linked then.
        let decode = gst::ElementFactory::make("decodebin")
            .build()
            .context("GStreamer's decodebin")?;
        pipeline.add_many([&source, &decode, rest.upcast_ref()])?;
        source.link(&decode)?;
        let to = rest.downgrade();
        decode.connect_pad_added(move |_, pad| {
            let Some(rest) = to.upgrade() else { return };
            if let Some(sink) = rest.static_pad("sink")
                && !sink.is_linked()
                && let Err(e) = pad.link(&sink)
            {
                log::info!("camera: linking its decoder: {e:?}");
            }
        });
        let sink = rest
            .by_name("sink")
            .context("no sink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        let (tx, rx) = mpsc::sync_channel(2);
        let bus = pipeline.bus().context("no bus")?;
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    match picture(&sample) {
                        Ok(p) => {
                            // Dropped when the encoder is behind.
                            if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(Ok(p)) {
                                return Err(gst::FlowError::Eos);
                            }
                        }
                        Err(e) => log::info!("camera: {e:#}"),
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        pipeline
            .set_state(gst::State::Playing)
            .context("the camera could not start")?;
        // The camera's errors (busy, gone) end it.
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(300),
            &[gst::MessageType::Error],
        ) && let gst::MessageView::Error(e) = msg.view()
        {
            let _ = pipeline.set_state(gst::State::Null);
            bail!("The camera could not start: {}", e.error());
        }
        Ok(Camera {
            pictures: rx,
            _kept: Box::new(Running(pipeline)),
        })
    }

    /// A sample as a packed BGRx picture, whatever its stride.
    fn picture(sample: &gst::Sample) -> Result<(Vec<u8>, (u32, u32))> {
        let caps = sample.caps().context("a picture without caps")?;
        let info = gstreamer_video::VideoInfo::from_caps(caps)?;
        let (w, h) = (info.width(), info.height());
        let buffer = sample.buffer().context("a sample without a picture")?;
        let map = buffer.map_readable()?;
        let stride = usize::try_from(*info.stride().first().unwrap_or(&0))?;
        let row = usize::try_from(w)? * 4;
        let rows = usize::try_from(h)?;
        let mut bgrx = Vec::with_capacity(row * rows);
        for r in 0..rows {
            let start = r * stride;
            let line = map
                .get(start..start + row)
                .ok_or_else(|| anyhow!("a picture shorter than its size"))?;
            bgrx.extend_from_slice(line);
        }
        Ok((bgrx, (w, h)))
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{Result, anyhow, bail};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_av_foundation::{
        AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput,
        AVCaptureOutput, AVCaptureSession, AVCaptureSessionPreset1280x720,
        AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
    };
    use objc2_core_media::CMSampleBuffer;
    use objc2_core_video::{
        CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    };
    use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};

    use super::{Camera, Device, LARGEST};
    use crate::remote::capture::Picture;

    type Pictures = mpsc::SyncSender<Result<super::Shot, String>>;

    struct Ivars {
        to: Pictures,
    }

    define_class!(
        // SAFETY: NSObject has no requirements for its subclasses, and this
        // implements no Drop.
        #[unsafe(super(NSObject))]
        #[name = "RemoteSyncCameraOutput"]
        #[ivars = Ivars]
        struct Output;

        // SAFETY: nothing to uphold.
        unsafe impl NSObjectProtocol for Output {}

        // SAFETY: the signature is the protocol's.
        unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Output {
            #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
            unsafe fn did_output(
                &self,
                _output: &AVCaptureOutput,
                sample: &CMSampleBuffer,
                _connection: &AVCaptureConnection,
            ) {
                // SAFETY: a valid sample, for the call.
                if let Some(image) = unsafe { sample.image_buffer() } {
                    let size = (
                        CVPixelBufferGetWidth(&image) as u32,
                        CVPixelBufferGetHeight(&image) as u32,
                    );
                    // Dropped when the encoder is behind.
                    let _ = self.ivars().to.try_send(Ok((Picture(image), size)));
                }
            }
        }
    );

    /// The session, stopped when the camera is dropped.
    struct Running {
        session: Retained<AVCaptureSession>,
        _output: Retained<Output>,
        _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
    }

    // SAFETY: the session is only started and stopped, which AVFoundation
    // allows from any thread.
    unsafe impl Send for Running {}

    impl Drop for Running {
        fn drop(&mut self) {
            // SAFETY: stopping a running session.
            unsafe { self.session.stopRunning() };
        }
    }

    pub fn declined() -> bool {
        // SAFETY: AVFoundation's constant, and a plain query.
        unsafe {
            AVMediaTypeVideo.is_some_and(|video| {
                AVCaptureDevice::authorizationStatusForMediaType(video)
                    == AVAuthorizationStatus::Denied
            })
        }
    }

    /// Whether macOS lets this app use the camera, asking the first time.
    fn permitted() -> Result<()> {
        // SAFETY: AVFoundation's constant.
        let video = unsafe { AVMediaTypeVideo }.ok_or_else(|| anyhow!("no video type"))?;
        // SAFETY: a plain query.
        let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) };
        if status == AVAuthorizationStatus::Authorized {
            return Ok(());
        }
        if status != AVAuthorizationStatus::NotDetermined {
            bail!(
                "macOS does not permit RemoteSync to use the camera. Allow it in System Settings → Privacy & Security → Camera."
            );
        }
        let (tx, rx) = mpsc::channel();
        let answer = block2::RcBlock::new(move |granted: objc2::runtime::Bool| {
            let _ = tx.send(granted.as_bool());
        });
        // SAFETY: the block is kept by AVFoundation until it is called.
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answer) };
        match rx.recv_timeout(Duration::from_secs(300)) {
            Ok(true) => Ok(()),
            _ => bail!("RemoteSync is not permitted to use the camera"),
        }
    }

    /// Every camera connected, the default first (listing them needs no
    /// permission).
    fn devices() -> Result<Vec<Retained<AVCaptureDevice>>> {
        // SAFETY: AVFoundation's constant.
        let video = unsafe { AVMediaTypeVideo }.ok_or_else(|| anyhow!("no video type"))?;
        // SAFETY: plain queries. (The discovery session that replaces the
        // list wants every type of camera named, which differ by version.)
        unsafe {
            #[allow(deprecated)]
            let mut all = AVCaptureDevice::devicesWithMediaType(video).to_vec();
            if let Some(default) = AVCaptureDevice::defaultDeviceWithMediaType(video) {
                let first = default.uniqueID().to_string();
                all.sort_by_key(|d| d.uniqueID().to_string() != first);
            }
            Ok(all)
        }
    }

    pub fn list() -> Result<Vec<Device>> {
        Ok(devices()?
            .iter()
            // SAFETY: plain queries.
            .map(|d| unsafe {
                Device {
                    id: d.uniqueID().to_string(),
                    name: d.localizedName().to_string(),
                }
            })
            .collect())
    }

    pub fn open(chosen: Option<&str>) -> Result<Camera> {
        permitted()?;
        let devices = devices()?;
        let device = devices
            .iter()
            // SAFETY: a plain query.
            .find(|d| Some(unsafe { d.uniqueID() }.to_string().as_str()) == chosen)
            .or(devices.first())
            .ok_or_else(|| anyhow!("No camera was found"))?;
        // SAFETY: a device's input.
        let input =
            unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(device) }.map_err(|e| {
                anyhow!(
                    "The camera could not be opened: {}",
                    e.localizedDescription()
                )
            })?;
        let (tx, rx) = mpsc::sync_channel(2);
        let output = Output::alloc().set_ivars(Ivars { to: tx });
        // SAFETY: NSObject's initializer.
        let output: Retained<Output> = unsafe { msg_send![super(output), init] };
        let queue = dispatch2::DispatchQueue::new("RemoteSync camera", None);
        // SAFETY: a new session, set up before it starts; the delegate and
        // its queue are kept with it.
        let session = unsafe {
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            let preset = AVCaptureSessionPreset1280x720;
            if session.canSetSessionPreset(preset) {
                session.setSessionPreset(preset);
            }
            if !session.canAddInput(&input) {
                bail!("The camera could not be used");
            }
            session.addInput(&input);
            let data = AVCaptureVideoDataOutput::new();
            let key = NSString::from_str(&kCVPixelBufferPixelFormatTypeKey.to_string());
            let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            let value: Retained<AnyObject> = format.into();
            let settings: Retained<NSDictionary<NSString, AnyObject>> =
                NSDictionary::from_retained_objects(&[&*key], &[value]);
            data.setVideoSettings(Some(&settings));
            data.setAlwaysDiscardsLateVideoFrames(true);
            data.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*output)),
                Some(&queue),
            );
            if !session.canAddOutput(&data) {
                bail!("The camera's pictures could not be read");
            }
            session.addOutput(&data);
            session.commitConfiguration();
            session.startRunning();
            session
        };
        let _ = LARGEST;
        Ok(Camera {
            pictures: rx,
            _kept: Box::new(Running {
                session,
                _output: output,
                _queue: queue,
            }),
        })
    }
}

#[cfg(windows)]
mod system {
    use std::sync::mpsc;

    use anyhow::{Context, Result, anyhow};
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader,
        MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
        MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
        MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
        MFSTARTUP_NOSOCKET, MFStartup, MFVideoFormat_RGB32,
    };
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};

    use super::{Camera, Device, LARGEST};

    type Pictures = mpsc::SyncSender<Result<super::Shot, String>>;

    const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    /// Waits for the reader's thread to let go of the camera (a moment at
    /// most), so that it can be opened again.
    struct Reading(mpsc::Receiver<()>);

    impl Drop for Reading {
        fn drop(&mut self) {
            let _ = self.0.recv_timeout(std::time::Duration::from_secs(1));
        }
    }

    pub fn open(chosen: Option<&str>) -> Result<Camera> {
        if super::testing() {
            return Ok(test_picture());
        }
        let (tx, rx) = mpsc::sync_channel(2);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (done_tx, done_rx) = mpsc::channel();
        let chosen = chosen.map(str::to_string);
        // The reader stays on the thread that made it: until the camera is
        // dropped (its pictures no longer taken).
        std::thread::Builder::new()
            .name("call-camera".into())
            .spawn(move || {
                let reader = match reader(chosen.as_deref()) {
                    Ok(r) => {
                        let _ = ready_tx.send(Ok(()));
                        r
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return;
                    }
                };
                read(&reader, &tx);
                drop(reader);
                let _ = done_tx.send(());
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return Err(anyhow!("{why}")),
            Err(_) => return Err(anyhow!("The camera could not be opened")),
        }
        Ok(Camera {
            pictures: rx,
            _kept: Box::new(Reading(done_rx)),
        })
    }

    /// A moving test picture, for tests without a camera.
    fn test_picture() -> Camera {
        let (tx, rx) = mpsc::sync_channel(2);
        let _ = std::thread::Builder::new()
            .name("call-camera".into())
            .spawn(move || {
                let (w, h) = (640u32, 360u32);
                for n in 0u32.. {
                    let shade = (n * 4 % 256) as u8;
                    let picture = vec![shade; (w * h * 4) as usize];
                    if let Err(mpsc::TrySendError::Disconnected(_)) =
                        tx.try_send(Ok((picture, (w, h))))
                    {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(33));
                }
            });
        Camera {
            pictures: rx,
            _kept: Box::new(()),
        }
    }

    fn attributes(count: u32) -> Result<IMFAttributes> {
        let mut attributes: Option<IMFAttributes> = None;
        // SAFETY: an out pointer for the new attribute store.
        unsafe { MFCreateAttributes(&mut attributes, count)? };
        attributes.context("no attributes")
    }

    /// The cameras, on a thread with COM and Media Foundation.
    fn devices() -> Result<Vec<(Device, IMFActivate)>> {
        // SAFETY: Media Foundation's calls, in their documented order; the
        // device list is freed once its entries are taken.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).context("Media Foundation")?;
            let find = attributes(1)?;
            find.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&find, &mut list, &mut count).context("the camera list")?;
            let mut found = Vec::new();
            if !list.is_null() {
                let devices = std::slice::from_raw_parts_mut(list, count as usize);
                for d in devices.iter_mut().filter_map(Option::take) {
                    let text = |key: &windows::core::GUID| {
                        let mut text = windows::core::PWSTR::null();
                        let mut len = 0u32;
                        d.GetAllocatedString(key, &mut text, &mut len).ok()?;
                        let s = text.to_string().ok();
                        CoTaskMemFree(Some(text.0 as *const _));
                        s
                    };
                    let device = Device {
                        id: text(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                            .unwrap_or_default(),
                        name: text(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                            .unwrap_or_else(|| "Camera".into()),
                    };
                    found.push((device, d));
                }
                CoTaskMemFree(Some(list as *const _));
            }
            Ok(found)
        }
    }

    pub fn list() -> Result<Vec<Device>> {
        Ok(devices()?.into_iter().map(|(d, _)| d).collect())
    }

    /// The camera `chosen`, or the first, read as BGRx at its largest size
    /// within [`LARGEST`].
    fn reader(chosen: Option<&str>) -> Result<IMFSourceReader> {
        let mut devices = devices()?;
        let at = devices
            .iter()
            .position(|(d, _)| Some(d.id.as_str()) == chosen)
            .unwrap_or(0);
        if devices.is_empty() {
            return Err(anyhow!("No camera was found"));
        }
        let (_, device) = devices.swap_remove(at);
        // SAFETY: as above.
        unsafe {
            let source: IMFMediaSource = device
                .ActivateObject()
                .context("the camera could not be opened")?;
            let options = attributes(1)?;
            options.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &options)?;
            // The camera's own format: the largest within LARGEST.
            let mut best: Option<(u64, IMFMediaType)> = None;
            for i in 0.. {
                let Ok(native) = reader.GetNativeMediaType(STREAM, i) else {
                    break;
                };
                let Ok(size) = native.GetUINT64(&MF_MT_FRAME_SIZE) else {
                    continue;
                };
                let (w, h) = ((size >> 32) as u32, size as u32);
                if w <= LARGEST.0 && h <= LARGEST.1 {
                    let area = u64::from(w) * u64::from(h);
                    if best.as_ref().is_none_or(|(a, _)| area > *a) {
                        best = Some((area, native));
                    }
                }
            }
            if let Some((_, native)) = &best {
                reader.SetCurrentMediaType(STREAM, None, native)?;
            }
            // Converted to BGRx by the reader.
            let wanted = MFCreateMediaType()?;
            wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            if let Some((_, native)) = &best
                && let Ok(size) = native.GetUINT64(&MF_MT_FRAME_SIZE)
            {
                wanted.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            }
            reader
                .SetCurrentMediaType(STREAM, None, &wanted)
                .context("the camera's pictures could not be converted")?;
            Ok(reader)
        }
    }

    /// The reader's pictures, until they are no longer taken or the camera
    /// ends.
    fn read(reader: &IMFSourceReader, to: &Pictures) {
        loop {
            let picture = next(reader);
            let done = matches!(picture, Err(_) | Ok(None));
            let sent = match picture {
                Ok(Some(p)) => to.try_send(Ok(p)),
                Ok(None) => to.try_send(Err("The camera stopped".into())),
                Err(e) => to.try_send(Err(format!("The camera failed: {e:#}"))),
            };
            if done || matches!(sent, Err(mpsc::TrySendError::Disconnected(_))) {
                return;
            }
        }
    }

    /// The next picture (None: the camera ended), packed top to bottom.
    fn next(reader: &IMFSourceReader) -> Result<Option<super::Shot>> {
        // SAFETY: the reader's synchronous read, and its sample's buffer
        // locked while it is copied.
        unsafe {
            // A read may tick without a picture (a gap): read again.
            let sample = loop {
                let mut flags = 0u32;
                let mut sample: Option<IMFSample> = None;
                reader.ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(None);
                }
                if let Some(s) = sample {
                    break s;
                }
            };
            let kind = reader.GetCurrentMediaType(STREAM)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((size >> 32) as u32, size as u32);
            let row = w as usize * 4;
            let stride = kind
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or(row as i32);
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(data, len as usize);
            let pitch = stride.unsigned_abs() as usize;
            let rows = h as usize;
            let mut bgrx = Vec::with_capacity(row * rows);
            for r in 0..rows {
                // Bottom to top where the stride is negative.
                let line = if stride < 0 { rows - 1 - r } else { r };
                match bytes.get(line * pitch..line * pitch + row) {
                    Some(l) => bgrx.extend_from_slice(l),
                    None => break,
                }
            }
            let _ = buffer.Unlock();
            if bgrx.len() != row * rows {
                return Err(anyhow!("a picture shorter than its size"));
            }
            Ok(Some((bgrx, (w, h))))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod system {
    use anyhow::{Result, bail};

    pub fn list() -> Result<Vec<super::Device>> {
        Ok(Vec::new())
    }

    pub fn open(_chosen: Option<&str>) -> Result<super::Camera> {
        bail!("Video calls are not supported on this system")
    }
}
