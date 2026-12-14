//! Physical keys: USB HID usages (keyboard page, what travels between
//! computers), Linux evdev codes (X11 keycodes are these plus 8; Wayland's
//! are these), macOS virtual key codes (`kVK_*`) and PC scan codes
//! (Windows, derived from evdev's). One row per key; a key a system doesn't
//! have is [`NONE`] there.

/// No such key on that system.
pub const NONE: u16 = 0xFFFF;

/// (HID usage, evdev code, macOS key code)
const KEYS: &[(u16, u16, u16)] = &[
    // Letters
    (0x04, 30, 0x00), // A
    (0x05, 48, 0x0B), // B
    (0x06, 46, 0x08), // C
    (0x07, 32, 0x02), // D
    (0x08, 18, 0x0E), // E
    (0x09, 33, 0x03), // F
    (0x0A, 34, 0x05), // G
    (0x0B, 35, 0x04), // H
    (0x0C, 23, 0x22), // I
    (0x0D, 36, 0x26), // J
    (0x0E, 37, 0x28), // K
    (0x0F, 38, 0x25), // L
    (0x10, 50, 0x2E), // M
    (0x11, 49, 0x2D), // N
    (0x12, 24, 0x1F), // O
    (0x13, 25, 0x23), // P
    (0x14, 16, 0x0C), // Q
    (0x15, 19, 0x0F), // R
    (0x16, 31, 0x01), // S
    (0x17, 20, 0x11), // T
    (0x18, 22, 0x20), // U
    (0x19, 47, 0x09), // V
    (0x1A, 17, 0x0D), // W
    (0x1B, 45, 0x07), // X
    (0x1C, 21, 0x10), // Y
    (0x1D, 44, 0x06), // Z
    // Digits
    (0x1E, 2, 0x12),  // 1
    (0x1F, 3, 0x13),  // 2
    (0x20, 4, 0x14),  // 3
    (0x21, 5, 0x15),  // 4
    (0x22, 6, 0x17),  // 5
    (0x23, 7, 0x16),  // 6
    (0x24, 8, 0x1A),  // 7
    (0x25, 9, 0x1C),  // 8
    (0x26, 10, 0x19), // 9
    (0x27, 11, 0x1D), // 0
    // Editing and punctuation
    (0x28, 28, 0x24), // Enter / Return
    (0x29, 1, 0x35),  // Escape
    (0x2A, 14, 0x33), // Backspace (macOS: Delete)
    (0x2B, 15, 0x30), // Tab
    (0x2C, 57, 0x31), // Space
    (0x2D, 12, 0x1B), // - _
    (0x2E, 13, 0x18), // = +
    (0x2F, 26, 0x21), // [ {
    (0x30, 27, 0x1E), // ] }
    (0x31, 43, 0x2A), // \ |
    (0x32, 43, NONE), // Non-US # ~ (evdev reports it as backslash)
    (0x33, 39, 0x29), // ; :
    (0x34, 40, 0x27), // ' "
    (0x35, 41, 0x32), // ` ~
    (0x36, 51, 0x2B), // , <
    (0x37, 52, 0x2F), // . >
    (0x38, 53, 0x2C), // / ?
    (0x39, 58, 0x39), // Caps Lock
    // Function keys
    (0x3A, 59, 0x7A),  // F1
    (0x3B, 60, 0x78),  // F2
    (0x3C, 61, 0x63),  // F3
    (0x3D, 62, 0x76),  // F4
    (0x3E, 63, 0x60),  // F5
    (0x3F, 64, 0x61),  // F6
    (0x40, 65, 0x62),  // F7
    (0x41, 66, 0x64),  // F8
    (0x42, 67, 0x65),  // F9
    (0x43, 68, 0x6D),  // F10
    (0x44, 87, 0x67),  // F11
    (0x45, 88, 0x6F),  // F12
    (0x68, 183, 0x69), // F13
    (0x69, 184, 0x6B), // F14
    (0x6A, 185, 0x71), // F15
    (0x6B, 186, 0x6A), // F16
    (0x6C, 187, 0x40), // F17
    (0x6D, 188, 0x4F), // F18
    (0x6E, 189, 0x50), // F19
    (0x6F, 190, 0x5A), // F20
    (0x70, 191, NONE), // F21
    (0x71, 192, NONE), // F22
    (0x72, 193, NONE), // F23
    (0x73, 194, NONE), // F24
    // Navigation
    (0x46, 99, NONE),  // Print Screen
    (0x47, 70, NONE),  // Scroll Lock
    (0x48, 119, NONE), // Pause
    (0x49, 110, 0x72), // Insert (macOS: Help)
    (0x4A, 102, 0x73), // Home
    (0x4B, 104, 0x74), // Page Up
    (0x4C, 111, 0x75), // Delete (macOS: Forward Delete)
    (0x4D, 107, 0x77), // End
    (0x4E, 109, 0x79), // Page Down
    (0x4F, 106, 0x7C), // Right
    (0x50, 105, 0x7B), // Left
    (0x51, 108, 0x7D), // Down
    (0x52, 103, 0x7E), // Up
    // Keypad
    (0x53, 69, 0x47),  // Num Lock (macOS: Clear)
    (0x54, 98, 0x4B),  // KP /
    (0x55, 55, 0x43),  // KP *
    (0x56, 74, 0x4E),  // KP -
    (0x57, 78, 0x45),  // KP +
    (0x58, 96, 0x4C),  // KP Enter
    (0x59, 79, 0x53),  // KP 1
    (0x5A, 80, 0x54),  // KP 2
    (0x5B, 81, 0x55),  // KP 3
    (0x5C, 75, 0x56),  // KP 4
    (0x5D, 76, 0x57),  // KP 5
    (0x5E, 77, 0x58),  // KP 6
    (0x5F, 71, 0x59),  // KP 7
    (0x60, 72, 0x5B),  // KP 8
    (0x61, 73, 0x5C),  // KP 9
    (0x62, 82, 0x52),  // KP 0
    (0x63, 83, 0x41),  // KP .
    (0x67, 117, 0x51), // KP =
    (0x85, 121, 0x5F), // KP , (JIS)
    // Other keys
    (0x64, 86, 0x0A),  // Non-US \ | (ISO, left of Z)
    (0x65, 127, 0x6E), // Menu / Application
    (0x66, 116, NONE), // Power
    (0x7F, 113, 0x4A), // Mute
    (0x80, 115, 0x48), // Volume Up
    (0x81, 114, 0x49), // Volume Down
    (0x87, 89, 0x5E),  // International1 (JIS Ro, _)
    (0x89, 124, 0x5D), // International3 (JIS Yen)
    (0x90, 122, 0x68), // LANG1 (Hangul / Kana)
    (0x91, 123, 0x66), // LANG2 (Hanja / Eisu)
    // Modifiers
    (0xE0, 29, 0x3B),  // Left Control
    (0xE1, 42, 0x38),  // Left Shift
    (0xE2, 56, 0x3A),  // Left Alt / Option
    (0xE3, 125, 0x37), // Left Super / Command
    (0xE4, 97, 0x3E),  // Right Control
    (0xE5, 54, 0x3C),  // Right Shift
    (0xE6, 100, 0x3D), // Right Alt / Option
    (0xE7, 126, 0x36), // Right Super / Command
];

