//! The viewer, on macOS: a window of its own (winit) that shows the host's
//! H.264 through `AVSampleBufferDisplayLayer` (the system decodes it, in
//! hardware), and sends the keyboard and mouse back when input is granted.

use std::io::Read;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAlert, NSApplication, NSApplicationActivationPolicy, NSView};
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRendering,
    AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer,
};
use objc2_core_foundation::{CFArray, CFMutableDictionary, CFRetained, kCFBooleanTrue};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMSampleAttachmentKey_DisplayImmediately,
};
use objc2_foundation::NSString;
use objc2_quartz_core::CAAutoresizingMask;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{Window, WindowId};

use super::wire::{self, Hello, ToHost, ToViewer};

/// Sends bytes to the host.
pub type Sender = Arc<dyn Fn(&[u8]) -> std::io::Result<()> + Send + Sync>;

/// The connection to the host: what it sends, and a way to send to it.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub send: Sender,
}

/// From a session's reader thread to its window.
enum Incoming {
    Frame {
        keyframe: bool,
        data: Vec<u8>,
    },
    /// Through the relay with this many seconds left, or direct (None).
    Route(Option<u32>),
    /// The host's picture has a new size.
    Resized(u32, u32),
    /// The sound that follows.
    AudioFormat {
        codec: wire::AudioCodec,
        rate: u32,
        channels: u8,
        config: Vec<u8>,
    },
    Audio(Vec<u8>),
    Ended(String),
}

/// A granted session, before its window opens.
struct Granted {
    reader: Box<dyn Read + Send>,
    send: Sender,
    size: (u32, u32),
    input: bool,
    monitor: u32,
    monitors: Vec<wire::Monitor>,
}

/// Says hello on `conn` and reads the host's answer.
fn ask(conn: Connection, hello: &Hello) -> Result<Granted> {
    let Connection { mut reader, send } = conn;
    send(&wire::frame(hello)?)?;
    match wire::read::<ToViewer>(&mut reader)? {
        ToViewer::Granted {
            width,
            height,
            input,
            monitor,
            monitors,
            ..
        } => Ok(Granted {
            reader,
            send,
            size: (width, height),
            input,
            monitor,
            monitors,
        }),
        ToViewer::Refused(why) | ToViewer::Ended(why) => bail!("{why}"),
        ToViewer::Frame { .. }
        | ToViewer::Resized { .. }
        | ToViewer::Route { .. }
        | ToViewer::AudioFormat { .. }
        | ToViewer::Audio { .. } => {
            bail!("the device sent the session before answering")
        }
    }
}

/// Shows the device's screens, each monitor in a window of its own, until
/// they're closed or the host ends the sessions. `hello` opens the first
/// session (the primary monitor, with the sound) on `first`; `connect`
/// opens a connection for each other monitor.
pub fn run(
    title: &str,
    hello: Hello,
    first: Connection,
    connect: impl Fn() -> Result<Connection>,
) -> Result<()> {
    let first = ask(first, &hello)?;
    let monitors = first.monitors.clone();
    let mut sessions = vec![first];
    let shown = sessions.first().map_or(0, |s| s.monitor);
    for other in (0..monitors.len() as u32).filter(|&m| m != shown) {
        let more = Hello {
            monitor: Some(other),
            // The sound comes with the first session.
            audio: Vec::new(),
            ..hello.clone()
        };
        match connect().and_then(|c| ask(c, &more)) {
            Ok(g) => sessions.push(g),
            Err(e) => log::warn!("viewer: monitor {}: {e:#}", other + 1),
        }
    }
    let event_loop = EventLoop::<(usize, Incoming)>::with_user_event().build()?;
    let several = sessions.len() > 1;
    let mut views = Vec::new();
    for (n, g) in sessions.into_iter().enumerate() {
        let proxy = event_loop.create_proxy();
        let reader = g.reader;
        std::thread::Builder::new()
            .name(format!("viewer-read-{n}"))
            .spawn(move || read_frames(reader, n, proxy))?;
        let name = monitors
            .get(g.monitor as usize)
            .map(|m| m.name.clone())
            .unwrap_or_default();
        views.push(View {
            title: if several {
                format!("{title} — Monitor {} ({name})", g.monitor + 1)
            } else {
                title.to_string()
            },
            size: g.size,
            input: g.input,
            asked_control: hello.control,
            send: g.send,
            window: None,
            layer: None,
            format: None,
            parameter_sets: (Vec::new(), Vec::new()),
            wait_for_keyframe: false,
            relay_ends: None,
            open: true,
        });
    }
    let mut app = App {
        views,
        sound: None,
        ended: None,
    };
    event_loop.run_app(&mut app)?;
    match app.ended {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}

/// Reads a session's messages until the end, handing them to its window.
fn read_frames(
    mut reader: Box<dyn Read + Send>,
    view: usize,
    proxy: EventLoopProxy<(usize, Incoming)>,
) {
    loop {
        let msg = match wire::read::<ToViewer>(&mut reader) {
            Ok(m) => m,
            Err(e) => {
                let ended = Incoming::Ended(format!("the connection ended: {e:#}"));
                let _ = proxy.send_event((view, ended));
                return;
            }
        };
        let event = match msg {
            ToViewer::Frame { keyframe, data, .. } => Incoming::Frame { keyframe, data },
            ToViewer::Route { seconds_left } => Incoming::Route(seconds_left),
            ToViewer::Resized { width, height } => Incoming::Resized(width, height),
            ToViewer::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            },
            ToViewer::Audio { data, .. } => Incoming::Audio(data),
            ToViewer::Ended(why) | ToViewer::Refused(why) => Incoming::Ended(why),
            ToViewer::Granted { .. } => continue,
        };
        let ended = matches!(event, Incoming::Ended(_));
        if proxy.send_event((view, event)).is_err() || ended {
            return;
        }
    }
}

