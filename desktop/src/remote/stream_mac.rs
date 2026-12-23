//! ScreenCaptureKit, for the host on macOS: the permission it needs, the
//! displays, and a running stream whose samples go to a function
//! (`super::capture` takes pictures from one, `super::audio` sound).

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamErrorCode, SCStreamOutput, SCStreamOutputType,
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

/// How long ScreenCaptureKit gets to answer.
const ANSWER: Duration = Duration::from_secs(10);

/// Whether macOS lets this app capture the screen.
fn may_capture() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Whether macOS lets this app capture the screen and control it.
pub fn permitted() -> bool {
    // SAFETY: a plain query.
    may_capture() && unsafe { AXIsProcessTrusted() } != 0
}

/// Asks for the permissions [`permitted`] checks (macOS shows its prompts,
/// or lists the app in System Settings).
pub fn request_permission() {
    if !may_capture() {
        // A permission given to another build of this app stays listed and
        // doesn't count: cleared first (as for Accessibility, in
        // remotesync-input).
        if let Some(id) = NSBundle::mainBundle().bundleIdentifier() {
            let _ = std::process::Command::new("/usr/bin/tccutil")
                .args(["reset", "ScreenCapture", &id.to_string()])
                .status();
        }
        CGRequestScreenCaptureAccess();
    }
    // SAFETY: a plain query.
    if unsafe { AXIsProcessTrusted() } == 0
        && let Ok(desktop) = remotesync_input::open()
    {
        desktop.request_access();
    }
}

pub(crate) fn message(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

/// Something to hand from ScreenCaptureKit's threads to ours.
struct Handed<T>(T);

// SAFETY: used for ScreenCaptureKit's immutable content objects only, whose
// reference counts are atomic and which any thread may read.
unsafe impl<T> Send for Handed<T> {}

/// The displays that can be captured, in the order of their IDs (the same
/// each time).
pub fn displays() -> Result<Vec<Retained<SCDisplay>>> {
    if !may_capture() {
        bail!(
            "this Mac does not permit RemoteSync to record its screen: allow it on the Mac, in \
             RemoteSync's Settings → Remote Desktop, then restart RemoteSync there"
        );
    }
    let (tx, answer) = mpsc::channel();
    let done = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: valid or null for the call; the content is retained.
            let found = unsafe {
                match Retained::retain(content) {
                    Some(c) => Ok(Handed(c)),
                    None => Err(error.as_ref().map(message).unwrap_or_default()),
                }
            };
            let _ = tx.send(found);
        },
    );
    // SAFETY: the block is copied, and only sends its answer.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&done) };
    let Handed(content) = answer
        .recv_timeout(ANSWER)
        .context("macOS did not list the displays")?
        .map_err(|e| anyhow!("the displays: {e}"))?;
    // SAFETY: plain properties.
    let mut all = unsafe { content.displays() }.to_vec();
    // SAFETY: as above.
    all.sort_by_key(|d| unsafe { d.displayID() });
    if all.is_empty() {
        bail!("this Mac has no display turned on");
    }
    Ok(all)
}

type OnSample = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;
type Stopped = Arc<Mutex<Option<String>>>;

struct Ivars {
    on_sample: OnSample,
    stopped: Stopped,
    by_user: Arc<std::sync::atomic::AtomicBool>,
}

define_class!(
    // SAFETY: NSObject has no requirements for its subclasses, and this
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[name = "RemoteSyncStreamOutput"]
    #[ivars = Ivars]
    struct Output;

    // SAFETY: nothing to uphold.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the signature is the protocol's.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            _kind: SCStreamOutputType,
        ) {
            (self.ivars().on_sample)(sample);
        }
    }

    // SAFETY: as above.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            // The system's own control stopped it (a share's picker offers one).
            if error.code() == SCStreamErrorCode::UserStopped.0 {
                self.ivars()
                    .by_user
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let mut why = self
                .ivars()
                .stopped
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *why = Some(message(error));
        }
    }
);

/// A running stream; it stops when dropped.
pub struct Stream {
    stream: Retained<SCStream>,
    /// The stream doesn't keep it.
    _output: Retained<Output>,
    stopped: Stopped,
    by_user: Arc<std::sync::atomic::AtomicBool>,
}

// SAFETY: ScreenCaptureKit's streams may be started and stopped from any
// thread, and the output's state is Send and Sync.
unsafe impl Send for Stream {}

impl Stream {
    /// Captures `display` as `configuration` says; each sample of `kind`
    /// goes to `on_sample`, on a queue of the stream's.
    pub fn start(
        display: &SCDisplay,
        configuration: &SCStreamConfiguration,
        kind: SCStreamOutputType,
        on_sample: impl Fn(&CMSampleBuffer) + Send + Sync + 'static,
    ) -> Result<Stream> {
        // SAFETY: a new filter of a display ScreenCaptureKit listed.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            )
        };
        Stream::start_filter(&filter, configuration, kind, on_sample)
    }

    /// Captures what `filter` selects (a display, a window, an application,
    /// as the system's picker chose), as [`Stream::start`] does.
    pub fn start_filter(
        filter: &SCContentFilter,
        configuration: &SCStreamConfiguration,
        kind: SCStreamOutputType,
        on_sample: impl Fn(&CMSampleBuffer) + Send + Sync + 'static,
    ) -> Result<Stream> {
        let stopped = Stopped::default();
        let by_user = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let output = Output::alloc().set_ivars(Ivars {
            on_sample: Box::new(on_sample),
            stopped: stopped.clone(),
            by_user: by_user.clone(),
        });
        // SAFETY: NSObject's initializer.
        let output: Retained<Output> = unsafe { msg_send![super(output), init] };
        let queue = DispatchQueue::new("remotesync.capture", None);
        // SAFETY: new objects, configured before they're shared; the output
        // outlives the stream (both are kept, or dropped here together).
        let stream = unsafe {
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                configuration,
                Some(ProtocolObject::from_ref(&*output)),
            );
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    kind,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("capture: {}", message(&e)))?;
            stream
        };
        let (tx, answer) = mpsc::channel();
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: valid or null for the call.
            let _ = tx.send(unsafe { error.as_ref() }.map(message));
        });
        // SAFETY: the block is copied, and only sends its answer.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        let stream = Stream {
            stream,
            _output: output,
            stopped,
            by_user,
        };
        match answer
            .recv_timeout(ANSWER)
            .context("macOS did not start capturing")?
        {
            None => Ok(stream),
            Some(e) => bail!("capture: {e}"),
        }
    }

    /// Whether the user stopped the stream with the system's own control.
    pub fn stopped_by_user(&self) -> bool {
        self.by_user.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Why macOS stopped the stream, once it has.
    pub fn stopped(&self) -> Option<String> {
        self.stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Waited for: no sample comes to an output that is gone.
        let (tx, done) = mpsc::channel();
        let stopped = RcBlock::new(move |_error: *mut NSError| {
            let _ = tx.send(());
        });
        // SAFETY: the block is copied, and only sends.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&stopped)) };
        let _ = done.recv_timeout(Duration::from_secs(2));
    }
}
