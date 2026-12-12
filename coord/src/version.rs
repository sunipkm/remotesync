//! Protocol versions, `MAJOR.MINOR`, independent of the app's and the
//! server's release versions (see docs/PROTOCOL.md).
//!
//! - A **minor** version only adds: a new message kind or an optional
//!   field. Sides with the same major always talk; the newer one can tell
//!   from the other's version what it may use, and an older side answers
//!   what it doesn't know with a defined refusal.
//! - A **major** version breaks: sides talk only if they share a major. Each
//!   speaks a window of majors, `min_major..=current.major`, and they use
//!   the newest major both speak.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
}

impl Version {
    pub const fn new(major: u32, minor: u32) -> Version {
        Version { major, minor }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl FromStr for Version {
    type Err = String;
    fn from_str(s: &str) -> Result<Version, String> {
        let bad = || format!("not a protocol version: “{s}” (MAJOR.MINOR)");
        let (major, minor) = s.trim().split_once('.').ok_or_else(bad)?;
        Ok(Version {
            major: major.parse().map_err(|_| bad())?,
            minor: minor.parse().map_err(|_| bad())?,
        })
    }
}

/// As text, `"1.0"`: readable in JSON, and the same in every format.
impl Serialize for Version {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Version, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// What one side speaks: its newest version, and the oldest major it
/// still speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub current: Version,
    pub min_major: u32,
}

/// Why two sides share no major version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    /// The other side only speaks majors older than ours.
    TheyAreOlder,
    /// The other side only speaks majors newer than ours.
    TheyAreNewer,
}

impl Window {
    /// The version both sides use: the newest major both speak, with the
    /// smaller minor when both are at that major (otherwise the older side's
    /// minor of it isn't known: 0, nothing beyond the major's start).
    pub fn agree(self, theirs: Window) -> Result<Version, Mismatch> {
        if theirs.current.major < self.min_major {
            return Err(Mismatch::TheyAreOlder);
        }
        if theirs.min_major > self.current.major {
            return Err(Mismatch::TheyAreNewer);
        }
        let major = self.current.major.min(theirs.current.major);
        let minor = if self.current.major == major && theirs.current.major == major {
            self.current.minor.min(theirs.current.minor)
        } else {
            0
        };
        Ok(Version { major, minor })
    }

    /// The majors spoken, newest first.
    pub fn majors(self) -> impl Iterator<Item = u32> {
        (self.min_major..=self.current.major).rev()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(major: u32, minor: u32, min_major: u32) -> Window {
        Window {
            current: Version::new(major, minor),
            min_major,
        }
    }

    #[test]
    fn versions_parse_print_and_agree() {
        let v: Version = "1.12".parse().unwrap();
        assert_eq!(v, Version::new(1, 12));
        assert_eq!(v.to_string(), "1.12");
        assert!("1".parse::<Version>().is_err() && "a.b".parse::<Version>().is_err());
        assert_eq!(serde_json::to_string(&v).unwrap(), "\"1.12\"");
        assert!(
            Version::new(1, 9) < Version::new(1, 10) && Version::new(1, 10) < Version::new(2, 0)
        );

        // Same major: the smaller minor.
        assert_eq!(w(1, 4, 1).agree(w(1, 2, 1)), Ok(Version::new(1, 2)));
        // A 2.x side that still speaks 1: they meet at 1 (minor unknown).
        assert_eq!(w(2, 3, 1).agree(w(1, 5, 1)), Ok(Version::new(1, 0)));
        assert_eq!(w(1, 5, 1).agree(w(2, 3, 1)), Ok(Version::new(1, 0)));
        // No shared major.
        assert_eq!(w(2, 0, 2).agree(w(1, 9, 1)), Err(Mismatch::TheyAreOlder));
        assert_eq!(w(1, 9, 1).agree(w(2, 0, 2)), Err(Mismatch::TheyAreNewer));
        assert_eq!(w(3, 0, 1).majors().collect::<Vec<_>>(), [3, 2, 1]);
    }
}
