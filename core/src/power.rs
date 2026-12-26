//! Keeps the OS from throttling RemoteSync while a transfer runs, or while
//! a remote screen is shown.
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
    /// For a transfer: no App Nap, and no idle sleep until it ends.
    pub fn begin(reason: &str) -> Activity {
        #[cfg(target_os = "macos")]
        {
            Self::with(objc2_foundation::NSActivityOptions::UserInitiated, reason)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            Activity {}
        }
    }

    /// For a live picture (a remote screen): no App Nap, and the timers
    /// and threads kept on time, also while its window is covered or
    /// another app is in front. Without it, a covered viewer stops reading
    /// promptly, frames queue up behind it, and the picture lags until it
    /// has decoded them all. Idle sleep is still allowed.
    pub fn latency_critical(reason: &str) -> Activity {
        #[cfg(target_os = "macos")]
        {
            use objc2_foundation::NSActivityOptions;
            Self::with(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                    | NSActivityOptions::LatencyCritical,
                reason,
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            Activity {}
        }
    }

    #[cfg(target_os = "macos")]
    fn with(options: objc2_foundation::NSActivityOptions, reason: &str) -> Activity {
        use objc2_foundation::{NSProcessInfo, NSString};
        let token = NSProcessInfo::processInfo()
            .beginActivityWithOptions_reason(options, &NSString::from_str(reason));
        Activity { token }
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
