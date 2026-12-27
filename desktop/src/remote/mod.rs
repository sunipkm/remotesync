//! Remote desktop: another of the account's devices views this screen and
//! controls it (see docs/proposals/remotesync/remote-desktop.md). The
//! session runs over the service [`SERVICE`] ([`wire`] has its messages).
//!
//! - The host side is Linux with X11, Windows and macOS ([`share`]).
//! - The viewer is a window of its own, a separate process (`remotesync
//!   view <device>`, which the app starts). It reaches the device through
//!   the running app or daemon (`remotesync_core::service::relay`).

pub mod wire;

// The host: each system's capture, encoding and sound behind the same
// names.
#[cfg_attr(target_os = "macos", path = "audio_mac.rs")]
#[cfg_attr(windows, path = "audio_win.rs")]
mod audio;
#[cfg_attr(target_os = "macos", path = "capture_mac.rs")]
#[cfg_attr(windows, path = "capture_win.rs")]
pub(crate) mod capture;
#[cfg(target_os = "linux")]
mod capture_kms;
#[cfg_attr(target_os = "macos", path = "encode_mac.rs")]
#[cfg_attr(windows, path = "encode_win/mod.rs")]
pub(crate) mod encode;
pub(crate) mod host;
mod lock;
pub(crate) mod pace;
#[cfg(windows)]
#[path = "sas_win.rs"]
mod sas;
#[cfg(target_os = "macos")]
pub(crate) mod stream_mac;
#[cfg(windows)]
#[path = "vdisplay_win.rs"]
pub mod vdisplay;

// The viewer: its windows, and each system's decoding, drawing and sound
// behind the same names. Not in a host device's build.
#[cfg(feature = "viewer")]
mod connecting;
#[cfg(feature = "viewer")]
mod menu;
#[cfg(feature = "viewer")]
#[cfg_attr(target_os = "linux", path = "playback_linux.rs")]
#[cfg_attr(target_os = "macos", path = "playback_mac.rs")]
#[cfg_attr(windows, path = "playback_win.rs")]
mod playback;
#[cfg(feature = "viewer")]
mod pointer;
#[cfg(feature = "viewer")]
#[cfg_attr(target_os = "linux", path = "screen_linux.rs")]
#[cfg_attr(target_os = "macos", path = "screen_mac.rs")]
#[cfg_attr(windows, path = "screen_win/mod.rs")]
mod screen;
mod timing;
#[cfg(feature = "viewer")]
mod viewer;

#[cfg(feature = "viewer")]
pub(crate) use viewer::{Connect as ViewerConnect, Connection as ViewerConnection, NoReconnect};

use std::sync::Arc;

use remotesync_core::node::Node;

/// The remote desktop service, and its protocol's version.
pub const SERVICE: &str = remotesync_core::service::DESKTOP;

/// Lets the account's other devices view and control this screen, where
/// this system can share it.
pub fn share(node: &Arc<Node>) {
    host::serve(node);
}

/// Whether the system lets this app share the screen: macOS asks the user
/// (None: nothing to ask here).
pub fn permitted() -> Option<bool> {
    #[cfg(target_os = "macos")]
    return Some(stream_mac::permitted());
    #[cfg(not(target_os = "macos"))]
    None
}

/// Asks the user for what [`permitted`] says is missing.
pub fn request_permission() {
    #[cfg(target_os = "macos")]
    stream_mac::request_permission();
}

/// `remotesync agent` asked for a remote desktop session: hosts it on the
/// agent's line (see `host::serve_on_stdio`), with the console's sound.
#[cfg(windows)]
pub fn host_in_agent(peer: String) -> anyhow::Result<()> {
    host::serve_on_stdio(peer, true)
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
            "monitor {} does not exist (the remote computer has {})",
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
    // The login-screen helper's session (see `console::login`).
    #[cfg(target_os = "linux")]
    if args
        .get(1..3)
        .is_some_and(|a| a == crate::console::SCREEN_COMMAND)
    {
        let peer = args.get(3).cloned().unwrap_or_default();
        remotesync_core::cli::log_to(
            std::path::Path::new("/run/remotesync"),
            "login-screen-desktop.log",
        );
        return Some(match host::serve_on_stdio(peer, false) {
            Ok(()) => 0,
            Err(e) => {
                log::warn!("login screen: the session: {e:#}");
                1
            }
        });
    }
    // The login-screen helper has X look for a display (see
    // `console::login`).
    #[cfg(target_os = "linux")]
    if args
        .get(1..3)
        .is_some_and(|a| a == crate::console::LOOK_COMMAND)
    {
        return Some(match capture::look_at_outputs() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("remotesync: {e:#}");
                1
            }
        });
    }
    // A host device's announcement, as the user on the display (see
    // `console::announce`).
    #[cfg(any(windows, target_os = "linux"))]
    if args
        .get(1..3)
        .is_some_and(|a| a == crate::console::NOTIFY_COMMAND)
    {
        return Some(crate::console::show_notification(
            args.get(3..).unwrap_or_default(),
        ));
    }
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
    #[cfg(feature = "viewer")]
    return Some(view_command(&args));
    #[cfg(not(feature = "viewer"))]
    {
        eprintln!("error: this build has no viewer");
        Some(2)
    }
}