/// The windows, one a monitor, and the sound.
struct App {
    views: Vec<View>,
    /// The host's sound, playing (it comes with the first session).
    sound: Option<super::playback::Player>,
    /// Why the last session ended, when the host ended it.
    ended: Option<String>,
}

/// One monitor's session and window.
struct View {
    title: String,
    /// The picture's size, in pixels.
    size: (u32, u32),
    input: bool,
    /// Control was asked for (if `input` is false, the host couldn't take
    /// input).
    asked_control: bool,
    send: Sender,
    window: Option<Window>,
    layer: Option<Retained<AVSampleBufferDisplayLayer>>,
    format: Option<CFRetained<CMFormatDescription>>,
    /// The sequence and picture parameter sets the format was made from.
    parameter_sets: (Vec<u8>, Vec<u8>),
    /// The decoder lost its state: frames are skipped until a keyframe.
    wait_for_keyframe: bool,
    /// Through the relay: when the host ends the session.
    relay_ends: Option<Instant>,
    /// The session runs (its window wasn't closed, the host didn't end it).
    open: bool,
}

impl View {
    /// The window's title: the device (and monitor), and through the relay,
    /// the time left.
    fn retitle(&self) {
        let Some(window) = &self.window else { return };
        let title = match self.relay_ends {
            Some(ends) => {
                let left = ends.saturating_duration_since(Instant::now()).as_secs();
                format!(
                    "{} — Through the relay: ends in {}:{:02}",
                    self.title,
                    left / 60,
                    left % 60
                )
            }
            None => self.title.clone(),
        };
        let title = if self.asked_control && !self.input {
            format!("{title} — View only: that computer couldn't take input")
        } else {
            title
        };
        window.set_title(&title);
    }

    fn tell(&self, msg: &ToHost) {
        if let Ok(bytes) = wire::frame(msg) {
            let _ = (self.send)(&bytes);
        }
    }

    /// Opens the window, the `n`th, set off from the ones before it.
    fn open_window(&mut self, event_loop: &ActiveEventLoop, n: usize) -> Result<()> {
        let step = 40.0 * n as f64;
        let attrs = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(fit_window(event_loop.primary_monitor(), self.size))
            .with_position(winit::dpi::LogicalPosition::new(60.0 + step, 60.0 + step));
        let window = event_loop.create_window(attrs)?;
        let RawWindowHandle::AppKit(handle) = window.window_handle()?.as_raw() else {
            bail!("not an AppKit window");
        };
        let view: NonNull<NSView> = handle.ns_view.cast();
        // SAFETY: winit's content view, alive as long as the window, used
        // on the main thread (this is the event loop's thread).
        let view = unsafe { view.as_ref() };
        view.setWantsLayer(true);
        let root = view.layer().context("the view has no layer")?;
        // SAFETY: a new layer, set up on the main thread before it's shown;
        // the gravity is AVFoundation's own constant.
        let layer = unsafe {
            let layer = AVSampleBufferDisplayLayer::new();
            if let Some(gravity) = AVLayerVideoGravityResizeAspect {
                layer.setVideoGravity(gravity);
            }
            layer
        };
        layer.setFrame(root.bounds());
        layer.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        root.addSublayer(&layer);
        self.layer = Some(layer);
        self.window = Some(window);
        self.retitle();
        Ok(())
    }

