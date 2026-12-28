//! The remote desktop's commands: `remotesync view` and, on Windows,
//! `remotesync virtual-display`.

#[cfg(feature = "viewer")]
use std::sync::Arc;

#[cfg(feature = "viewer")]
use super::{SERVICE, nal_types, playback, screen, viewer, wire};
#[cfg(target_os = "linux")]
use super::{capture, host};
#[cfg(windows)]
use super::{encode, vdisplay};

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
        return Some(match host::serve_on_stdio(peer) {
            Ok(()) => 0,
            Err(e) => {
                log::warn!("login screen: the session: {e:#}");
                1
            }
        });
    }
    // That session's sound, as the user on the display.
    #[cfg(target_os = "linux")]
    if args
        .get(1..3)
        .is_some_and(|a| a == crate::console::SOUND_COMMAND)
    {
        return Some(host::capture_user_sound(args.get(3..).unwrap_or_default()));
    }
    // That session's clipboard, as the same user.
    #[cfg(target_os = "linux")]
    if args
        .get(1..3)
        .is_some_and(|a| a == crate::console::CLIPBOARD_COMMAND)
    {
        return Some(host::share_user_clipboard());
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
    // A diagnosis: each H.264 encoder on synthetic pictures; with
    // `--bitrate`, also whether the one sessions use holds its bitrate.
    #[cfg(windows)]
    if args.get(1).map(String::as_str) == Some("encoder-test") {
        remotesync_core::cli::attach_console();
        let rates = args.get(2).map(String::as_str) == Some("--bitrate");
        print!("{}", encode::self_test(rates));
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
        clipboard: false,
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
        clipboard: true,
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
