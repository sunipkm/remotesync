//! Keeps the OS from throttling RemoteSync while a transfer runs.
//!
//! macOS "App Nap" slows down apps whose windows are hidden or covered
//! (timer coalescing, lowered CPU and I/O priority), which is exactly the
//! state a tray app is in while it receives files. Download managers
//! hold an `NSProcessInfo` activity for the duration of a transfer to
//! opt out; this does the same, and also keeps the machine from idle-
//! sleeping mid-transfer. A no-op on other platforms.

pub struct Activity {
    #[cfg(target_os = "macos")]
    token:
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
}

// The activity token is an immutable, thread-safe Foundation object;
// ending it from any thread is fine.
unsafe impl Send for Activity {}
unsafe impl Sync for Activity {}

impl Activity {
    pub fn begin(reason: &str) -> Activity {
        #[cfg(target_os = "macos")]
        {
            use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
            let token = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiated,
                &NSString::from_str(reason),
            );
            Activity { token }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            Activity {}
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            objc2_foundation::NSProcessInfo::processInfo().endActivity(&self.token);
        }
    }
}