    /// Closes the window (the session is over).
    fn close(&mut self) {
        self.open = false;
        self.layer = None;
        self.window = None;
    }

    /// One frame (Annex B) to the decoder.
    fn show(&mut self, keyframe: bool, data: &[u8]) {
        if self.wait_for_keyframe && !keyframe {
            return;
        }
        let Some(layer) = &self.layer else { return };
        // SAFETY: the layer's renderer, used on the main thread.
        let renderer = unsafe { layer.sampleBufferRenderer() };
        // SAFETY: the layer's own renderer, on the main thread.
        let stuck = unsafe {
            renderer.status() == AVQueuedSampleBufferRenderingStatus::Failed
                || renderer.requiresFlushToResumeDecoding()
        };
        if stuck {
            // SAFETY: as above.
            unsafe { renderer.flush() };
            self.format = None;
            self.wait_for_keyframe = true;
            self.tell(&ToHost::Keyframe);
            if !keyframe {
                return;
            }
        }
        let mut sps = None;
        let mut pps = None;
        let mut slices: Vec<&[u8]> = Vec::new();
        for nal in nal_units(data) {
            match nal.first().map(|b| b & 0x1F) {
                Some(7) => sps = Some(nal),
                Some(8) => pps = Some(nal),
                // Access unit delimiters, SEI: not needed to decode.
                Some(9) | Some(6) | None => {}
                Some(_) => slices.push(nal),
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && (self.format.is_none()
                || self.parameter_sets.0 != sps
                || self.parameter_sets.1 != pps)
        {
            match format_description(sps, pps) {
                Ok(f) => {
                    self.format = Some(f);
                    self.parameter_sets = (sps.to_vec(), pps.to_vec());
                }
                Err(e) => log::warn!("viewer: {e:#}"),
            }
        }
        let Some(format) = &self.format else {
            self.wait_for_keyframe = true;
            self.tell(&ToHost::Keyframe);
            return;
        };
        if slices.is_empty() {
            return;
        }
        match sample(format, &slices) {
            Ok(s) => {
                // SAFETY: a ready sample of the layer's format, on the main
                // thread.
                unsafe { renderer.enqueueSampleBuffer(&s) };
                if keyframe {
                    self.wait_for_keyframe = false;
                }
            }
            Err(e) => log::warn!("viewer: {e:#}"),
        }
    }

    /// Where the picture is in the window (it keeps its shape): origin and
    /// size, in physical pixels.
    fn picture_rect(&self, window: PhysicalSize<u32>) -> (f64, f64, f64, f64) {
        let (pw, ph) = (f64::from(self.size.0), f64::from(self.size.1));
        let (ww, wh) = (f64::from(window.width), f64::from(window.height));
        let scale = f64::min(ww / pw.max(1.0), wh / ph.max(1.0));
        let (w, h) = (pw * scale, ph * scale);
        ((ww - w) / 2.0, (wh - h) / 2.0, w, h)
    }

    fn pointer(&self, at: PhysicalPosition<f64>) {
        let Some(window) = &self.window else { return };
        let (x, y, w, h) = self.picture_rect(window.inner_size());
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.tell(&ToHost::Pointer {
            x: ((at.x - x) / w) as f32,
            y: ((at.y - y) / h) as f32,
        });
    }

    fn key(&self, key: PhysicalKey, down: bool) {
        let Some(code) = key.to_scancode() else {
            return;
        };
        let Some(usage) = u16::try_from(code)
            .ok()
            .and_then(remotesync_input::keymap::from_mac)
        else {
            return;
        };
        self.tell(&ToHost::Input(remotesync_input::Event::Key { usage, down }));
    }

    /// The window's input, for the host.
    fn input_event(&self, event: WindowEvent) {
        if !self.input {
            return;
        }
        match event {
            WindowEvent::Focused(false) => self.tell(&ToHost::ReleaseAll),
            WindowEvent::CursorMoved { position, .. } => self.pointer(position),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => remotesync_input::Button::Left,
                    MouseButton::Right => remotesync_input::Button::Right,
                    MouseButton::Middle => remotesync_input::Button::Middle,
                    MouseButton::Back => remotesync_input::Button::Back,
                    MouseButton::Forward => remotesync_input::Button::Forward,
                    MouseButton::Other(_) => return,
                };
                self.tell(&ToHost::Input(remotesync_input::Event::Button {
                    button,
                    down: state == ElementState::Pressed,
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // 120ths of a notch; a trackpad's pixels, about 16 a notch.
                let (dx, dy, trackpad) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0, false),
                    MouseScrollDelta::PixelDelta(p) => {
                        ((p.x * 7.5) as f32, (p.y * 7.5) as f32, true)
                    }
                };
                let (dx, dy) = (dx.round() as i32, dy.round() as i32);
                if dx != 0 || dy != 0 {
                    self.tell(&ToHost::Input(remotesync_input::Event::Wheel {
                        dx,
                        dy,
                        trackpad,
                    }));
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                self.key(event.physical_key, event.state == ElementState::Pressed);
            }
            _ => {}
        }
    }
}

impl App {
    /// Ends the viewer once no session runs.
    fn exit_if_done(&self, event_loop: &ActiveEventLoop) {
        if self.views.iter().all(|v| !v.open) {
            event_loop.exit();
        }
    }
}

impl ApplicationHandler<(usize, Incoming)> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        for (n, view) in self.views.iter_mut().enumerate() {
            if view.open
                && view.window.is_none()
                && let Err(e) = view.open_window(event_loop, n)
            {
                self.ended = Some(format!("couldn't open the window: {e:#}"));
                view.close();
            }
        }
        self.exit_if_done(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, (n, event): (usize, Incoming)) {
        let Some(view) = self.views.get_mut(n) else {
            return;
        };
        match event {
            Incoming::Frame { keyframe, data } => view.show(keyframe, &data),
            Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => {
                self.sound = super::playback::Player::new(codec, rate, channels, &config)
                    .map_err(|e| log::warn!("viewer: no sound: {e:#}"))
                    .ok();
            }
            Incoming::Audio(data) => {
                if let Some(p) = &mut self.sound {
                    p.play(&data);
                }
            }
            Incoming::Resized(width, height) => {
                view.size = (width, height);
                if let Some(w) = &view.window {
                    let _ = w.request_inner_size(fit_window(w.current_monitor(), view.size));
                }
            }
            Incoming::Route(left) => {
                view.relay_ends = left.map(|s| Instant::now() + Duration::from_secs(u64::from(s)));
                view.retitle();
            }
            Incoming::Ended(why) => {
                // Closed here already: nothing to say.
                if view.open {
                    self.ended = Some(why);
                    view.close();
                }
                self.exit_if_done(event_loop);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Through the relay, the titles count down each second.
        let mut counting = false;
        for view in self.views.iter().filter(|v| v.relay_ends.is_some()) {
            view.retitle();
            counting = true;
        }
        event_loop.set_control_flow(if counting {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1))
        } else {
            ControlFlow::Wait
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(view) = self
            .views
            .iter_mut()
            .find(|v| v.window.as_ref().is_some_and(|w| w.id() == id))
        else {
            return;
        };
        if let WindowEvent::CloseRequested = event {
            view.tell(&ToHost::End);
            view.close();
            self.exit_if_done(event_loop);
            return;
        }
        view.input_event(event);
    }
}

/// The window for a picture of `size`: at most 90% of the screen, the
/// picture's shape kept.
fn fit_window(
    monitor: Option<winit::monitor::MonitorHandle>,
    size: (u32, u32),
) -> LogicalSize<f64> {
    let (w, h) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let fit = monitor
        .map(|m| {
            let s = m.size().to_logical::<f64>(m.scale_factor());
            f64::min(1.0, f64::min(s.width * 0.9 / w, s.height * 0.9 / h))
        })
        .unwrap_or(1.0);
    LogicalSize::new(w * fit, h * fit)
}

/// The NAL units of an Annex B access unit, without their start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data.get(i..i + 3) == Some(&[0, 0, 1]) {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // A four-byte start code's leading zero belongs to it.
        while end > start && data.get(end - 1) == Some(&0) && starts.get(n + 1).is_some() {
            end -= 1;
        }
        if let Some(nal) = data.get(start..end)
            && !nal.is_empty()
        {
            out.push(nal);
        }
    }
    out
}

/// A format description for the stream, from its parameter sets.
fn format_description(sps: &[u8], pps: &[u8]) -> Result<CFRetained<CMFormatDescription>> {
    let sets = [
        NonNull::from(sps).cast::<u8>(),
        NonNull::from(pps).cast::<u8>(),
    ];
    let sizes = [sps.len(), pps.len()];
    let mut out: *const CMFormatDescription = std::ptr::null();
    // SAFETY: two parameter sets with their sizes, alive for the call; a
    // 4-byte length before each NAL unit, as `sample` writes them.
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            2,
            NonNull::from(&sets).cast(),
            NonNull::from(&sizes).cast(),
            4,
            NonNull::from(&mut out),
        )
    };
    if status != 0 {
        bail!("the stream's parameter sets weren't taken ({status})");
    }
    let out = NonNull::new(out.cast_mut()).ok_or_else(|| anyhow!("no format description"))?;
    // SAFETY: a created (+1) description, now owned here.
    Ok(unsafe { CFRetained::from_raw(out) })
}

