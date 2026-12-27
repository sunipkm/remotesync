//! Ports and the lists of them that the settings allow, as text and back.

use std::fmt;
use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

/// A port: TCP (`22`) or UDP (`udp/53`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Port {
    pub udp: bool,
    pub number: u16,
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.udp {
            write!(f, "udp/{}", self.number)
        } else {
            write!(f, "{}", self.number)
        }
    }
}

impl FromStr for Port {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Port> {
        let (udp, n) = match s.split_once('/') {
            Some(("udp", n)) => (true, n),
            Some(("tcp", n)) => (false, n),
            Some((p, _)) => bail!("{p:?} is not tcp or udp"),
            None => (false, s),
        };
        let number: u16 = n.parse().map_err(|_| anyhow!("{s:?} is not a port"))?;
        if number == 0 {
            bail!("port 0 is not a valid port");
        }
        Ok(Port { udp, number })
    }
}

impl Serialize for Port {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Port {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Port, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Which ports a list allows (in the settings): one (`22`, `udp/53`), a
/// range (`8000-8100`, `udp/5000-5010`), or any, TCP or UDP (`any`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortRule {
    Any,
    Range { udp: bool, from: u16, to: u16 },
}

impl PortRule {
    pub fn allows(&self, p: Port) -> bool {
        match *self {
            PortRule::Any => true,
            PortRule::Range { udp, from, to } => udp == p.udp && (from..=to).contains(&p.number),
        }
    }
}

impl From<Port> for PortRule {
    fn from(p: Port) -> PortRule {
        PortRule::Range {
            udp: p.udp,
            from: p.number,
            to: p.number,
        }
    }
}

impl fmt::Display for PortRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PortRule::Any => f.write_str("any"),
            PortRule::Range { udp, from, to } => {
                if udp {
                    f.write_str("udp/")?;
                }
                if from == to {
                    write!(f, "{from}")
                } else {
                    write!(f, "{from}-{to}")
                }
            }
        }
    }
}

impl FromStr for PortRule {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<PortRule> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("any") {
            return Ok(PortRule::Any);
        }
        let (proto, range) = match s.split_once('/') {
            Some((p, r)) => (Some(p), r),
            None => (None, s),
        };
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let at = |n: &str| -> Result<Port> {
            match proto {
                Some(p) => format!("{p}/{}", n.trim()).parse(),
                None => n.trim().parse(),
            }
        };
        let (from, to) = (at(a)?, at(b)?);
        if from.number > to.number {
            bail!("{s:?}: the range is backwards");
        }
        Ok(PortRule::Range {
            udp: from.udp,
            from: from.number,
            to: to.number,
        })
    }
}

impl Serialize for PortRule {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for PortRule {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<PortRule, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A list as typed: `none`, `any`, or ports and ranges, commas between
/// (`22, 5432, 8000-8100, udp/53`).
pub fn parse_port_list(s: &str) -> Result<Vec<PortRule>> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut rules: Vec<PortRule> = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let r: PortRule = part.parse()?;
        if !rules.contains(&r) {
            rules.push(r);
        }
    }
    if rules.contains(&PortRule::Any) {
        rules = vec![PortRule::Any];
    }
    Ok(rules)
}

/// A list as text: `none`, `any`, or `22, 8000-8100`.
pub fn port_list_text(l: &[PortRule]) -> String {
    if l.is_empty() {
        "none".into()
    } else {
        l.iter()
            .map(PortRule::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}