/// The HID usage of the key with this evdev code.
pub fn from_evdev(code: u16) -> Option<u16> {
    // 43 is both backslash and Non-US #; it's backslash.
    KEYS.iter().find(|k| k.1 == code).map(|k| k.0)
}

pub fn to_evdev(usage: u16) -> Option<u16> {
    KEYS.iter()
        .find(|k| k.0 == usage)
        .map(|k| k.1)
        .filter(|&c| c != NONE)
}

/// The HID usage of the key with this macOS key code.
pub fn from_mac(code: u16) -> Option<u16> {
    KEYS.iter()
        .find(|k| k.2 == code && code != NONE)
        .map(|k| k.0)
}

pub fn to_mac(usage: u16) -> Option<u16> {
    KEYS.iter()
        .find(|k| k.0 == usage)
        .map(|k| k.2)
        .filter(|&c| c != NONE)
}

/// evdev codes whose PC (set 1) scan code differs from the code itself:
/// (evdev, scan code, extended with an E0 prefix). Besides these, evdev
/// codes 1 to 83 and 86 to 88 are their scan codes. Pause (E1 1D 45) has
/// none: Windows sends it by virtual key.
const PC_SCAN: &[(u16, u16, bool)] = &[
    (96, 0x1C, true),   // Keypad Enter
    (97, 0x1D, true),   // Right Control
    (98, 0x35, true),   // Keypad /
    (99, 0x37, true),   // Print Screen
    (100, 0x38, true),  // Right Alt
    (102, 0x47, true),  // Home
    (103, 0x48, true),  // Up
    (104, 0x49, true),  // Page Up
    (105, 0x4B, true),  // Left
    (106, 0x4D, true),  // Right
    (107, 0x4F, true),  // End
    (108, 0x50, true),  // Down
    (109, 0x51, true),  // Page Down
    (110, 0x52, true),  // Insert
    (111, 0x53, true),  // Delete
    (113, 0x20, true),  // Mute
    (114, 0x2E, true),  // Volume Down
    (115, 0x30, true),  // Volume Up
    (117, 0x59, false), // Keypad =
    (125, 0x5B, true),  // Left Super
    (126, 0x5C, true),  // Right Super
    (127, 0x5D, true),  // Menu
    (89, 0x73, false),  // International1 (Ro)
    (124, 0x7D, false), // International3 (Yen)
    (92, 0x79, false),  // Henkan
    (94, 0x7B, false),  // Muhenkan
    (93, 0x70, false),  // Katakana/Hiragana
    (183, 0x64, false), // F13
    (184, 0x65, false), // F14
    (185, 0x66, false), // F15
    (186, 0x67, false), // F16
    (187, 0x68, false), // F17
    (188, 0x69, false), // F18
    (189, 0x6A, false), // F19
    (190, 0x6B, false), // F20
    (191, 0x6C, false), // F21
    (192, 0x6D, false), // F22
    (193, 0x6E, false), // F23
    (194, 0x76, false), // F24
];

