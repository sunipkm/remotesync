//! A stand-in for a sleeping monitor, on Linux (as root). Many monitors
//! leave their port as they sleep: the computer sees no display at all, the
//! desktop draws nothing, and a key press wakes nothing. The kernel is told
//! that a monitor is on one of the free outputs, with a description (EDID)
//! of an ordinary 1920×1080 one; the desktop then draws on it as on any
//! other. It goes once a real monitor is seen.
//!
//! The output's `status` (sysfs) takes `on` and `detect`; its description
//! goes to debugfs, which a kernel in lockdown (Secure Boot, on some
//! distributions) doesn't let even root write.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::Bounds;

const OUTPUTS: &str = "/sys/class/drm";
const DEBUG: &str = "/sys/kernel/debug/dri";

/// How long the desktop may take to draw on the stand-in.
const DRAWN_WITHIN: Duration = Duration::from_secs(12);

/// The stand-in's size.
const SIZE: (i32, i32) = (1920, 1080);

/// The stand-in's description: "RemoteSync", 1920×1080 at 60 Hz.
const EDID: [u8; 128] = [
    0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x4a, 0x79, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x24, 0x01, 0x03, 0x80, 0x34, 0x1d, 0x78, 0x0a, 0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26,
    0x0f, 0x50, 0x54, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c,
    0x45, 0x00, 0x08, 0x22, 0x21, 0x00, 0x00, 0x1e, 0x00, 0x00, 0x00, 0xfc, 0x00, 0x52, 0x65, 0x6d,
    0x6f, 0x74, 0x65, 0x53, 0x79, 0x6e, 0x63, 0x0a, 0x20, 0x20, 0x00, 0x00, 0x00, 0xfd, 0x00, 0x32,
    0x4b, 0x1e, 0x55, 0x10, 0x00, 0x0a, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00, 0x00, 0x00, 0x10,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40,
];

/// One output of a graphics card.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
    /// Its directory in sysfs.
    dir: PathBuf,
    /// Its directory in debugfs.
    debug: PathBuf,
    /// `HDMI-A-1`.
    name: String,
    /// A computer's own panel, which no monitor can take the place of.
    built_in: bool,
}

impl Output {
    fn connected(&self) -> bool {
        std::fs::read_to_string(self.dir.join("status")).is_ok_and(|s| s.trim() == "connected")
    }

    /// A person can see a picture on it: a monitor is connected, or the
    /// desktop uses the built-in panel (which stays connected with the lid
    /// closed).
    fn shows(&self) -> bool {
        let used = || {
            std::fs::read_to_string(self.dir.join("enabled")).is_ok_and(|s| s.trim() == "enabled")
        };
        self.connected() && !self.ours() && (!self.built_in || used())
    }

    /// The stand-in is on it.
    fn ours(&self) -> bool {
        std::fs::read(self.dir.join("edid")).is_ok_and(|e| e == EDID)
    }

    fn status(&self, to: &str) -> Result<()> {
        std::fs::write(self.dir.join("status"), to)
            .with_context(|| format!("setting {} to {to}", self.name))
    }

    /// Its description, or `reset` for the monitor's own.
    fn describe(&self, edid: &[u8]) -> Result<()> {
        std::fs::write(self.debug.join("edid_override"), edid)
            .with_context(|| format!("describing a display on {}", self.name))
    }

    fn take(&self) -> Result<()> {
        self.describe(&EDID)?;
        self.status("on")
    }

    /// Back to what is really connected.
    fn release(&self) {
        let done = self.describe(b"reset").and_then(|()| self.status("detect"));
        if let Err(e) = done {
            log::warn!("display: {e:#}");
        }
        // AMD's driver keeps the last monitor until its port is looked at.
        let _ = std::fs::write(self.debug.join("trigger_hotplug"), "1");
    }
}

/// The outputs a monitor can be on, those likeliest to have one first, and
/// the built-in panels.
fn outputs(sys: &Path, debug: &Path) -> Vec<Output> {
    let mut found: Vec<Output> = std::fs::read_dir(sys)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            // `card0-HDMI-A-1`
            let (card, name) = file.strip_prefix("card")?.split_once('-')?;
            let built_in = rank(name)? == BUILT_IN;
            Some(Output {
                built_in,
                dir: e.path(),
                debug: debug.join(card).join(name),
                name: name.into(),
            })
        })
        .collect();
    found.sort_by(|a, b| (rank(&a.name), &a.dir).cmp(&(rank(&b.name), &b.dir)));
    found
}

/// The rank of a built-in panel.
const BUILT_IN: u8 = 4;

