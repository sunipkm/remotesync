//! One monitor's session and window.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::Window;

use super::session::{Granted, Incoming, NoReconnect, RECONNECT_FOR, RETRY, ask, read_frames};
use super::stats::Stats;
use super::window::{fit_to, fit_window, picture_rect};
use super::{Connect, Sender, Shown};
use crate::remote::pointer::LocalPointer;
use crate::remote::screen::Screen;
use crate::remote::timing::Timing;
use crate::remote::wire::{self, Hello, ToHost};
use crate::remote::{connecting, menu};

/// One monitor's session and window.
pub(super) struct View {
    pub(super) title: String,
    /// Which of the host's monitors it shows.
    pub(super) monitor: usize,
    /// The host takes the session menu's requests.
    pub(super) live: bool,
    /// The host takes acknowledgements of frames ([`ToHost::Received`]).
    pub(super) acks: bool,
    /// The host takes another frame rate, up to this (0: none).
    pub(super) fps_most: u32,
    /// The host shares the clipboard with this session.
    pub(super) clipboard: bool,
    pub(super) platform: String,
    /// Immersive mode is on, or did not start: what the title says of it.
    pub(super) immersive: Option<String>,
    /// The session button (dropped before the window).
    pub(super) button: Option<menu::Button>,
    pub(super) stats: Stats,
    /// This device's pointer in the window, and whether it is hidden.
    pub(super) local: LocalPointer,
    pub(super) hidden: bool,
    /// The picture's size, in pixels.
    pub(super) size: (u32, u32),
    pub(super) input: bool,
    /// Control was asked for (if `input` is false, the host couldn't take
    /// input).
    pub(super) asked_control: bool,
    /// A call's share whose screen may be controlled, and whether control
    /// was requested and waits for the sharer's answer.
    pub(super) controllable: bool,
    pub(super) requested: bool,
    pub(super) send: Sender,
    /// Before its window: it is dropped first (it draws there).
    pub(super) screen: Option<Screen>,
    pub(super) window: Option<Arc<Window>>,
    /// The decoder lost its state: frames are skipped until a keyframe.
    pub(super) wait_for_keyframe: bool,
    /// Through the relay: when the host ends the session.
    pub(super) relay_ends: Option<Instant>,
    /// The session runs (its window wasn't closed, the host didn't end it).
    pub(super) open: bool,
    /// Frames as they arrived, and pictures as they were drawn (not known
    /// on macOS, whose layer draws by itself).
    pub(super) arrived: Timing,
    pub(super) drawn: Timing,
    /// For the screen: a decoded picture waits to be drawn.
    pub(super) decoded: Arc<dyn Fn() + Send + Sync>,
    /// Its connection was lost: a new one is being opened, the last picture
    /// stays meanwhile.
    pub(super) reconnecting: bool,
    /// What opens its session again.
    pub(super) again: Hello,
    pub(super) connect: Connect,
    pub(super) proxy: EventLoopProxy<(usize, Incoming)>,
}

impl View {
    /// The window's title: the device (and monitor), and through the relay,
    /// the time left.
    pub(super) fn retitle(&self) {
        let Some(window) = &self.window else { return };
        let title = match self.relay_ends {
            Some(ends) => {
                let left = ends.saturating_duration_since(Instant::now()).as_secs();
                format!(
                    "{} — Through the relay: ends in {}:{:02}",
                    self.title,
                    left / 60,
                    left % 60
                )
            }
            None => self.title.clone(),
        };
        let title = if self.reconnecting {
            format!("{title} — Reconnecting…")
        } else {
            title
        };
        let title = if self.asked_control && !self.input && !self.reconnecting {
            format!("{title} — View only: that computer does not accept input")
        } else if self.controllable && self.input {
            format!("{title} — In control")
        } else if self.controllable && self.requested {
            format!("{title} — Control requested")
        } else {
            title
        };
        let title = match &self.immersive {
            Some(said) => format!("{title} — {said}"),
            None => title,
        };
        let line = self.stats.line();
        let title = if self.stats.on && !line.is_empty() {
            format!("{title} — {line}")
        } else {
            title
        };
        window.set_title(&title);
    }

    pub(super) fn tell(&self, msg: &ToHost) {
        if let Ok(bytes) = wire::frame(msg) {
            let _ = (self.send)(&bytes);
        }
    }

