//! Sharing a screen or a window during a call (the monorepo's
//! docs/proposals/remotesync/calls.md, "Sharing a Screen or a Window").
//!
//! The sharer picks a monitor or a window in the system's own picker, and
//! opens a stream of its own to the call's other device on [`SERVICE`]. On
//! it go remote desktop's viewer messages ([`crate::remote::wire`]): the
//! other device's viewer sends its `Hello`, and the sharer answers with the
//! picture's size, then encoded frames, size changes and the end. The other
//! device accepts the stream only during a call with that device, and parks
//! it for its app, which opens the viewer on it without input
//! (`remotesync view --share <id>`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_core::node::{Node, UiEvent};
use remotesync_core::service::relay::{self, Link};
use remotesync_core::service::{Flow, ServiceConn, Who};
use tokio::io::AsyncReadExt;

#[cfg(target_os = "linux")]
use crate::remote::capture::Picture;
#[cfg(target_os = "linux")]
use crate::remote::encode::Encoder;
use crate::remote::wire::{Codec, Hello};
#[cfg(target_os = "linux")]
use crate::remote::wire::{Monitor, ToHost, ToViewer, frame, read};

/// The share service.
pub const SERVICE: &str = "remotesync.share/1";

/// What offered streams of shares are called (see `relay::offer`).
const KIND: &str = "share";

/// How long a share waits for the other device's viewer.
const WAIT_FOR_VIEWER: Duration = Duration::from_secs(30);

/// The largest picture sent, frames per second at most, and the target
/// bitrate: enough for text.
const MAX_SIZE: (u32, u32) = (1920, 1080);
const FPS: u32 = 30;
const KBPS: u32 = 2_500;

/// Takes shares on `node`: from the other device of a call only, parked
/// for the user's app.
pub fn register(node: &Arc<Node>) {
    let ui = Arc::downgrade(node);
    node.register_service(SERVICE, Flow::Any, Who::Known, move |conn| {
        let ui = ui.clone();
        async move {
            let peer = conn.peer_name.clone();
            if let Err(e) = offered(ui, conn).await {
                log::info!("share: from {peer}: {e:#}");
            }
        }
    });
}

/// One incoming share: parked until the app's viewer takes it, the sharer
/// gives up, or [`WAIT_FOR_VIEWER`].
async fn offered(node: Weak<Node>, conn: ServiceConn) -> Result<()> {
    let ServiceConn {
        peer_id,
        peer_name,
        mut stream,
        ..
    } = conn;
    if !relay::with(super::KIND, super::SERVICE, &peer_id) {
        bail!("no call with this device runs");
    }
    let (id, mut claims) = relay::offer(KIND, &peer_id);
    log::info!("share: {peer_name} shares: remotesync view --share {id}");
    if let Some(n) = node.upgrade() {
        n.push_ui_event(UiEvent::IncomingShare {
            id,
            from: peer_name.clone(),
        });
    }
    let mut byte = [0u8; 1];
    let claim = tokio::select! {
        claim = claims.recv() => claim,
        // The sharer sends nothing before the viewer's hello: this is its end.
        _ = stream.read(&mut byte) => None,
        _ = tokio::time::sleep(WAIT_FOR_VIEWER) => None,
    };
    relay::withdraw(id);
    match claim {
        Some(c) => {
            let _ = c.send(stream);
        }
        None => log::info!("share: {peer_name}'s share was not viewed"),
    }
    Ok(())
}

/// A share in progress, from this device.
pub struct Sharing {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    stop: Arc<AtomicBool>,
}

