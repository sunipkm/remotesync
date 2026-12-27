//! Which names a permission covers: none, any, or these.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Names, or prefixes of names: none, all, or these (protocol 1.4).
/// Topics and commands are matched by prefix (`gps/` covers `gps/fix`),
/// services by their whole name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Names {
    #[default]
    None,
    Any,
    Only(Vec<String>),
}

/// Longest name or prefix, and most of them in one list.
pub const NAME_MAX: usize = 64;
pub const NAMES_MAX: usize = 64;

impl Names {
    /// Whether `name` is one of these, whole.
    pub fn includes(&self, name: &str) -> bool {
        match self {
            Names::None => false,
            Names::Any => true,
            Names::Only(ns) => ns.iter().any(|n| n == name),
        }
    }

    /// Whether one of these is a prefix of `name`.
    pub fn covers(&self, name: &str) -> bool {
        match self {
            Names::None => false,
            Names::Any => true,
            Names::Only(ns) => ns.iter().any(|n| name.starts_with(n.as_str())),
        }
    }

    /// What both allow; `prefix`: matched by prefix (else whole names).
    pub fn intersect(&self, other: &Names, prefix: bool) -> Names {
        match (self, other) {
            (Names::None, _) | (_, Names::None) => Names::None,
            (Names::Any, n) | (n, Names::Any) => n.clone(),
            (Names::Only(a), Names::Only(b)) => {
                let mut out: Vec<String> = Vec::new();
                let within = |n: &String, of: &Names| {
                    if prefix { of.covers(n) } else { of.includes(n) }
                };
                for n in a.iter().filter(|n| within(n, other)) {
                    out.push(n.clone());
                }
                for n in b.iter().filter(|n| within(n, self)) {
                    if !out.contains(n) {
                        out.push(n.clone());
                    }
                }
                if out.is_empty() {
                    Names::None
                } else {
                    Names::Only(out)
                }
            }
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if let Names::Only(ns) = self {
            if ns.len() > NAMES_MAX {
                bail!("too many names");
            }
            for n in ns {
                if n.is_empty()
                    || n.len() > NAME_MAX
                    || n.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    bail!("name {n:?}");
                }
            }
        }
        Ok(())
    }
}

impl Names {
    pub(super) fn is_none(&self) -> bool {
        *self == Names::None
    }
}