/// A sample of NAL units (each with a 4-byte length), to be shown as soon
/// as it's decoded.
fn sample(format: &CMFormatDescription, nals: &[&[u8]]) -> Result<CFRetained<CMSampleBuffer>> {
    let mut avcc = Vec::new();
    for nal in nals {
        avcc.extend_from_slice(&u32::try_from(nal.len())?.to_be_bytes());
        avcc.extend_from_slice(nal);
    }
    let len = avcc.len();
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: a block of `len` bytes that Core Media allocates and owns.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            std::ptr::null_mut(),
            len,
            None,
            std::ptr::null(),
            0,
            len,
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        )
    };
    let block = NonNull::new(block).filter(|_| status == 0);
    let block = block.ok_or_else(|| anyhow!("no block buffer ({status})"))?;
    // SAFETY: created (+1), now owned here.
    let block = unsafe { CFRetained::from_raw(block) };
    // SAFETY: `avcc` holds `len` bytes, copied into the block's `len`.
    let status = unsafe {
        CMBlockBuffer::replace_data_bytes(NonNull::from(avcc.as_slice()).cast(), &block, 0, len)
    };
    if status != 0 {
        bail!("couldn't fill the block buffer ({status})");
    }
    let mut sample: *mut CMSampleBuffer = std::ptr::null_mut();
    let sizes = [len];
    // SAFETY: one sample of the whole block, of `format`; no timing (shown
    // at once, see below).
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            std::ptr::null(),
            1,
            sizes.as_ptr(),
            NonNull::from(&mut sample),
        )
    };
    let sample = NonNull::new(sample).filter(|_| status == 0);
    let sample = sample.ok_or_else(|| anyhow!("no sample buffer ({status})"))?;
    // SAFETY: created (+1), now owned here.
    let sample = unsafe { CFRetained::from_raw(sample) };
    // SAFETY: the sample's attachments, made on request: an array of one
    // mutable dictionary for its one sample. The key and the value are
    // Core Foundation constants.
    unsafe {
        if let Some(attachments) = sample.sample_attachments_array(true) {
            let attachments: &CFArray<CFMutableDictionary> = attachments.cast_unchecked();
            if let (Some(first), Some(yes)) = (attachments.get(0), kCFBooleanTrue) {
                let key: *const _ = kCMSampleAttachmentKey_DisplayImmediately;
                let value: *const _ = yes;
                CFMutableDictionary::set_value(Some(&first), key.cast(), value.cast());
            }
        }
    }
    Ok(sample)
}

/// The main screen's size in logical pixels (points), for a host that
/// makes a virtual display; (0, 0) if unknown.
pub fn screen_size() -> (u32, u32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return (0, 0);
    };
    match objc2_app_kit::NSScreen::mainScreen(mtm) {
        Some(screen) => {
            let size = screen.frame().size;
            (size.width.max(0.0) as u32, size.height.max(0.0) as u32)
        }
        None => (0, 0),
    }
}

/// Says `message` in a dialog (the viewer has no terminal when the app
/// starts it).
pub fn alert(title: &str, message: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.runModal();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_units_are_split_at_both_start_codes() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 1, 0x68, 3, // PPS
            0, 0, 0, 1, 0x65, 4, 0, 5, // IDR slice (a zero inside)
        ];
        let nals = nal_units(&au);
        assert_eq!(
            nals,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 0, 5][..]]
        );
    }
}