/// Where the app leaves its icon in the chosen accent (a PNG), for the
/// viewer, a process of its own. Absent, the installed icon is used.
pub fn icon_file(home: &std::path::Path) -> std::path::PathBuf {
    home.join("viewer-icon.png")
}

/// `remotesync view …`: the viewer's window, or a diagnosis.
#[cfg(feature = "viewer")]
fn view_command(args: &[String]) -> i32 {
    let mut rest = args.get(2..).unwrap_or_default().iter();
    let (mut device, mut title, mut view_only, mut record) = (None, None, false, None);
    let (mut poke, mut share) = (false, None);
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--view-only" => view_only = true,
            "--share" => share = rest.next().and_then(|v| v.parse::<u64>().ok()),
            "--title" => title = rest.next().cloned(),
            "--record" => record = rest.next().cloned(),
            "--poke" => poke = true,
            _ if device.is_none() && !a.starts_with('-') => device = Some(a.clone()),
            _ => device = None,
        }
    }
    // A share from the other device of a call (see `call::share`).
    if let Some(id) = share {
        let home = remotesync_core::config::home_dir();
        let title = title.unwrap_or_else(|| "Shared screen".into());
        remotesync_core::cli::log_to(&home, "remotesync-viewer.log");
        let viewed = crate::call::share::viewer_connection(&home, id).and_then(|connect| {
            viewer::run(
                &format!("RemoteSync: {title}"),
                crate::call::share::viewer_hello(),
                connect,
            )
        });
        return match viewed {
            Ok(()) => 0,
            // Stopped by the sharer, or its stream gone with the call: the
            // window closes without a word.
            Err(e) if crate::call::share::ended_quietly(&format!("{e:#}")) => 0,
            Err(e) => {
                eprintln!("error: {e:#}");
                alert(&format!("RemoteSync: {title}"), &format!("{e:#}"));
                1
            }
        };
    }
    let Some(device) = device else {
        eprintln!("usage: remotesync view <device> [--view-only] [--title <device@user>]");
        return 2;
    };
    let title = title.unwrap_or_else(|| device.clone());
    let home = remotesync_core::config::home_dir();
    if let Some(file) = record {
        return match record_session(&home, &device, std::path::Path::new(&file), poke) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e:#}");
                1
            }
        };
    }
    remotesync_core::cli::log_to(&home, "remotesync-viewer.log");
    match run_viewer(&home, &device, &title, !view_only) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            // Started by the app, the viewer has no terminal.
            alert(&format!("RemoteSync: {title}"), &format!("{e:#}"));
            1
        }
    }
}

#[cfg(feature = "viewer")]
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
        audio_kbps: 0,
        // It doesn't take the frames as they come.
        acks: false,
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

#[cfg(feature = "viewer")]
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

#[cfg(feature = "viewer")]
/// Shows `device`'s screens. Its windows are called "RemoteSync: `title`",
/// the device and its account (`studio@ann`).
fn run_viewer(
    home: &std::path::Path,
    device: &str,
    title: &str,
    control: bool,
) -> anyhow::Result<()> {
    use remotesync_core::service::relay::Link;
    // A session for each monitor shown, each on its own connection; each
    // ends when its connection (held by its sender) is dropped.
    let (at, to) = (home.to_path_buf(), device.to_string());
    let connect: viewer::Connect = Arc::new(move || {
        let link = Arc::new(Link::open(&at, &to, SERVICE)?);
        Ok(viewer::Connection {
            reader: Box::new(link.reader()),
            send: Arc::new(move |bytes: &[u8]| link.send(bytes)),
        })
    });
    let settings = remotesync_core::config::RemoteDesktop::read(home);
    let hello = wire::Hello {
        codecs: vec![wire::Codec::H264],
        // The screen as it is: sessions go over direct connections (the
        // relay ends them after a few minutes).
        max_width: 0,
        max_height: 0,
        fps: settings.fps,
        kbps: settings.video_kbps,
        control,
        audio: playback::codecs(),
        display: screen::screen_size(),
        monitor: None,
        audio_kbps: settings.audio_kbps,
        acks: true,
    };
    viewer::run(&format!("RemoteSync: {title}"), hello, connect)
}

