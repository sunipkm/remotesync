//! Device names: how they're compared, and how a collaborator's device is
//! written (`name@sponsor`).

/// A name as a host label: lowercase letters and digits, runs of anything
/// else one dash (`Sunip's Mac` → `sunip-s-mac`). Two names that give the
/// same label are the same name.
pub fn alias(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// `name@sponsor` (a collaborator's device) as its parts; `None` for a
/// plain name.
pub fn split(query: &str) -> Option<(&str, &str)> {
    query
        .rsplit_once('@')
        .filter(|(n, s)| !n.is_empty() && !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_compare_as_host_labels() {
        assert_eq!(alias("Sunip's Mac"), "sunip-s-mac");
        assert_eq!(alias("LAB-NAS01"), alias("lab nas01"));
        assert_eq!(split("nas@bob"), Some(("nas", "bob")));
        assert_eq!(split("nas"), None);
        assert_eq!(split("@bob"), None);
    }
}
