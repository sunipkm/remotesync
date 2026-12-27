//! The GPUs, and the monitors on them.

use crate::remote::Rect;
use anyhow::{Context, Result, bail};
use drm::control::{Device as _, crtc, plane};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd};

/// Where the GPUs are.
const DRI: &str = "/dev/dri";

/// A DRM device, for the `drm` crate.
pub(super) struct Card(pub(super) File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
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
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        let card = Card(file);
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

/// A plane's properties, by name.
pub(super) fn plane_props(card: &Card, p: plane::Handle) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(props) = card.get_properties(p) else {
        return out;
    };
    let (ids, values) = props.as_props_and_values();
    for (id, value) in ids.iter().zip(values.iter()) {
        if let Ok(info) = card.get_property(*id) {
            out.insert(info.name().to_string_lossy().into_owned(), *value);
        }
    }
    out
}