#[cfg(feature = "viewer")]
/// Says `message` in a dialog, with a capital first (an error's words
/// start without one, as they may follow others).
fn alert(title: &str, message: &str) {
    let mut chars = message.chars();
    let message = &match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect::<String>(),
        None => String::new(),
    };
    #[cfg(target_os = "macos")]
    screen::alert(title, message);
    #[cfg(not(target_os = "macos"))]
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(message)
        .show();
}

/// H.264's units with their lengths in front (4 bytes, as VideoToolbox gives
/// them) as an Annex B stream. A length past the end ends it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn annex_b(units: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    let mut rest = units;
    while let Some((len, more)) = rest.split_first_chunk::<4>() {
        let Some((unit, more)) = more.split_at_checked(u32::from_be_bytes(*len) as usize) else {
            break;
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        rest = more;
    }
    out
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

#[cfg_attr(target_os = "macos", allow(dead_code))]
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

/// Draws an NV12 picture (`coded` pixels, of which `shown` from the top left
/// are the picture; BT.709, limited range) into a window's memory (0RGB): as
/// large as fits, black around it, by nearest pixel.
#[cfg(feature = "viewer")]
#[cfg_attr(not(windows), allow(dead_code))]
fn nv12_into(
    nv12: &[u8],
    coded: (u32, u32),
    shown: (u32, u32),
    window: &mut [u32],
    size: (u32, u32),
) {
    let (x0, y0, w, h) = viewer::picture_rect(shown, size);
    let pitch = coded.0 as usize;
    let Some((luma, chroma)) = nv12.split_at_checked(pitch * coded.1 as usize) else {
        return;
    };
    // Which picture pixel a window's pixel shows.
    let source = |at: usize, from: f64, len: f64, of: u32| -> Option<usize> {
        let v = (at as f64 + 0.5 - from) / len.max(1.0) * f64::from(of);
        (v >= 0.0 && v < f64::from(of)).then_some(v as usize)
    };
    let cols: Vec<Option<usize>> = (0..size.0 as usize)
        .map(|x| source(x, x0, w, shown.0))
        .collect();
    for (y, row) in window.chunks_exact_mut(size.0.max(1) as usize).enumerate() {
        let lines = source(y, y0, h, shown.1)
            .and_then(|sy| Some((luma.get(sy * pitch..)?, chroma.get(sy / 2 * pitch..)?)));
        let Some((ys, uvs)) = lines else {
            row.fill(0);
            continue;
        };
        for (px, col) in row.iter_mut().zip(&cols) {
            *px = col
                .and_then(|sx| {
                    let uv = uvs.get(sx & !1..(sx & !1) + 2)?;
                    let (l, &[u, v]) = (*ys.get(sx)?, uv.as_array::<2>()?);
                    let (l, u, v) = (
                        298 * (i32::from(l) - 16) + 128,
                        i32::from(u) - 128,
                        i32::from(v) - 128,
                    );
                    let c = |v: i32| (v >> 8).clamp(0, 255) as u32;
                    let (r, g, b) = (c(l + 459 * v), c(l - 55 * u - 136 * v), c(l + 541 * u));
                    Some(r << 16 | g << 8 | b)
                })
                .unwrap_or(0);
        }
    }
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
    #[cfg(feature = "viewer")]
    fn nv12_is_drawn_in_the_middle_in_its_colours() {
        // Red over blue, 4×4, decoded with a spare row of blocks below.
        let mut bgrx = [0u8, 0, 255, 0].repeat(4 * 2);
        bgrx.extend([255u8, 0, 0, 0].repeat(4 * 2));
        bgrx.extend([255u8, 255, 255, 0].repeat(4 * 2));
        let nv12 = bgrx_to_nv12(&bgrx, (4, 6), (4, 6));
        let mut window = vec![1u32; 8 * 4];
        nv12_into(&nv12, (4, 6), (4, 4), &mut window, (8, 4));
        let near = |px: u32, want: [i32; 3]| {
            let [b, g, r, _] = px.to_le_bytes();
            for (got, want) in [r, g, b].into_iter().zip(want) {
                assert!((i32::from(got) - want).abs() <= 4, "{px:06x}");
            }
        };
        for (y, colour) in [[255, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 255]]
            .into_iter()
            .enumerate()
        {
            let row = &window[y * 8..y * 8 + 8];
            assert_eq!((row[0], row[1], row[6], row[7]), (0, 0, 0, 0), "{row:x?}");
            near(row[2], colour);
            near(row[5], colour);
        }
    }

    #[test]
    fn units_with_lengths_become_annex_b() {
        let units = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x06];
        let want = [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x06];
        assert_eq!(annex_b(&units), want);
        assert_eq!(annex_b(&[0, 0, 0, 9, 0x65]), [0u8; 0], "cut short");
    }

    #[test]
    fn nal_types_are_found_after_both_start_codes() {
        let au = [0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1];
        assert_eq!(nal_types(&au).collect::<Vec<_>>(), vec![7, 8, 5]);
    }
}
