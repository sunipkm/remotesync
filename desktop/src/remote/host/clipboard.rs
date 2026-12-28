//! The host's clipboard in a session ([`crate::remote::clipboard`]): this
//! process's own, or, for a session that runs as root (the login-screen
//! helper's, a host device's), that of the user on the display, through a
//! process of theirs ([`run`]). That process takes `ToHost` messages on its
//! standard input, writes `ToViewer` ones to its standard output, and ends
//! with its input.

#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tokio::sync::mpsc::UnboundedSender;

use super::SoundOf;
#[cfg(target_os = "linux")]
use super::sound_user::{Change, Follow};
use crate::remote::clipboard::{Order, System, watch};
#[cfg(target_os = "linux")]
use crate::remote::wire::{self, ToHost, ToViewer};

/// The session's side: orders go in, copied text comes out of the channel
/// it was made with.
pub(super) struct Clipboard {
    whose: SoundOf,
    out: UnboundedSender<String>,
    /// To the clipboard's thread or process, where one runs. It ends when
    /// this is dropped.
    to: Option<std::sync::mpsc::Sender<Order>>,
    #[cfg(target_os = "linux")]
    user: Option<u32>,
    /// That process has not ended.
    #[cfg(target_os = "linux")]
    alive: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    follow: Follow,
    /// For a process that starts later: the viewer's switch, and the last
    /// text it sent while there was none.
    on: bool,
    held: Option<String>,
}

impl Clipboard {
    pub(super) fn new(whose: SoundOf, out: UnboundedSender<String>) -> Clipboard {
        let mut c = Clipboard {
            whose,
            out,
            to: None,
            #[cfg(target_os = "linux")]
            user: None,
            #[cfg(target_os = "linux")]
            alive: Arc::default(),
            #[cfg(target_os = "linux")]
            follow: Follow::default(),
            on: true,
            held: None,
        };
        if matches!(c.whose, SoundOf::Mine) {
            match own(c.out.clone()) {
                Ok(to) => c.to = Some(to),
                Err(e) => log::warn!("desktop: the clipboard is not shared: {e:#}"),
            }
        }
        c
    }

    pub(super) fn bring(&mut self, text: String) {
        if !self.on {
            return;
        }
        match &self.to {
            Some(to) => {
                let _ = to.send(Order::Bring(text));
            }
            None => self.held = Some(text),
        }
    }

    pub(super) fn share(&mut self, on: bool) {
        self.on = on;
        self.held = None;
        if let Some(to) = &self.to {
            let _ = to.send(Order::Share(on));
        }
    }

