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

// The host, on Linux and Windows: each system's capture, encoding and
// sound behind the same names.
#[cfg(target_os = "linux")]
mod audio;
#[cfg(windows)]
#[path = "audio_win.rs"]
mod audio;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(windows)]
#[path = "capture_win.rs"]
mod capture;
#[cfg(target_os = "linux")]
mod encode;
#[cfg(windows)]
#[path = "encode_win.rs"]
mod encode;
#[cfg(any(target_os = "linux", windows))]
mod host;
#[cfg(any(target_os = "linux", windows))]
mod lock;
#[cfg(target_os = "macos")]
mod playback;
#[cfg(windows)]
#[path = "vdisplay_win.rs"]
pub mod vdisplay;
#[cfg(target_os = "macos")]
mod viewer;

use std::sync::Arc;

use remotesync_core::node::Node;

/// The remote desktop service, and its protocol's version.
pub const SERVICE: &str = "remotesync.desktop/1";

/// Lets the account's other devices view and control this screen, where
/// this system can share it.
pub fn share(node: &Arc<Node>) {
    #[cfg(any(target_os = "linux", windows))]
    host::serve(node);
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = node;
}

/// `remotesync agent` asked for a remote desktop session: hosts it on the
/// agent's line (see `host::serve_in_agent`).
#[cfg(windows)]
pub fn host_in_agent(peer: String) -> anyhow::Result<()> {
    host::serve_in_agent(peer)
}

/// A rectangle of the desktop, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Capture's error when the system shows another desktop than the one
/// captured (Windows: the sign-in or a UAC prompt, and back): it goes on
/// with a capture opened on a new thread.
#[derive(Debug)]
pub struct Handover;

impl std::fmt::Display for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another desktop is shown")
    }
}

impl std::error::Error for Handover {}

/// Which monitor to capture: `index` if given (an error if there's no such
/// one), else the primary, else the first.
pub fn pick<R>(monitors: &[(wire::Monitor, R)], index: Option<usize>) -> anyhow::Result<usize> {
    match index {
        Some(i) if i < monitors.len() => Ok(i),
        Some(i) => anyhow::bail!(
            "there's no monitor {} (there are {})",
            i + 1,
            monitors.len()
        ),
        None => Ok(monitors.iter().position(|(m, _)| m.primary).unwrap_or(0)),
    }
}

/// The output size for an input of `width`×`height` within `max`: the
/// input's aspect kept, never enlarged, even dimensions (4:2:0 needs them).
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = f64::min(
        1.0,
        f64::min(
            f64::from(max_width.max(2)) / f64::from(width.max(1)),
            f64::from(max_height.max(2)) / f64::from(height.max(1)),
        ),
    );
    let even = |v: f64| ((v as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// The remote desktop's commands, handled by the app before the CLI (the
/// terminal client has neither): `remotesync view <device>` and, on
/// Windows, `remotesync virtual-display …`. The exit code if this process
/// ran one, None otherwise.
pub fn main_if_view() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("virtual-display") {
        return Some(virtual_display_command(args.get(2..).unwrap_or_default()));
    }
    // A diagnosis: each H.264 encoder on synthetic pictures.
    #[cfg(windows)]
    if args.get(1).map(String::as_str) == Some("encoder-test") {
        remotesync_core::cli::attach_console();
        print!("{}", encode::self_test());
        return Some(0);
    }
    if args.get(1).map(String::as_str) != Some("view") {
        return None;
    }
    let mut rest = args.get(2..).unwrap_or_default().iter();
    let (mut device, mut title, mut view_only, mut record) = (None, None, false, None);
    let mut poke = false;
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--view-only" => view_only = true,
            "--title" => title = rest.next().cloned(),
            "--record" => record = rest.next().cloned(),
            "--poke" => poke = true,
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
    if let Some(file) = record {
        return Some(
            match record_session(&home, &device, std::path::Path::new(&file), poke) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("error: {e:#}");
                    1
                }
            },
        );
    }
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

