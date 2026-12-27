//! Enrollment keys: `rsk_<id>_<secret>`, for signing in a device without a
//! browser. The device that creates one makes the secret and sends the
//! server only [`hash`] of it, so the key exists only where it's shown;
//! the server spends it on the first device that signs in with it.

/// The shortest name a key may have (names are unique among an account's
/// live keys, ignoring case).
pub const NAME_MIN: usize = 6;
pub const NAME_MAX: usize = 64;

/// What the server keeps of a secret.
pub fn hash(secret: &str) -> String {
    blake3::hash(secret.as_bytes()).to_hex().to_string()
}

/// A key's ID: 8 lowercase hex digits.
pub fn valid_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A hash as [`hash`] makes it.
pub fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `rsk_<id>_<secret>` -> (id, secret).
pub fn parse(key: &str) -> Option<(&str, &str)> {
    let (id, secret) = key.trim().strip_prefix("rsk_")?.split_once('_')?;
    (valid_id(id) && !secret.is_empty()).then_some((id, secret))
}

/// How people tell keys apart: the ID as `1F2E-3D4C` (it's not secret).
pub fn fingerprint(id: &str) -> String {
    let up = id.to_ascii_uppercase();
    match (up.len(), up.get(..4), up.get(4..)) {
        (8, Some(a), Some(b)) => format!("{a}-{b}"),
        _ => up,
    }
}

/// A fingerprint or ID as typed (`1F2E-3D4C`, `1f2e3d4c`) -> the ID.
pub fn id_from(typed: &str) -> String {
    typed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// A key's name as kept: trimmed, without control characters, at most
/// [`NAME_MAX`]; refused if shorter than [`NAME_MIN`].
pub fn name(raw: &str) -> Result<String, String> {
    let n: String = raw.chars().filter(|c| !c.is_control()).collect();
    let n: String = n.trim().chars().take(NAME_MAX).collect();
    if n.chars().count() < NAME_MIN {
        return Err(format!(
            "A device name requires at least {NAME_MIN} characters"
        ));
    }
    Ok(n)
}

/// Whether `name` is already one of `names` (ignoring case).
pub fn name_taken<'a>(name: &str, mut names: impl Iterator<Item = &'a str>) -> bool {
    let name = name.to_lowercase();
    names.any(|n| n.to_lowercase() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_names_and_fingerprints() {
        assert_eq!(parse("rsk_1f2e3d4c_abc"), Some(("1f2e3d4c", "abc")));
        assert_eq!(parse(" rsk_1f2e3d4c_abc\n"), Some(("1f2e3d4c", "abc")));
        assert_eq!(parse("rsk_1F2E3D4C_abc"), None, "IDs are lowercase");
        assert_eq!(parse("rsk_1f2e_abc"), None);
        assert_eq!(parse("rsk_1f2e3d4c_"), None);
        assert_eq!(fingerprint("1f2e3d4c"), "1F2E-3D4C");
        assert_eq!(id_from("1F2E-3D4C"), "1f2e3d4c");
        assert_eq!(fingerprint("é€é"), "é€é", "not an ID: as is, no crash");
        assert!(valid_hash(&hash("x")) && !valid_hash("abc"));

        assert_eq!(name("  lab-nas01 \n").unwrap(), "lab-nas01");
        assert!(name("nas").is_err(), "too short");
        assert!(
            name("  ab  \u{7}  ").is_err(),
            "control characters and spaces don't count"
        );
        assert_eq!(name(&"x".repeat(100)).unwrap().len(), NAME_MAX);
        assert!(name_taken("Lab-NAS01", ["lab-nas01", "other"].into_iter()));
        assert!(!name_taken("lab-nas02", ["lab-nas01"].into_iter()));
    }
}
