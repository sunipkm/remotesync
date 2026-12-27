//! ScreenCaptureKit: the system's picker, and a stream of what was picked.

use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send};
use objc2_core_graphics::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
use objc2_core_media::CMTime;
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCContentSharingPicker, SCContentSharingPickerConfiguration,
    SCContentSharingPickerMode, SCContentSharingPickerObserver, SCShareableContentStyle, SCStream,
    SCStreamConfiguration, SCStreamOutputType,
};

use super::{Picture, Source};
use crate::remote::stream_mac::{Stream, message};

/// How long the picker waits for the user.
const PICKING: Duration = Duration::from_secs(300);

/// What the user picked, from the main thread to the share's.
struct Picked(Retained<SCContentFilter>);
// SAFETY: the picker's filter is not changed after it gave it.
unsafe impl Send for Picked {}

type Answer = Mutex<Option<mpsc::Sender<Result<Picked, String>>>>;

struct Ivars {
    answer: Answer,
}

define_class!(
    // SAFETY: NSObject has no requirements for its subclasses, and
    // this implements no Drop.
    #[unsafe(super(NSObject))]
    #[name = "RemoteSyncSharePicker"]
    #[ivars = Ivars]
    struct Observer;

    // SAFETY: nothing to uphold.
    unsafe impl NSObjectProtocol for Observer {}

    // SAFETY: the signatures are the protocol's.
    unsafe impl SCContentSharingPickerObserver for Observer {
        #[unsafe(method(contentSharingPicker:didCancelForStream:))]
        unsafe fn did_cancel(&self, _picker: &SCContentSharingPicker, _stream: Option<&SCStream>) {
            self.say(Err("Sharing was cancelled".into()));
        }

        #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
        unsafe fn did_update(
            &self,
            _picker: &SCContentSharingPicker,
            filter: &SCContentFilter,
            _stream: Option<&SCStream>,
        ) {
            self.say(Ok(Picked(filter.retain())));
        }

        #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
        unsafe fn did_fail(&self, error: &NSError) {
            self.say(Err(format!("the picker did not start: {}", message(error))));
        }
    }
);

impl Observer {
    /// The first answer goes to the share; later ones are dropped.
    fn say(&self, answer: Result<Picked, String>) {
        if let Some(tx) = self
            .ivars()
            .answer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(answer);
        }
    }
}

/// The observer, moved between the main thread and the share's.
struct OnMain(Retained<Observer>);
// SAFETY: the observer is only used on the main thread (where it is
// made, added, removed and released), and its state is behind a lock.
unsafe impl Send for OnMain {}

/// The observer, kept while the picker is active; removed and
/// released on the main thread when dropped.
struct Kept(Option<OnMain>);

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(observer) = self.0.take() {
            dispatch2::run_on_main(move |_| {
                // SAFETY: the shared picker, on the main thread.
                unsafe {
                    let picker = SCContentSharingPicker::sharedPicker();
                    picker.removeObserver(ProtocolObject::from_ref(&*observer.0));
                    picker.setActive(false);
                }
                drop(observer);
            });
        }
    }
}

/// The newest picture, and how many have come.
type Newest = Arc<(Mutex<(Option<Picture>, u64)>, Condvar)>;

/// The picked window, application or display, captured.
struct Picker {
    stream: Stream,
    newest: Newest,
    seen: u64,
    size: (u32, u32),
    screen: Option<super::super::Screen>,
    _kept: Kept,
}

impl Source for Picker {
    fn finished(&self) -> bool {
        self.stream.stopped_by_user()
    }

    fn screen(&self) -> Option<super::super::Screen> {
        self.screen
    }

    fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
        if self.stream.stopped_by_user() {
            return Ok(None);
        }
        if let Some(why) = self.stream.stopped() {
            bail!("macOS stopped the capture: {why}");
        }
        let (newest, came) = &*self.newest;
        let given = newest.lock().unwrap_or_else(|e| e.into_inner());
        let (given, _) = came
            .wait_timeout_while(given, wait, |(_, n)| *n == self.seen)
            .unwrap_or_else(|e| e.into_inner());
        if given.1 == self.seen {
            return Ok(None);
        }
        self.seen = given.1;
        Ok(given.0.clone().map(|p| (p, self.size)))
    }
}

/// The system's picker (macOS 14 and later), then a stream of what
/// was picked. The picker stays active while sharing, and is
/// deactivated when the share ends.
pub fn pick() -> Result<Box<dyn Source>> {
    let (tx, rx) = mpsc::channel();
    let kept = dispatch2::run_on_main(move |_| {
        let observer = Observer::alloc().set_ivars(Ivars {
            answer: Mutex::new(Some(tx)),
        });
        // SAFETY: NSObject's initializer.
        let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
        // SAFETY: the shared picker and a new configuration, on the
        // main thread; the observer is kept until it is removed.
        unsafe {
            let picker = SCContentSharingPicker::sharedPicker();
            let configuration = SCContentSharingPickerConfiguration::new();
            configuration.setAllowedPickerModes(
                SCContentSharingPickerMode::SingleWindow
                    | SCContentSharingPickerMode::SingleApplication
                    | SCContentSharingPickerMode::SingleDisplay,
            );
            picker.setDefaultConfiguration(&configuration);
            picker.addObserver(ProtocolObject::from_ref(&*observer));
            picker.setActive(true);
            picker.present();
        }
        Kept(Some(OnMain(observer)))
    });
    let picked = match rx.recv_timeout(PICKING) {
        Ok(Ok(p)) => p,
        Ok(Err(why)) => bail!("{why}"),
        Err(_) => bail!("Nothing was picked"),
    };
    // SAFETY: plain properties of the picker's filter.
    let (rect, scale, style) = unsafe {
        (
            picked.0.contentRect(),
            picked.0.pointPixelScale(),
            picked.0.style(),
        )
    };
    // A display, by its size in points (the pointer's units).
    let screen = (style == SCShareableContentStyle::Display).then(|| super::super::Screen {
        origin: None,
        size: (
            rect.size.width.max(0.0) as u32,
            rect.size.height.max(0.0) as u32,
        ),
    });
    let pixels = |points: f64| (points * f64::from(scale)).max(2.0) as u32;
    let size =
        super::super::pictures::sent_size((pixels(rect.size.width), pixels(rect.size.height)));
    // SAFETY: a new configuration, set up before it is used; the
    // matrix is Core Graphics' own constant.
    let configuration = unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(size.0 as usize);
        c.setHeight(size.1 as usize);
        c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        c.setMinimumFrameInterval(CMTime::new(1, 30));
        c.setQueueDepth(6);
        c.setShowsCursor(true);
        c
    };
    let newest = Newest::default();
    let to = newest.clone();
    let stream = Stream::start_filter(
        &picked.0,
        &configuration,
        SCStreamOutputType::Screen,
        move |sample| {
            // Samples without a picture say that nothing changed.
            // SAFETY: a valid sample, for the call.
            if let Some(picture) = unsafe { sample.image_buffer() } {
                let (newest, came) = &*to;
                let mut given = newest.lock().unwrap_or_else(|e| e.into_inner());
                given.0 = Some(Picture(picture));
                given.1 += 1;
                drop(given);
                came.notify_all();
            }
        },
    )
    .map_err(|e| anyhow!("{e:#}"))?;
    Ok(Box::new(Picker {
        stream,
        newest,
        seen: 0,
        size,
        screen,
        _kept: kept,
    }))
}