/// None: not an output for monitors (`Writeback-1`, `Virtual-1`).
fn rank(name: &str) -> Option<u8> {
    match name {
        n if n.starts_with("HDMI") => Some(0),
        n if n.starts_with("DP") => Some(1),
        n if n.starts_with("DVI") => Some(2),
        n if n.starts_with("VGA") => Some(3),
        n if ["eDP", "LVDS", "DSI"].iter().any(|p| n.starts_with(p)) => Some(BUILT_IN),
        _ => None,
    }
}

/// Whether a monitor (or the stand-in) is on any output, or the computer has
/// a panel of its own.
pub(crate) fn any_connected() -> bool {
    outputs(Path::new(OUTPUTS), Path::new(DEBUG))
        .iter()
        .any(Output::connected)
}

/// Waits until `done` says so, for `most`.
fn wait(most: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + most;
    while !done() {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// Puts the stand-in on a free output and waits for the desktop to draw on
/// it. The kernel tells the desktop of it by itself, but only at its next
/// look at the outputs, up to 10 s later: `look` has the desktop look now.
pub(crate) fn make(look: &dyn Fn()) -> Result<Bounds> {
    let drawn = || {
        let until = Instant::now() + DRAWN_WITHIN;
        while Instant::now() < until {
            look();
            if super::login::tap_until_lit(Duration::from_secs(1))?.is_some() {
                return Ok(());
            }
        }
        bail!("the desktop did not draw on it")
    };
    let lit = || super::login::drm_display().ok();
    let mut why = anyhow::anyhow!("no free output");
    for o in outputs(Path::new(OUTPUTS), Path::new(DEBUG)) {
        if o.connected() || o.built_in {
            continue;
        }
        if let Err(e) = o.take() {
            o.release();
            why = e;
            continue;
        }
        if let Err(e) = drawn() {
            o.release();
            why = e.context(format!("a stand-in on {}", o.name));
            log::info!("display: {why:#}");
            continue;
        }
        // The desktop may start with a smaller picture.
        wait(Duration::from_secs(3), || {
            lit().is_some_and(|b| (b.width, b.height) == SIZE)
        });
        // The output is let find a monitor by itself again, where the
        // driver keeps the stand-in meanwhile (AMD's): a real one, waking,
        // then takes its place.
        let let_go = o.describe(b"reset").and_then(|()| o.status("detect"));
        if let_go.is_err() || !o.connected() {
            o.take()?;
            drawn()?;
        }
        log::info!("display: no monitor was seen: a stand-in is on {}", o.name);
        return lit().context("the stand-in display went off");
    }
    bail!("{why:#}")
}

/// Lets the stand-in go once a real monitor is on another output (on its
/// own, the monitor has replaced it), or the built-in panel is used. To be called now and then.
pub fn tend() {
    let all = outputs(Path::new(OUTPUTS), Path::new(DEBUG));
    let Some(ours) = all.iter().find(|o| o.ours()) else {
        return;
    };
    if all.iter().any(Output::shows) {
        log::info!("display: a monitor is there: the stand-in goes");
        ours.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_description_is_whole() {
        let sum = EDID.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        assert_eq!(sum, 0);
    }

    #[test]
    fn outputs_for_monitors_are_found_hdmi_first() {
        let sys = std::env::temp_dir().join(format!("remotesync-outputs-{}", std::process::id()));
        for name in [
            "card0",
            "card0-DP-1",
            "card0-HDMI-A-1",
            "card1-HDMI-A-2",
            "card0-Writeback-1",
            "card1-eDP-1",
            "renderD128",
            "version",
        ] {
            std::fs::create_dir_all(sys.join(name)).unwrap();
        }
        std::fs::write(sys.join("card0-DP-1/status"), "connected\n").unwrap();
        std::fs::write(sys.join("card0-HDMI-A-1/status"), "disconnected\n").unwrap();
        std::fs::write(sys.join("card0-HDMI-A-1/edid"), EDID).unwrap();
        std::fs::write(sys.join("card1-eDP-1/status"), "connected\n").unwrap();
        std::fs::write(sys.join("card1-eDP-1/enabled"), "disabled\n").unwrap();
        let all = outputs(&sys, Path::new("/d"));
        let seen: Vec<_> = all
            .iter()
            .map(|o| (o.debug.to_str().unwrap(), o.connected(), o.ours()))
            .collect();
        let panel = || all.iter().find(|o| o.built_in).unwrap();
        assert!(!panel().shows(), "the lid is closed");
        std::fs::write(sys.join("card1-eDP-1/enabled"), "enabled\n").unwrap();
        assert!(panel().shows());
        std::fs::remove_dir_all(&sys).unwrap();
        assert_eq!(
            seen,
            [
                ("/d/0/HDMI-A-1", false, true),
                ("/d/1/HDMI-A-2", false, false),
                ("/d/0/DP-1", true, false),
                ("/d/1/eDP-1", true, false),
            ]
        );
    }
}