impl Sharing {
    /// Stops sharing (its end is reported as it ends).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts sharing with `peer` (a device's name or ID), on a thread of its
/// own: the picker first, then the stream. `ended` is told why it ended
/// (empty when this side stopped it).
#[cfg(target_os = "linux")]
pub fn start(home: &Path, peer: &str, ended: Box<dyn FnOnce(String) + Send>) -> Result<Sharing> {
    let stop = Arc::new(AtomicBool::new(false));
    let (home, peer, halt) = (home.to_path_buf(), peer.to_string(), stop.clone());
    std::thread::Builder::new()
        .name("call-share".into())
        .spawn(move || {
            let why = match share(&home, &peer, &halt) {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            ended(why);
        })?;
    Ok(Sharing { stop })
}

/// Sharing is built on Linux first; the other systems' pickers follow.
#[cfg(not(target_os = "linux"))]
pub fn start(_home: &Path, _peer: &str, _ended: Box<dyn FnOnce(String) + Send>) -> Result<Sharing> {
    bail!("Sharing a screen is not yet supported on this system")
}

/// The share itself, until stopped or either side ends it.
#[cfg(target_os = "linux")]
fn share(home: &Path, peer: &str, stop: &Arc<AtomicBool>) -> Result<()> {
    let mut source = source::pick()?;
    let link = Arc::new(Link::open(home, peer, SERVICE).map_err(|e| {
        if format!("{e:#}").contains("No service") {
            anyhow!("The other device requires a newer RemoteSync to show shared screens")
        } else {
            e
        }
    })?);
    // The viewer's messages: its hello first, then until it ends.
    let (hello_tx, hello_rx) = mpsc::channel::<Hello>();
    {
        let (mut reader, halt) = (link.reader(), stop.clone());
        std::thread::Builder::new()
            .name("call-share-read".into())
            .spawn(move || {
                if let Ok(hello) = read::<Hello>(&mut reader) {
                    let _ = hello_tx.send(hello);
                    while let Ok(msg) = read::<ToHost>(&mut reader) {
                        if msg == ToHost::End {
                            break;
                        }
                    }
                }
                halt.store(true, Ordering::Relaxed);
            })?;
    }
    let mut waited = Duration::ZERO;
    let hello = loop {
        match hello_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(h) => break h,
            Err(mpsc::RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => {
                waited += Duration::from_millis(200);
                if waited > WAIT_FOR_VIEWER + Duration::from_secs(5) {
                    link.close();
                    bail!("The other device did not open the shared screen");
                }
            }
            _ => {
                link.close();
                return if stop.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(anyhow!("The other device did not accept the share"))
                };
            }
        }
    };
    if !hello.codecs.contains(&Codec::H264) {
        link.close();
        bail!("The other device does not decode H.264");
    }
    let sent = send_pictures(&link, source.as_mut(), stop);
    let why = match &sent {
        Ok(()) => STOPPED.to_string(),
        Err(e) => format!("{STOPPED}: {e:#}"),
    };
    if let Ok(bytes) = frame(&ToViewer::Ended(why)) {
        let _ = link.send(&bytes);
    }
    link.close();
    sent
}

#[cfg(target_os = "linux")]
/// The picture's size as sent: `size` within [`MAX_SIZE`], keeping its
/// shape, in even numbers (H.264's chroma).
fn sent_size(size: (u32, u32)) -> (u32, u32) {
    let (w, h) = (size.0.max(2), size.1.max(2));
    let scale = (f64::from(MAX_SIZE.0) / f64::from(w))
        .min(f64::from(MAX_SIZE.1) / f64::from(h))
        .min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

#[cfg(target_os = "linux")]
/// An encoder and the thread that sends its frames, until stopped.
struct Encoding {
    encoder: Arc<Encoder>,
    input: (u32, u32),
    halt: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl Encoding {
    fn start(link: &Arc<Link>, input: (u32, u32), stop: &Arc<AtomicBool>) -> Result<Encoding> {
        let output = sent_size(input);
        let encoder = Arc::new(Encoder::start(input, output, FPS, KBPS)?);
        let halt = Arc::new(AtomicBool::new(false));
        let (enc, link, own, all) = (encoder.clone(), link.clone(), halt.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("call-share-send".into())
            .spawn(move || {
                while !own.load(Ordering::Relaxed) && !all.load(Ordering::Relaxed) {
                    let frame_sent = match enc.next(Duration::from_millis(100)) {
                        Ok(Some(f)) => frame(&ToViewer::Frame {
                            micros: f.micros,
                            keyframe: f.keyframe,
                            data: f.data,
                        })
                        .and_then(|bytes| Ok(link.send(&bytes)?)),
                        Ok(None) => Ok(()),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = frame_sent {
                        log::info!("share: {e:#}");
                        all.store(true, Ordering::Relaxed);
                    }
                }
            })?;
        Ok(Encoding {
            encoder,
            input,
            halt,
            thread: Some(thread),
        })
    }

    fn finish(mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(target_os = "linux")]
/// The source's pictures, encoded, to the viewer: its size first, and a new
/// encoder whenever the picture's size changes (a window resized).
fn send_pictures(
    link: &Arc<Link>,
    source: &mut dyn source::Source,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let first = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some(p) = source.next(Duration::from_millis(200))? {
            break p;
        }
    };
    let (picture, size) = first;
    let (width, height) = sent_size(size);
    link.send(&frame(&ToViewer::Granted {
        codec: Codec::H264,
        width,
        height,
        input: false,
        platform: std::env::consts::OS.into(),
        monitor: 0,
        monitors: vec![Monitor {
            name: "Shared".into(),
            width,
            height,
            primary: true,
        }],
        live: false,
    })?)?;
    let mut encoding = Encoding::start(link, size, stop)?;
    encoding.encoder.push(picture)?;
    while !stop.load(Ordering::Relaxed) {
        let Some((picture, size)) = source.next(Duration::from_millis(200))? else {
            continue;
        };
        if size != encoding.input {
            encoding.finish();
            let (width, height) = sent_size(size);
            link.send(&frame(&ToViewer::Resized { width, height })?)?;
            encoding = Encoding::start(link, size, stop)?;
        }
        encoding.encoder.push(picture)?;
    }
    encoding.finish();
    Ok(())
}

/// The viewer of a share from the call's other device: the parked stream
/// `id`, taken once (a share is not reconnected).
pub fn viewer_connection(home: &Path, id: u64) -> Result<crate::remote::ViewerConnect> {
    let link = Arc::new(Link::take(home, id).context("the share")?);
    let once = Arc::new(Mutex::new(Some(link)));
    Ok(Arc::new(move || {
        let link = once
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| anyhow!("the share ended"))?;
        let sender = link.clone();
        Ok(crate::remote::ViewerConnection {
            reader: Box::new(link.reader()),
            send: Arc::new(move |bytes: &[u8]| sender.send(bytes)),
        })
    }))
}

/// What the sharer says when it stops on purpose (its viewer's window then
/// closes without a word).
const STOPPED: &str = "Sharing stopped";

/// Whether a share's viewer ended without anything to tell its user: the
/// sharer stopped, or the share's stream ended with the call.
pub fn ended_quietly(why: &str) -> bool {
    why == STOPPED || why.contains("the share ended")
}

/// What the viewer of a share asks for.
pub fn viewer_hello() -> Hello {
    Hello {
        codecs: vec![Codec::H264],
        max_width: MAX_SIZE.0,
        max_height: MAX_SIZE.1,
        fps: FPS,
        kbps: KBPS,
        control: false,
        audio: Vec::new(),
        display: (0, 0),
        monitor: None,
        audio_kbps: 0,
    }
}

#[cfg(target_os = "linux")]
/// Each system's picker and capture, behind the same names.
mod source {
    use std::time::Duration;

    use anyhow::Result;

    use super::Picture;

    /// Pictures of what was picked, as they change, with their size.
    pub trait Source: Send {
        /// The next picture, waiting at most `wait`.
        fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>>;
    }

    pub use linux::pick;

    mod linux {
        use std::os::fd::{AsRawFd, OwnedFd};
        use std::time::Duration;

        use anyhow::{Context, Result, anyhow, bail};
        use ashpd::desktop::PersistMode;
        use ashpd::desktop::screencast::{
            CursorMode, Screencast, SelectSourcesOptions, SourceType,
        };
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;

        use super::{Picture, Source};

        /// A GStreamer pipeline's BGRx pictures, and what keeps its source
        /// open (the portal's session and its PipeWire connection).
        struct Pipeline {
            pipeline: gst::Pipeline,
            sink: gst_app::AppSink,
            _portal: Option<Portal>,
        }

        /// The portal's side of a share, kept while it runs.
        struct Portal {
            _fd: OwnedFd,
            _session: ashpd::desktop::Session<Screencast>,
            _proxy: Screencast,
            _rt: tokio::runtime::Runtime,
        }

        impl Drop for Pipeline {
            fn drop(&mut self) {
                let _ = self.pipeline.set_state(gst::State::Null);
            }
        }

        impl Source for Pipeline {
            fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
                if let Some(bus) = self.pipeline.bus()
                    && let Some(msg) =
                        bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
                {
                    match msg.view() {
                        gst::MessageView::Error(e) => bail!("the capture failed: {}", e.error()),
                        _ => bail!("the shared window or monitor is gone"),
                    }
                }
                let nanos = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX);
                let Some(sample) = self
                    .sink
                    .try_pull_sample(gst::ClockTime::from_nseconds(nanos))
                else {
                    return Ok(None);
                };
                let caps = sample.caps().context("a picture without caps")?;
                let info = gstreamer_video::VideoInfo::from_caps(caps)?;
                let (w, h) = (info.width(), info.height());
                let buffer = sample.buffer().context("a sample without a picture")?;
                let map = buffer.map_readable()?;
                let stride = usize::try_from(*info.stride().first().unwrap_or(&0))?;
                let row = usize::try_from(w)? * 4;
                let rows = usize::try_from(h)?;
                // Packed as the encoder takes it, whatever the stride.
                let mut bgrx = Vec::with_capacity(row * rows);
                for r in 0..rows {
                    let start = r * stride;
                    let line = map
                        .get(start..start + row)
                        .ok_or_else(|| anyhow!("a picture shorter than its size"))?;
                    bgrx.extend_from_slice(line);
                }
                Ok(Some((bgrx, (w, h))))
            }
        }

        fn launch(description: &str, portal: Option<Portal>) -> Result<Box<dyn Source>> {
            gst::init()?;
            let pipeline = gst::parse::launch(description)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow!("not a pipeline"))?;
            let sink = pipeline
                .by_name("sink")
                .context("no sink")?
                .downcast::<gst_app::AppSink>()
                .map_err(|_| anyhow!("not an appsink"))?;
            pipeline.set_state(gst::State::Playing)?;
            Ok(Box::new(Pipeline {
                pipeline,
                sink,
                _portal: portal,
            }))
        }

        const TAIL: &str = "videoconvert ! video/x-raw,format=BGRx \
             ! appsink name=sink max-buffers=2 drop=true sync=false";

        /// The ScreenCast portal's picker, then its PipeWire stream;
        /// `REMOTESYNC_SHARE_TEST=1`: a test picture instead, without the
        /// picker.
        pub fn pick() -> Result<Box<dyn Source>> {
            if std::env::var_os("REMOTESYNC_SHARE_TEST").is_some() {
                return launch(
                    &format!(
                        "videotestsrc is-live=true pattern=ball \
                         ! video/x-raw,width=1280,height=720,framerate=30/1 ! {TAIL}"
                    ),
                    None,
                );
            }
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let (proxy, session, node, fd) = rt
                .block_on(async {
                    let proxy = Screencast::new().await?;
                    let session = proxy.create_session(Default::default()).await?;
                    proxy
                        .select_sources(
                            &session,
                            SelectSourcesOptions::default()
                                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                                .set_cursor_mode(CursorMode::EMBEDDED)
                                .set_multiple(false)
                                .set_persist_mode(PersistMode::DoNot),
                        )
                        .await?
                        .response()?;
                    let streams = proxy
                        .start(&session, None, Default::default())
                        .await?
                        .response()?;
                    let node = streams
                        .streams()
                        .first()
                        .map(|s| s.pipe_wire_node_id())
                        .ok_or_else(|| anyhow!("nothing was picked"))?;
                    let fd = proxy
                        .open_pipe_wire_remote(&session, Default::default())
                        .await?;
                    anyhow::Ok((proxy, session, node, fd))
                })
                .map_err(|e| {
                    if format!("{e:#}").contains("Cancelled") {
                        anyhow!("Sharing was cancelled")
                    } else {
                        e.context("the screen-sharing portal")
                    }
                })?;
            let description = format!(
                "pipewiresrc fd={} path={node} do-timestamp=true keepalive-time=1000 ! {TAIL}",
                fd.as_raw_fd()
            );
            launch(
                &description,
                Some(Portal {
                    _fd: fd,
                    _session: session,
                    _proxy: proxy,
                    _rt: rt,
                }),
            )
        }
    }
}

#[cfg(target_os = "linux")]
#[cfg(test)]
mod tests {
    use super::*;

    /// Large pictures fit within the limit, in even sizes, keeping their
    /// shape; small ones are kept.
    #[test]
    fn pictures_fit_the_limit() {
        assert_eq!(sent_size((3840, 2160)), (1920, 1080));
        assert_eq!(sent_size((2560, 1600)), (1728, 1080));
        assert_eq!(sent_size((801, 601)), (800, 600));
        assert_eq!(sent_size((0, 0)), (2, 2));
    }
}
