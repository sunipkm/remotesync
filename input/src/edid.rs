//! A monitor's physical size from its EDID (what it says about itself).

/// The picture's width and height in millimetres, if the EDID tells
/// (projectors don't).
pub fn size_mm(edid: &[u8]) -> Option<(u32, u32)> {
    const HEADER: [u8; 8] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];
    if edid.get(..8)? != HEADER || edid.len() < 128 {
        return None;
    }
    let at = |i: usize| edid.get(i).map(|b| u32::from(*b));
    let (width, height) = (at(21)? * 10, at(22)? * 10);
    if width == 0 || height == 0 {
        return None;
    }
    // The preferred mode has the size in millimetres; some monitors put
    // an aspect ratio or another model's size there.
    let timing = at(54)? != 0 || at(55)? != 0;
    let (w, h) = (at(66)? | (at(68)? >> 4) << 8, at(67)? | (at(68)? & 15) << 8);
    if timing && w.abs_diff(width) <= 10 && h.abs_diff(height) <= 10 {
        return Some((w, h));
    }
    Some((width, height))
}

/// Where Windows keeps the EDID of the monitor with interface name `id`
/// (`\\\\?\\DISPLAY#GSM5B7F#5&1a2b&0&UID4352#{…}`), under the local machine.
#[cfg(any(windows, test))]
pub(crate) fn registry_key(id: &str) -> Option<String> {
    let mut parts = id.split('#');
    let (bus, model, instance) = (parts.next()?, parts.next()?, parts.next()?);
    (bus.to_ascii_uppercase().ends_with("DISPLAY") && !model.is_empty() && !instance.is_empty())
        .then(|| {
            format!(r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{model}\{instance}\Device Parameters")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edid(cm: (u8, u8), mm: (u32, u32)) -> Vec<u8> {
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        (e[21], e[22]) = cm;
        e[54] = 1;
        (e[66], e[67]) = (mm.0 as u8, mm.1 as u8);
        e[68] = ((mm.0 >> 8) << 4 | mm.1 >> 8) as u8;
        e
    }

    #[test]
    fn the_size_a_monitor_says() {
        // A 27-inch one, to the millimetre.
        assert_eq!(size_mm(&edid((60, 34), (597, 336))), Some((597, 336)));
        // The detailed size is an aspect ratio: the rounded one.
        assert_eq!(size_mm(&edid((60, 34), (16, 9))), Some((600, 340)));
        // A projector, something cut short, something else.
        assert_eq!(size_mm(&edid((0, 0), (597, 336))), None);
        assert_eq!(size_mm(&edid((60, 34), (597, 336))[..100]), None);
        assert_eq!(size_mm(&[1; 128]), None);
        assert_eq!(size_mm(&[]), None);
    }

    #[test]
    fn where_windows_keeps_it() {
        let id = r"\\?\DISPLAY#GSM5B7F#5&1a2b&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert_eq!(
            registry_key(id).as_deref(),
            Some(
                r"SYSTEM\CurrentControlSet\Enum\DISPLAY\GSM5B7F\5&1a2b&0&UID4352\Device Parameters"
            )
        );
        assert_eq!(registry_key(""), None);
        assert_eq!(registry_key(r"\\.\DISPLAY1"), None);
    }
}
