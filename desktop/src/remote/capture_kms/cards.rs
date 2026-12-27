//! The GPUs, and the monitors on them.

use crate::remote::Rect;
use anyhow::{Context, Result, bail};
use drm::control::{Device as _, crtc};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

/// Where the GPUs are.
const DRI: &str = "/dev/dri";

/// A DRM device, for the `drm` crate.
pub(super) struct Card(pub(super) File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Card {
    /// Opens a card only to look at it. The kernel makes whoever opens one
    /// that nobody controls (between a desktop and the login screen) its
    /// master, and the next desktop could not use it: let go at once.
    pub(super) fn open(path: &Path) -> std::io::Result<Card> {
        let card = Card(OpenOptions::new().read(true).write(true).open(path)?);
        // (An error: it wasn't the master.)
        let _ = drm::Device::release_master_lock(&card);
        Ok(card)
    }
}

impl drm::Device for Card {}
impl drm::control::Device for Card {}

/// One monitor: its connector's name, its CRTC, where it is.
pub(super) struct Head {
    pub(super) name: String,
    pub(super) crtc: crtc::Handle,
    pub(super) rect: Rect,
}

/// The DRM cards (`/dev/dri/card*`), in order.
fn cards() -> Result<Vec<std::path::PathBuf>> {
    let mut cards: Vec<_> = std::fs::read_dir(DRI)
        .with_context(|| format!("no {DRI}"))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    cards.sort();
    Ok(cards)
}

pub(super) fn any_card() -> bool {
    cards().is_ok_and(|c| !c.is_empty())
}

/// The first DRM card that has a monitor on.
pub(super) fn first_card() -> Result<std::path::PathBuf> {
    for path in cards()? {
        let Ok(card) = Card::open(&path) else {
            continue;
        };
        if heads(&card).is_ok_and(|h| !h.is_empty()) {
            return Ok(path);
        }
    }
    bail!("no GPU shows a monitor")
}

/// The monitors on: connected connectors with a CRTC, the internal panel
/// first.
pub(super) fn heads(card: &Card) -> Result<Vec<Head>> {
    let res = card.resource_handles().context("DRM resources")?;
    let mut out = Vec::new();
    for &c in res.connectors() {
        let Ok(info) = card.get_connector(c, false) else {
            continue;
        };
        if info.state() != drm::control::connector::State::Connected {
            continue;
        }
        let Some(enc) = info.current_encoder() else {
            continue;
        };
        let Ok(enc) = card.get_encoder(enc) else {
            continue;
        };
        let Some(crtc) = enc.crtc() else { continue };
        let Ok(ci) = card.get_crtc(crtc) else {
            continue;
        };
        let Some(mode) = ci.mode() else { continue };
        let (w, h) = mode.size();
        let (x, y) = ci.position();
        let name = format!("{:?}-{}", info.interface(), info.interface_id());
        out.push((
            matches!(
                info.interface(),
                drm::control::connector::Interface::EmbeddedDisplayPort
                    | drm::control::connector::Interface::LVDS
                    | drm::control::connector::Interface::DSI
            ),
            Head {
                name: name
                    .replace("EmbeddedDisplayPort", "eDP")
                    .replace("HDMIA", "HDMI-A")
                    .replace("DisplayPort", "DP"),
                crtc,
                rect: Rect {
                    x: x as i32,
                    y: y as i32,
                    width: u32::from(w),
                    height: u32::from(h),
                },
            },
        ));
    }
    out.sort_by_key(|(internal, _)| !internal);
    Ok(out.into_iter().map(|(_, h)| h).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's list of who has a card open, with who controls it. Tells
    /// something only while no desktop or login screen runs.
    #[test]
    #[ignore = "needs root and a GPU"]
    fn an_open_card_is_free_for_a_desktop() {
        for path in cards().unwrap() {
            let name = path.file_name().unwrap().to_str().unwrap();
            let n = name.strip_prefix("card").unwrap();
            let me = std::process::id().to_string();
            // Of this process: how many have it open, how many control it.
            let mine = || {
                let list = std::fs::read_to_string(format!("/sys/kernel/debug/dri/{n}/clients"));
                let list = list.unwrap();
                let rows: Vec<Vec<&str>> = list
                    .lines()
                    .map(|l| l.split_whitespace().collect())
                    .filter(|l: &Vec<&str>| l.get(1) == Some(&me.as_str()))
                    .collect();
                let masters = rows.iter().filter(|l| l.get(3) == Some(&"y")).count();
                (rows.len(), masters)
            };
            let plain = File::open(&path).unwrap();
            println!("{name}: opened as any file: {:?}", mine());
            drop(plain);
            let card = Card::open(&path).unwrap();
            assert_eq!(mine(), (1, 0), "{name}");
            drop(card);
        }
    }
}
