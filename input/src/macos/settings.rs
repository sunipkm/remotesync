//! The user's settings of macOS that input follows.

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFTypeRef};
use core_foundation_sys::number::CFBooleanGetTypeID;
use core_foundation_sys::preferences::{CFPreferencesCopyAppValue, kCFPreferencesAnyApplication};

/// A number from the user's global preferences (e.g. key repeat).
pub(super) fn pref_int(key: &str) -> Option<i64> {
    use core_foundation::number::CFNumber;
    use core_foundation_sys::number::CFNumberGetTypeID;
    unsafe {
        let key = CFString::new(key);
        let v: CFTypeRef =
            CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), kCFPreferencesAnyApplication);
        if v.is_null() {
            return None;
        }
        if CFGetTypeID(v) != CFNumberGetTypeID() {
            CFRelease(v);
            return None;
        }
        CFNumber::wrap_under_create_rule(v as _).to_i64()
    }
}

/// Whether macOS inverts scrolling ("natural scrolling"; on unless turned
/// off). Captured scrolling is turned back to the device's own direction.
pub(super) fn system_natural_scrolling() -> bool {
    unsafe {
        let key = CFString::new("com.apple.swipescrolldirection");
        let v: CFTypeRef =
            CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), kCFPreferencesAnyApplication);
        if v.is_null() {
            return true;
        }
        let natural = if CFGetTypeID(v) == CFBooleanGetTypeID() {
            bool::from(CFBoolean::wrap_under_get_rule(v as _))
        } else {
            true
        };
        CFRelease(v);
        natural
    }
}