/// `remotesync view <device> --record <file> [--poke]`: a diagnosis, on any
/// system (no window): five seconds of the primary monitor's H.264 into `file`,
/// and what arrived (frames, keyframes, the units of the first ones).
fn record_session(
    home: &std::path::Path,
    device: &str,
    file: &std::path::Path,
    poke: bool,
) -> anyhow::Result<()> {
    use remotesync_core::service::relay::Link;
    use std::io::Write;
    remotesync_core::cli::attach_console();
    let link = Link::open(home, device, SERVICE)?;
    let hello = wire::Hello {
        codecs: vec![wire::Codec::H264],
        max_width: 0,
        max_height: 0,
        fps: 30,
        kbps: 20_000,
        control: poke,
        audio: Vec::new(),
        display: (1920, 1080),
        monitor: None,
    };
    link.send(&wire::frame(&hello)?)?;
    let mut reader = link.reader();
    let started = std::time::Instant::now();
    let mut out = std::fs::File::create(file)?;
    let (mut frames, mut keyframes, mut bytes) = (0u32, 0u32, 0usize);
    // `--poke`: after 1.5 s the pointer moves and Escape is pressed (it
    // brings up the sign-in prompt on a locked Windows, another desktop);
    // after 3.5 s the pointer moves elsewhere and Tab is pressed.
    let mut pokes = if poke {
        vec![(3500, 0.2, 0.8, 0x2B), (1500, 0.6, 0.5, 0x29)]
    } else {
        Vec::new()
    };
    while started.elapsed() < std::time::Duration::from_secs(5) {
        if let Some(&(at, x, y, usage)) = pokes.last()
            && started.elapsed().as_millis() > at
        {
            pokes.pop();
            println!("poking at {at} ms, frame {frames}");
            let key = |down| wire::ToHost::Input(remotesync_input::Event::Key { usage, down });
            for msg in [wire::ToHost::Pointer { x, y }, key(true), key(false)] {
                link.send(&wire::frame(&msg)?)?;
            }
        }
        match wire::read::<wire::ToViewer>(&mut reader)? {
            wire::ToViewer::Frame {
                keyframe,
                data,
                micros,
            } => {
                if frames < 5 {
                    let units: Vec<u8> = nal_types(&data).collect();
                    println!(
                        "frame {frames}: {} bytes at {micros} µs, keyframe {keyframe}, units {units:?}",
                        data.len()
                    );
                }
                frames += 1;
                keyframes += u32::from(keyframe);
                bytes += data.len();
                out.write_all(&data)?;
            }
            wire::ToViewer::Refused(why) | wire::ToViewer::Ended(why) => anyhow::bail!("{why}"),
            other => println!("{:?}", short(&other)),
        }
    }
    link.send(&wire::frame(&wire::ToHost::End)?)?;
    println!(
        "{frames} frames ({keyframes} keyframes, {bytes} bytes) in {:.1} s, into {}",
        started.elapsed().as_secs_f64(),
        file.display()
    );
    Ok(())
}

/// A message for the diagnosis's output, without its bulk.
fn short(msg: &wire::ToViewer) -> String {
    match msg {
        wire::ToViewer::Audio { data, .. } => format!("audio, {} bytes", data.len()),
        other => format!("{other:?}"),
    }
}