    /// The process of whoever is on the display, as that changes.
    #[cfg(target_os = "linux")]
    pub(super) fn every_second(&mut self) {
        let SoundOf::Display(user) = self.whose else {
            return;
        };
        let playing = self.user.filter(|_| self.alive.load(Ordering::Relaxed));
        match self.follow.second(user(), playing) {
            Change::Keep => {}
            Change::Stop => (self.to, self.user) = (None, None),
            Change::Start => {
                (self.to, self.user) = (None, None);
                let Some(uid) = user() else { return };
                self.alive = Arc::new(AtomicBool::new(true));
                match users(uid, self.out.clone(), self.alive.clone()) {
                    Ok(to) => {
                        if !self.on {
                            let _ = to.send(Order::Share(false));
                        }
                        if let Some(text) = self.held.take() {
                            let _ = to.send(Order::Bring(text));
                        }
                        (self.to, self.user) = (Some(to), Some(uid));
                    }
                    Err(e) => log::info!("desktop: the clipboard is not shared: {e:#}"),
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn every_second(&mut self) {}
}

/// Shares this process's clipboard, on a thread of its own.
fn own(out: UnboundedSender<String>) -> Result<std::sync::mpsc::Sender<Order>> {
    let (to, orders) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("desktop-clipboard".into())
        .spawn(move || watch(System, true, &orders, |text| out.send(text).is_ok()))?;
    Ok(to)
}

/// Shares user `uid`'s clipboard, through a process of theirs, which is
/// `alive` until it ends.
#[cfg(target_os = "linux")]
fn users(
    uid: u32,
    out: UnboundedSender<String>,
    alive: Arc<AtomicBool>,
) -> Result<std::sync::mpsc::Sender<Order>> {
    use anyhow::Context as _;
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = crate::console::command_as(uid)?
        .args(crate::console::CLIPBOARD_COMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the clipboard's process")?;
    let mut stdin = child.stdin.take().context("no line to the process")?;
    let stdout = child.stdout.take().context("no line from the process")?;
    let (to, orders) = std::sync::mpsc::channel::<Order>();
    // Its input closes with the last sender of orders, which ends it.
    std::thread::Builder::new()
        .name("desktop-clipboard-to".into())
        .spawn(move || {
            while let Ok(order) = orders.recv() {
                let msg = match order {
                    Order::Bring(text) => ToHost::Clipboard(text),
                    Order::Share(on) => ToHost::ShareClipboard(on),
                    Order::Look | Order::Forget => continue,
                };
                let Ok(bytes) = wire::frame(&msg) else {
                    continue;
                };
                if stdin
                    .write_all(&bytes)
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
    std::thread::Builder::new()
        .name("desktop-clipboard-from".into())
        .spawn(move || {
            let mut from = std::io::BufReader::new(stdout);
            loop {
                match wire::read_viewer(&mut from) {
                    Ok(ToViewer::Clipboard(text)) => {
                        if out.send(text).is_err() {
                            break;
                        }
                    }
                    Ok(ToViewer::Ended(why)) => {
                        log::info!("desktop: the clipboard is not shared: {why}");
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            drop(from);
            alive.store(false, Ordering::Relaxed);
            let _ = child.wait();
        })?;
    Ok(to)
}

/// `CLIPBOARD_COMMAND`: shares the clipboard of this process's user, on
/// standard input and output, until the input closes. The exit code.
#[cfg(target_os = "linux")]
pub fn run() -> i32 {
    use std::io::Write as _;
    let tell = |msg: &ToViewer| -> bool {
        let Ok(bytes) = wire::frame(msg) else {
            return false;
        };
        let mut out = std::io::stdout().lock();
        out.write_all(&bytes).and_then(|()| out.flush()).is_ok()
    };
    // A desktop that is starting sets them late.
    let mut tries = 0;
    while let Err(e) = session_variables() {
        tries += 1;
        if tries < 30 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        tell(&ToViewer::Ended(format!("{e:#}")));
        return 1;
    }
    let (to, orders) = std::sync::mpsc::channel();
    let reading = std::thread::Builder::new()
        .name("clipboard-line".into())
        .spawn(move || {
            let mut from = std::io::stdin().lock();
            loop {
                let order = match wire::read::<ToHost>(&mut from) {
                    Ok(ToHost::Clipboard(text)) => Order::Bring(text),
                    Ok(ToHost::ShareClipboard(on)) => Order::Share(on),
                    Ok(_) => continue,
                    Err(_) => return,
                };
                if to.send(order).is_err() {
                    return;
                }
            }
        });
    if reading.is_err() {
        return 1;
    }
    watch(System, true, &orders, |text| {
        tell(&ToViewer::Clipboard(text))
    });
    0
}

/// Takes the display's variables from the user's service manager, which
/// their desktop gave them to as it started.
#[cfg(target_os = "linux")]
fn session_variables() -> Result<()> {
    use anyhow::Context as _;
    let shown = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stderr(std::process::Stdio::null())
        .output()
        .context("asking for the desktop's variables")?;
    let mut found = false;
    for (name, value) in variables(&String::from_utf8_lossy(&shown.stdout)) {
        found |= name != "XAUTHORITY";
        // SAFETY: called before this process starts any other thread.
        unsafe { std::env::set_var(name, value) };
    }
    anyhow::ensure!(found, "the desktop has not started yet");
    Ok(())
}

/// The display's variables among those that `systemctl show-environment`
/// lists.
#[cfg(target_os = "linux")]
fn variables(listed: &str) -> Vec<(&str, &str)> {
    listed
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| matches!(*name, "DISPLAY" | "WAYLAND_DISPLAY" | "XAUTHORITY"))
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A session of the login-screen helper shares the clipboard of the
    /// user on the display. `REMOTESYNC_TEST_SCREEN`: the shell command that
    /// runs `remotesync login-screen screen test` as root. Leaves a line on
    /// the clipboard, and prints how long each text that is copied within
    /// `REMOTESYNC_TEST_SECONDS` (10) is.
    #[test]
    #[ignore = "needs root and a user on the display"]
    fn a_root_session_shares_the_users_clipboard() {
        use std::io::Write as _;
        use std::process::Stdio;
        use std::time::{Duration, Instant};
        let mut child = std::process::Command::new("sh")
            .args(["-c", &std::env::var("REMOTESYNC_TEST_SCREEN").unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut to, mut from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let hello = wire::Hello {
            codecs: vec![wire::Codec::H264],
            max_width: 640,
            max_height: 480,
            fps: 5,
            kbps: 1000,
            control: true,
            audio: vec![],
            display: (0, 0),
            monitor: None,
            audio_kbps: 0,
            acks: false,
            clipboard: true,
        };
        to.write_all(&wire::frame(&hello).unwrap()).unwrap();
        let brought = ToHost::Clipboard("from the viewer".into());
        to.write_all(&wire::frame(&brought).unwrap()).unwrap();
        let secs = std::env::var("REMOTESYNC_TEST_SECONDS").map_or(10, |s| s.parse().unwrap());
        let (started, mut heard) = (Instant::now(), 0);
        while started.elapsed() < Duration::from_secs(secs) {
            match wire::read_viewer(&mut from).unwrap() {
                ToViewer::Granted {
                    input, clipboard, ..
                } => assert!(input && clipboard),
                ToViewer::Clipboard(text) => {
                    heard += 1;
                    println!("{:?}: {} bytes", started.elapsed(), text.len());
                }
                ToViewer::Refused(why) | ToViewer::Ended(why) => panic!("{why}"),
                _ => {}
            }
        }
        to.write_all(&wire::frame(&ToHost::End).unwrap()).unwrap();
        while wire::read_viewer(&mut from).is_ok() {}
        child.wait().unwrap();
        assert!(heard > 0, "no text was copied");
    }

    #[test]
    fn the_displays_variables_are_found() {
        let listed = "HOME=/home/ann\nDISPLAY=:0\nWAYLAND_DISPLAY=wayland-0\nA=B=C\n\
                      XAUTHORITY=/run/user/1000/.mutter-Xwaylandauth.X\n";
        assert_eq!(
            variables(listed),
            [
                ("DISPLAY", ":0"),
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("XAUTHORITY", "/run/user/1000/.mutter-Xwaylandauth.X"),
            ]
        );
    }
}
