//! Remote desktop: another of the account's devices views this screen and
//! controls it (see docs/proposals/remotesync/remote-desktop.md). The
//! session runs over the service [`SERVICE`] ([`wire`] has its messages).
//!
//! - The host side is Linux with X11 for now ([`share`]).
//! - The viewer is a window of its own, a separate process (`remotesync
//!   view <device>`, which the app starts): macOS for now. It reaches the
//!   device through the running app or daemon
//!   (`remotesync_core::service::relay`).

pub mod wire;

#[cfg(target_os = "linux")]
mod audio;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod encode;
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "macos")]
mod playback;
#[cfg(target_os = "macos")]
mod viewer;

use std::sync::Arc;

use remotesync_core::node::Node;

/// The remote desktop service, and its protocol's version.
pub const SERVICE: &str = "remotesync.desktop/1";

/// Lets the account's other devices view and control this screen, where
/// this system can share it.
pub fn share(node: &Arc<Node>) {
    #[cfg(target_os = "linux")]
    host::serve(node);
    #[cfg(not(target_os = "linux"))]
    let _ = node;
}

/// `remotesync view <device> [--view-only]`, handled by the app before the
/// CLI (the terminal client has no viewer): the exit code if this process
/// is the viewer, None otherwise.
pub fn main_if_view() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("view") {
        return None;
    }
    let mut rest = args.get(2..).unwrap_or_default().iter();
    let (mut device, mut title, mut view_only) = (None, None, false);
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--view-only" => view_only = true,
            "--title" => title = rest.next().cloned(),
            _ if device.is_none() && !a.starts_with('-') => device = Some(a.clone()),
            _ => device = None,
        }
    }
    let Some(device) = device else {
        eprintln!("usage: remotesync view <device> [--view-only] [--title <name>]");
        return Some(2);
    };
    let title = title.unwrap_or_else(|| device.clone());
    let home = remotesync_core::config::home_dir();
    match run_viewer(&home, &device, &title, !view_only) {
        Ok(()) => Some(0),
        Err(e) => {
            eprintln!("error: {e:#}");
            // Started by the app, the viewer has no terminal.
            #[cfg(target_os = "macos")]
            viewer::alert(&format!("{title}'s screen"), &format!("{e:#}"));
            Some(1)
        }
    }
}

#[cfg(target_os = "macos")]
fn run_viewer(
    home: &std::path::Path,
    device: &str,
    title: &str,
    control: bool,
) -> anyhow::Result<()> {
    use remotesync_core::service::relay::Link;
    let link = Arc::new(Link::open(home, device, SERVICE)?);
    let conn = viewer::Connection {
        reader: Box::new(link.reader()),
        send: {
            let link = link.clone();
            Arc::new(move |bytes: &[u8]| link.send(bytes))
        },
    };
    let hello = wire::Hello {
        codecs: vec![wire::Codec::H264],
        // The screen as it is: sessions go over direct connections (the
        // relay ends them after a few minutes).
        max_width: 0,
        max_height: 0,
        fps: 30,
        kbps: 20_000,
        control,
        audio: vec![
            wire::AudioCodec::Opus,
            wire::AudioCodec::Aac,
            wire::AudioCodec::Pcm,
        ],
    };
    let result = viewer::run(title, hello, conn);
    link.close();
    result
}

#[cfg(not(target_os = "macos"))]
fn run_viewer(
    home: &std::path::Path,
    device: &str,
    title: &str,
    control: bool,
) -> anyhow::Result<()> {
    let _ = (home, device, title, control);
    anyhow::bail!("there's no remote desktop viewer on this system yet")
}