    /// Opens the window, the `n`th, set off from the ones before it; or
    /// takes `adopt` over (the window it opened in while connecting), sized
    /// for the picture unless the user gave it a size meanwhile.
    pub(super) fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        n: usize,
        adopt: Option<Arc<Window>>,
    ) -> Result<()> {
        let size = fit_window(event_loop.primary_monitor(), self.size);
        let window = match adopt {
            Some(w) => {
                if !connecting::keeps_size(&w) {
                    let _ = w.request_inner_size(size);
                }
                w
            }
            None => {
                let step = 40.0 * n as f64;
                let attrs = connecting::with_app_icon(
                    Window::default_attributes()
                        .with_title(&self.title)
                        .with_inner_size(size)
                        .with_position(winit::dpi::LogicalPosition::new(60.0 + step, 60.0 + step)),
                );
                Arc::new(event_loop.create_window(attrs)?)
            }
        };
        self.screen = Some(Screen::new(&window, self.size, self.decoded.clone())?);
        self.button = self.new_button(event_loop, &window, n);
        self.window = Some(window);
        self.retitle();
        Ok(())
    }

    /// The session button, where the system has one (not Wayland).
    fn new_button(
        &self,
        event_loop: &ActiveEventLoop,
        window: &Window,
        n: usize,
    ) -> Option<menu::Button> {
        #[cfg(target_os = "macos")]
        let made = {
            let _ = event_loop;
            let proxy = self.proxy.clone();
            menu::Button::new(
                window,
                Box::new(move || {
                    let _ = proxy.send_event((n, Incoming::OpenMenu));
                }),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let made = {
            let _ = n;
            menu::Button::new(event_loop, window)
        };
        made.map_err(|e| {
            log::info!("viewer: no session button ({e:#}): Ctrl+Shift+M opens the menu")
        })
        .ok()
    }

    /// Opens its session again, in the background: on success it continues
    /// ([`Incoming::Again`]); a refusal, or no answer for
    /// [`RECONNECT_FOR`], ends it.
    pub(super) fn reconnect(&mut self, n: usize, lost: String) {
        log::info!("viewer: {}: {lost}; connecting again", self.title);
        self.reconnecting = true;
        self.relay_ends = None;
        // Nothing it sends arrives meanwhile.
        self.send = Arc::new(|_: &[u8]| Ok(()));
        self.retitle();
        let (connect, hello, proxy) =
            (self.connect.clone(), self.again.clone(), self.proxy.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("viewer-reconnect-{n}"))
            .spawn(move || {
                let until = Instant::now() + RECONNECT_FOR;
                let outcome = loop {
                    match connect().and_then(|c| ask(c, &hello)) {
                        Ok(Ok(g)) => break Incoming::Again(Box::new(g)),
                        // The host answered, and said no.
                        Ok(Err(why)) => break Incoming::Ended(why),
                        // No connection will come.
                        Err(e) if e.downcast_ref::<NoReconnect>().is_some() => {
                            break Incoming::Ended(e.to_string());
                        }
                        // Not there yet (starting again, the network).
                        Err(e) if Instant::now() + RETRY > until => {
                            break Incoming::Ended(format!("could not connect again: {e:#}"));
                        }
                        Err(_) => std::thread::sleep(RETRY),
                    }
                };
                let _ = proxy.send_event((n, outcome));
            });
        if let Err(e) = spawned {
            let _ = self.proxy.send_event((n, Incoming::Ended(e.to_string())));
        }
    }

    /// Continues with a new session.
    pub(super) fn resume(&mut self, n: usize, g: Granted) -> Result<()> {
        let proxy = self.proxy.clone();
        let reader = g.reader;
        std::thread::Builder::new()
            .name(format!("viewer-read-{n}"))
            .spawn(move || read_frames(reader, n, proxy))?;
        log::info!("viewer: {}: connected again", self.title);
        self.reconnecting = false;
        self.send = g.send;
        self.input = g.input;
        self.live = g.live;
        self.acks = g.acks;
        self.fps_most = g.fps_most;
        self.clipboard = g.clipboard;
        self.wait_for_keyframe = false;
        if g.size != self.size {
            self.size = g.size;
            if let Some(s) = &mut self.screen {
                s.picture(self.size);
            }
            if let Some(w) = &self.window {
                fit_to(w, self.size);
            }
        }
        self.retitle();
        Ok(())
    }

    /// Closes the window (the session is over).
    pub(super) fn close(&mut self) {
        self.open = false;
        self.report(Instant::now());
        self.button = None;
        self.screen = None;
        self.window = None;
    }

    /// How it went, to the log.
    fn report(&mut self, now: Instant) {
        if let Some(line) = self.arrived.line(now) {
            log::info!("viewer: {}: received {line}", self.title);
        }
        if let Some(line) = self.drawn.line(now) {
            log::info!("viewer: {}: drew {line}", self.title);
        }
    }

    /// One frame (Annex B) to the decoder.
    pub(super) fn show(&mut self, keyframe: bool, data: &[u8]) {
        if self.wait_for_keyframe && !keyframe {
            return;
        }
        let Some(screen) = &mut self.screen else {
            return;
        };
        let started = Instant::now();
        let shown = screen.show(keyframe, data).unwrap_or_else(|e| {
            log::warn!("viewer: {e:#}");
            Shown::NeedsKeyframe
        });
        let now = Instant::now();
        self.arrived.frame(now, keyframe, data.len(), now - started);
        self.stats.frame(data.len(), now);
        if self.arrived.due(now) {
            self.report(now);
        }
        self.wait_for_keyframe = shown == Shown::NeedsKeyframe;
        if self.wait_for_keyframe {
            self.tell(&ToHost::Keyframe);
        } else {
            self.local.picture();
        }
    }

    /// Hides this device's pointer, or shows it.
    pub(super) fn hide_pointer(&mut self, hide: bool) {
        if let Some(w) = self.window.as_ref().filter(|_| self.hidden != hide) {
            w.set_cursor_visible(!hide);
            self.hidden = hide;
        }
    }

    /// Hides this device's pointer while the host's, in the picture, stands
    /// in for it, unless it is to be `shown`. Returns when to look again.
    pub(super) fn update_pointer(&mut self, shown: bool, now: Instant) -> Option<Instant> {
        let stands_in = !shown
            && self.input
            && !self.reconnecting
            && self.window.as_ref().is_some_and(|w| w.has_focus());
        self.hide_pointer(stands_in && self.local.hidden(now));
        self.local.shows_at().filter(|_| self.hidden)
    }

    /// This device's pointer moved in the window, or left it.
    pub(super) fn track_pointer(&mut self, event: &WindowEvent, button_shown: bool) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let Some(window) = &self.window else { return };
                let button = self
                    .button
                    .as_ref()
                    .filter(|_| button_shown)
                    .map(|_| menu::button_rect(window));
                let size = window.inner_size();
                self.local.moved(
                    (position.x, position.y),
                    (size.width, size.height),
                    self.size,
                    button,
                    Instant::now(),
                );
            }
            WindowEvent::CursorLeft { .. } => self.local.left(),
            _ => {}
        }
    }

    fn pointer(&self, at: PhysicalPosition<f64>) {
        let Some(window) = &self.window else { return };
        let window = window.inner_size();
        let (x, y, w, h) = picture_rect(self.size, (window.width, window.height));
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.tell(&ToHost::Pointer {
            x: ((at.x - x) / w) as f32,
            y: ((at.y - y) / h) as f32,
        });
    }

    fn key(&self, key: PhysicalKey, down: bool) {
        let Some(usage) = usage_of(key) else {
            return;
        };
        self.tell(&ToHost::Input(remotesync_input::Event::Key { usage, down }));
    }

    /// The window's input, for the host.
    pub(super) fn input_event(&self, event: WindowEvent) {
        if !self.input {
            return;
        }
        match event {
            WindowEvent::Focused(false) => self.tell(&ToHost::ReleaseAll),
            WindowEvent::CursorMoved { position, .. } => self.pointer(position),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => remotesync_input::Button::Left,
                    MouseButton::Right => remotesync_input::Button::Right,
                    MouseButton::Middle => remotesync_input::Button::Middle,
                    MouseButton::Back => remotesync_input::Button::Back,
                    MouseButton::Forward => remotesync_input::Button::Forward,
                    MouseButton::Other(_) => return,
                };
                self.tell(&ToHost::Input(remotesync_input::Event::Button {
                    button,
                    down: state == ElementState::Pressed,
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // 120ths of a notch; a trackpad's pixels, about 16 a notch.
                let (dx, dy, trackpad) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0, false),
                    MouseScrollDelta::PixelDelta(p) => {
                        ((p.x * 7.5) as f32, (p.y * 7.5) as f32, true)
                    }
                };
                let (dx, dy) = (dx.round() as i32, dy.round() as i32);
                if dx != 0 || dy != 0 {
                    self.tell(&ToHost::Input(remotesync_input::Event::Wheel {
                        dx,
                        dy,
                        trackpad,
                    }));
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                self.key(event.physical_key, event.state == ElementState::Pressed);
            }
            _ => {}
        }
    }
}

/// The key as a USB HID usage.
pub(super) fn usage_of(key: PhysicalKey) -> Option<u16> {
    key.to_scancode().and_then(usage)
}

/// The key (USB HID usage) of a scan code of this system's.
fn usage(code: u32) -> Option<u16> {
    #[cfg(target_os = "macos")]
    return remotesync_input::keymap::from_mac(u16::try_from(code).ok()?);
    #[cfg(target_os = "linux")]
    return remotesync_input::keymap::from_evdev(u16::try_from(code).ok()?);
    #[cfg(windows)]
    {
        // Extended ones come with an E0 prefix. Pause is Num Lock's code
        // without it.
        let (scan, extended) = ((code & 0xFF) as u16, code & 0xFF00 == 0xE000);
        if (scan, extended) == (0x45, false) {
            return Some(0x48);
        }
        remotesync_input::keymap::from_pc_scan(scan, extended)
    }
}