/// The PC scan code (Windows) of the key with this HID usage, and whether
/// it's an extended (E0) one.
pub fn to_pc_scan(usage: u16) -> Option<(u16, bool)> {
    let evdev = to_evdev(usage)?;
    if let Some(k) = PC_SCAN.iter().find(|k| k.0 == evdev) {
        return Some((k.1, k.2));
    }
    matches!(evdev, 1..=83 | 86..=88).then_some((evdev, false))
}

/// The HID usage of the key with this PC scan code (Windows).
pub fn from_pc_scan(scan: u16, extended: bool) -> Option<u16> {
    let evdev = match PC_SCAN.iter().find(|k| k.1 == scan && k.2 == extended) {
        Some(k) => k.0,
        None if !extended && matches!(scan, 1..=83 | 86..=88) => scan,
        // Keys some keyboards report as extended for no reason (the right
        // Shift, Keypad *).
        None if extended && matches!(scan, 1..=83 | 86..=88) => scan,
        None => return None,
    };
    from_evdev(evdev)
}

/// Modifier keys (HID usages 0xE0 to 0xE7).
pub fn is_modifier(usage: u16) -> bool {
    (0xE0..=0xE7).contains(&usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn usages_are_unique() {
        let mut seen = HashSet::new();
        for k in KEYS {
            assert!(seen.insert(k.0), "HID usage {:#x} twice", k.0);
        }
    }

    #[test]
    fn mac_codes_are_unique() {
        let mut seen = HashSet::new();
        for k in KEYS.iter().filter(|k| k.2 != NONE) {
            assert!(seen.insert(k.2), "macOS key code {:#x} twice", k.2);
        }
    }

    #[test]
    fn round_trips() {
        for &(usage, evdev, mac) in KEYS {
            if evdev != NONE && usage != 0x32 {
                assert_eq!(from_evdev(evdev), Some(usage), "evdev {evdev}");
            }
            if mac != NONE {
                assert_eq!(from_mac(mac), Some(usage), "mac {mac:#x}");
                assert_eq!(to_mac(usage), Some(mac));
            }
        }
        // A key macOS lacks.
        assert_eq!(to_mac(0x46), None);
        assert_eq!(to_evdev(0x04), Some(30));
    }

    #[test]
    fn pc_scan_codes() {
        assert_eq!(to_pc_scan(0x04), Some((0x1E, false))); // A
        assert_eq!(to_pc_scan(0x4F), Some((0x4D, true))); // Right arrow
        assert_eq!(to_pc_scan(0xE4), Some((0x1D, true))); // Right Control
        assert_eq!(to_pc_scan(0xE0), Some((0x1D, false))); // Left Control
        assert_eq!(from_pc_scan(0x1D, true), Some(0xE4));
        assert_eq!(from_pc_scan(0x1D, false), Some(0xE0));
        assert_eq!(from_pc_scan(0x36, true), Some(0xE5)); // Right Shift
        for &(usage, evdev, _) in KEYS {
            if evdev == NONE || usage == 0x32 {
                continue;
            }
            if let Some((scan, ext)) = to_pc_scan(usage) {
                assert_eq!(from_pc_scan(scan, ext), Some(usage), "usage {usage:#x}");
            }
        }
    }
}