/// `remotesync virtual-display install <folder> | uninstall | on <width>
/// <height> | off`: RemoteSync's virtual display on Windows, as an
/// administrator (the installer and the service run it).
fn virtual_display_command(args: &[String]) -> i32 {
    #[cfg(windows)]
    {
        // A GUI program in release builds: its output goes to the terminal
        // it was started from (or the installer's log).
        remotesync_core::cli::attach_console();
        let arg = |i: usize| args.get(i).map(String::as_str);
        let number = |i: usize| arg(i).and_then(|v| v.parse::<u32>().ok());
        let done = match (arg(0), arg(1)) {
            (Some("install"), Some(folder)) => vdisplay::install(std::path::Path::new(folder)),
            (Some("uninstall"), None) => vdisplay::uninstall(),
            (Some("on"), _) => match (number(1), number(2)) {
                (Some(w), Some(h)) => vdisplay::set(Some((w, h))).map(|()| "on".into()),
                _ => Err(anyhow::anyhow!("on <width> <height>")),
            },
            (Some("off"), None) => vdisplay::set(None).map(|()| "off".into()),
            _ => Err(anyhow::anyhow!(
                "usage: remotesync virtual-display install <folder> | uninstall | on <width> <height> | off"
            )),
        };
        match done {
            Ok(msg) => {
                println!("{msg}");
                0
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                1
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        eprintln!("the virtual display is for Windows");
        2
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
    // A session for each monitor shown, each on its own connection; each
    // ends when its connection (held by its sender) is dropped.
    let connect = || -> anyhow::Result<viewer::Connection> {
        let link = Arc::new(Link::open(home, device, SERVICE)?);
        Ok(viewer::Connection {
            reader: Box::new(link.reader()),
            send: Arc::new(move |bytes: &[u8]| link.send(bytes)),
        })
    };
    let first = connect()?;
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
        display: viewer::screen_size(),
        monitor: None,
    };
    viewer::run(title, hello, first, connect)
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

/// The cursor's picture, where it is on the desktop.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Premultiplied ARGB, one value a pixel, rows top to bottom.
    pub argb: &'a [u32],
}

/// Draws the cursor over a BGRx picture of `rect`.
pub fn draw_cursor(bgrx: &mut [u8], rect: Rect, c: Cursor) {
    let stride = rect.width as usize * 4;
    for (row, line) in c.argb.chunks(c.width.max(1) as usize).enumerate() {
        let y = c.y + row as i32 - rect.y;
        if y < 0 || y >= rect.height as i32 || row >= c.height as usize {
            continue;
        }
        for (col, &px) in line.iter().enumerate() {
            let x = c.x + col as i32 - rect.x;
            if x < 0 || x >= rect.width as i32 {
                continue;
            }
            let a = px >> 24;
            if a == 0 {
                continue;
            }
            let at = y as usize * stride + x as usize * 4;
            let Some(dst) = bgrx.get_mut(at..at + 3) else {
                continue;
            };
            // Premultiplied: source + destination × (1 − alpha).
            for (i, d) in dst.iter_mut().enumerate() {
                let s = (px >> (8 * i as u32)) & 0xFF;
                *d = (s + u32::from(*d) * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

/// BGRx (4 bytes a pixel, no padding) as NV12 (the Y plane, then U and V
/// interleaved at half resolution), scaled to `output` by nearest pixel:
/// BT.709 colours, limited range, as encoders expect for screens.
pub fn bgrx_to_nv12(bgrx: &[u8], input: (u32, u32), output: (u32, u32)) -> Vec<u8> {
    let (iw, ih) = (input.0 as usize, input.1 as usize);
    let (ow, oh) = (
        (output.0 as usize & !1).max(2),
        (output.1 as usize & !1).max(2),
    );
    let cols: Vec<usize> = (0..ow).map(|x| x * iw / ow).collect();
    let rgb = |sx: usize, sy: usize| -> (i32, i32, i32) {
        let at = (sy * iw + sx) * 4;
        match bgrx.get(at..at + 3) {
            Some(&[b, g, r]) => (i32::from(r), i32::from(g), i32::from(b)),
            _ => (0, 0, 0),
        }
    };
    let clamp = |v: i32| v.clamp(0, 255) as u8;
    let mut out = vec![0u8; ow * oh * 3 / 2];
    let (luma, chroma) = out.split_at_mut(ow * oh);
    for (y, row) in luma.chunks_exact_mut(ow).enumerate() {
        let sy = y * ih / oh;
        for (v, &sx) in row.iter_mut().zip(&cols) {
            let (r, g, b) = rgb(sx, sy);
            *v = clamp(16 + ((47 * r + 157 * g + 16 * b + 128) >> 8));
        }
    }
    for (cy, row) in chroma.chunks_exact_mut(ow).enumerate() {
        let (sy0, sy1) = ((cy * 2) * ih / oh, (cy * 2 + 1) * ih / oh);
        let (pairs, _) = row.as_chunks_mut::<2>();
        let (col_pairs, _) = cols.as_chunks::<2>();
        for ([u, v], xs) in pairs.iter_mut().zip(col_pairs) {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for &sx in xs {
                for sy in [sy0, sy1] {
                    let (pr, pg, pb) = rgb(sx, sy);
                    (r, g, b) = (r + pr, g + pg, b + pb);
                }
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            *u = clamp(128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8));
            *v = clamp(128 + ((112 * r - 102 * g - 10 * b + 128) >> 8));
        }
    }
    out
}

/// The NAL unit types of an Annex B stream, in order.
pub fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4)
        .filter(|w| w.get(..3) == Some(&[0, 0, 1]))
        .filter_map(|w| w.get(3).map(|b| b & 0x1F))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_fitted_keeping_their_shape() {
        assert_eq!(fit(3440, 1440, 1920, 1080), (1920, 802));
        assert_eq!(fit(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720), "never enlarged");
        assert_eq!(fit(2560, 1600, 1920, 1080), (1728, 1080));
        assert_eq!(fit(2559, 1439, u32::MAX, u32::MAX), (2558, 1438), "even");
    }

    #[test]
    fn the_cursor_is_blended_where_it_is() {
        let rect = Rect {
            x: 100,
            y: 50,
            width: 4,
            height: 3,
        };
        let mut px = vec![0x40u8; 4 * 4 * 3];
        // A 2×2 cursor at (101, 51): opaque red, transparent, half-white,
        // and one off the picture's right edge.
        let argb = [0xFFFF0000, 0x00000000, 0x80808080, 0xFF00FF00];
        draw_cursor(
            &mut px,
            rect,
            Cursor {
                x: 103,
                y: 51,
                width: 2,
                height: 2,
                argb: &argb,
            },
        );
        let at = |x: usize, y: usize| &px[(y * 4 + x) * 4..(y * 4 + x) * 4 + 3];
        assert_eq!(at(3, 1), &[0x00, 0x00, 0xFF], "opaque red, as BGR");
        assert_eq!(at(3, 2), &[0x9F, 0x9F, 0x9F], "half white over grey");
        assert_eq!(at(0, 0), &[0x40, 0x40, 0x40], "untouched");
    }

    #[test]
    fn screens_become_nv12_in_bt709() {
        // 2×2: white, black, pure red, pure blue.
        let bgrx = [255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0];
        let nv12 = bgrx_to_nv12(&bgrx, (2, 2), (2, 2));
        assert_eq!(nv12.len(), 6);
        assert_eq!(
            &nv12[..4],
            &[235, 16, 63, 32],
            "luma: white, black, red, blue"
        );
        // The block's average colour: (127, 63, 127) → U and V.
        assert_eq!(&nv12[4..], &[149, 154]);
        // Scaled down: one quarter the size, still even.
        let big = vec![255u8; 8 * 4 * 4];
        let small = bgrx_to_nv12(&big, (8, 4), (4, 2));
        assert_eq!(small.len(), 4 * 2 * 3 / 2);
        assert!(small[..8].iter().all(|&y| y == 235));
    }

    #[test]
    fn nal_types_are_found_after_both_start_codes() {
        let au = [0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1];
        assert_eq!(nal_types(&au).collect::<Vec<_>>(), vec![7, 8, 5]);
    }
}
