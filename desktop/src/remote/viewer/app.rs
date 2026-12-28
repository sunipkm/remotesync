//! The windows' event loop: the sessions' events, the windows', and the
//! session menu.

use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::window::{Window, WindowId};

use super::immersive::Immersive;
use super::session::{CONNECTING, Granted, Incoming, Pending, read_frames};
use super::stats::Stats;
use super::view::{View, usage_of};
use super::window::fit_to;
use crate::remote::clipboard::{self, Order};
use crate::remote::pointer::LocalPointer;
use crate::remote::timing::Timing;
use crate::remote::wire::{self, Hello, ToHost};
use crate::remote::{connecting, menu, playback};

/// The windows, one a monitor, and the sound.
pub(super) struct App {
    pub(super) views: Vec<View>,
    /// The window while the first session connects.
    pub(super) connecting: Option<connecting::Connecting>,
    /// Until the first session is granted (or refused).
    pub(super) pending: Option<Pending>,
    /// The host's sound, playing (it comes with the first session).
    pub(super) sound: Option<playback::Player>,
    /// Why the last session ended, when the host ended it.
    pub(super) ended: Option<String>,
    /// The session menu's settings: the bitrate (kbit/s), the sound, the
    /// statistics in the titles, the session button.
    pub(super) kbps: u32,
    /// The frame rate asked for.
    pub(super) fps: u32,
    pub(super) sound_on: bool,
    /// This computer's clipboard, watched on a thread while the host shares
    /// its own; and the session menu's switch.
    pub(super) clipboard: Option<std::sync::mpsc::Sender<Order>>,
    pub(super) clipboard_on: bool,
    /// Immersive mode, while it is on.
    pub(super) immersive: Option<Immersive>,
    /// The sound's codecs asked for (the first session's).
    pub(super) sounds: Vec<wire::AudioCodec>,
    pub(super) show_stats: bool,
    pub(super) button_shown: bool,
    /// This device's own pointer shows over the picture (else only the
    /// host's, which is in it).
    pub(super) pointer_shown: bool,
    /// The keyboard's modifiers, for the menu's shortcut.
    pub(super) modifiers: winit::keyboard::ModifiersState,
    /// The monitors, as the menu lists them.
    pub(super) monitor_names: Vec<String>,
}

impl App {
    /// The sessions were granted: a view for each, the first in the window
    /// that opened while connecting.
    fn start(&mut self, event_loop: &ActiveEventLoop, sessions: Vec<Granted>) {
        let Some(Pending {
            title,
            hello,
            connect,
            proxy,
        }) = self.pending.take()
        else {
            return;
        };
        let monitors = sessions
            .first()
            .map(|g| g.monitors.clone())
            .unwrap_or_default();
        self.monitor_names = monitors
            .iter()
            .enumerate()
            .map(|(i, m)| format!("Monitor {} ({})", i + 1, m.name))
            .collect();
        let several = sessions.len() > 1;
        for (n, g) in sessions.into_iter().enumerate() {
            let decoded = proxy.clone();
            let reader = g.reader;
            let reading = proxy.clone();
            if let Err(e) = std::thread::Builder::new()
                .name(format!("viewer-read-{n}"))
                .spawn(move || read_frames(reader, n, reading))
            {
                log::warn!("viewer: monitor {}: {e}", g.monitor + 1);
                continue;
            }
            // Asked again as it was, for its own monitor: the sound with the
            // first only.
            let again = Hello {
                monitor: Some(g.monitor),
                audio: if n == 0 {
                    hello.audio.clone()
                } else {
                    Vec::new()
                },
                clipboard: hello.clipboard && n == 0,
                ..hello.clone()
            };
            let name = monitors
                .get(g.monitor as usize)
                .map(|m| m.name.clone())
                .unwrap_or_default();
            self.views.push(View {
                title: if several {
                    format!("{title} — Monitor {} ({name})", g.monitor + 1)
                } else {
                    title.clone()
                },
                monitor: g.monitor as usize,
                live: g.live,
                acks: g.acks,
                fps_most: g.fps_most,
                clipboard: g.clipboard,
                platform: g.platform,
                immersive: None,
                button: None,
                stats: Stats::default(),
                local: LocalPointer::default(),
                hidden: false,
                size: g.size,
                input: g.input,
                asked_control: hello.control,
                controllable: false,
                requested: false,
                send: g.send,
                window: None,
                screen: None,
                wait_for_keyframe: false,
                relay_ends: None,
                open: true,
                arrived: Timing::new(Instant::now()),
                drawn: Timing::new(Instant::now()),
                decoded: Arc::new(move || {
                    let _ = decoded.send_event((n, Incoming::Decoded));
                }),
                reconnecting: false,
                again,
                connect: connect.clone(),
                proxy: proxy.clone(),
            });
        }
        self.watch_clipboard(&proxy);
        let mut adopt = self.connecting.take().map(|c| c.into_window());
        for (n, view) in self.views.iter_mut().enumerate() {
            if let Err(e) = view.open_window(event_loop, n, adopt.take()) {
                self.ended = Some(format!("could not open the window: {e:#}"));
                view.close();
            }
        }
        self.look_at_clipboard();
        self.exit_if_done(event_loop);
    }

    /// Starts watching this computer's clipboard, if the first session
    /// shares it.
    fn watch_clipboard(&mut self, proxy: &EventLoopProxy<(usize, Incoming)>) {
        if !self.views.first().is_some_and(|v| v.clipboard) || self.clipboard.is_some() {
            return;
        }
        let (to, orders) = std::sync::mpsc::channel();
        let proxy = proxy.clone();
        let send = move |text| proxy.send_event((0, Incoming::Copied(text))).is_ok();
        let watching = std::thread::Builder::new()
            .name("viewer-clipboard".into())
            .spawn(move || clipboard::watch(clipboard::System, false, &orders, send));
        match watching {
            Ok(_) => self.clipboard = Some(to),
            Err(e) => log::warn!("viewer: the clipboard is not shared: {e}"),
        }
    }

    fn order(&self, order: Order) {
        if let Some(to) = &self.clipboard {
            let _ = to.send(order);
        }
    }

    /// While one of the windows has the keyboard: text copied since goes to
    /// the host.
    fn look_at_clipboard(&self) {
        if self.focused() {
            self.order(Order::Look);
        }
    }

    /// Starts immersive mode, from view `n`'s window.
    fn start_immersive(&mut self, n: usize) {
        self.immersive = Some(Immersive::default());
        self.hold_keyboard(n);
    }

    /// Takes the keyboard for view `n`'s window, in immersive mode. If that
    /// fails, the mode ends, and the title says why.
    fn hold_keyboard(&mut self, n: usize) {
        let Some(mode) = &mut self.immersive else {
            return;
        };
        let Some(view) = self.views.get(n) else {
            return;
        };
        let Some(window) = &view.window else { return };
        let said = match mode.hold(window, n, &view.proxy) {
            Ok(()) => "Immersive Mode: hold both Shift keys to leave".to_string(),
            Err(e) => {
                log::warn!("viewer: immersive mode: {e:#}");
                self.immersive = None;
                format!("Immersive Mode is unavailable: {e:#}")
            }
        };
        for v in &mut self.views {
            v.immersive = Some(said.clone());
            v.retitle();
        }
    }

    fn leave_immersive(&mut self) {
        if self.immersive.take().is_none() {
            return;
        }
        for v in &mut self.views {
            // The Shift key that was held first, and whatever else.
            if v.input {
                v.tell(&ToHost::ReleaseAll);
            }
            v.immersive = None;
            v.retitle();
        }
    }

    fn focused(&self) -> bool {
        self.views
            .iter()
            .any(|v| v.window.as_ref().is_some_and(|w| w.has_focus()))
    }

    /// Ends the viewer once no session runs.
    fn exit_if_done(&self, event_loop: &ActiveEventLoop) {
        if self.pending.is_none() && self.views.iter().all(|v| !v.open) {
            exit(event_loop);
        }
    }

    /// Opens the session menu in view `n`'s window, at `at` (logical
    /// pixels from its top left), and does what was chosen.
    fn open_menu(&mut self, event_loop: &ActiveEventLoop, n: usize, at: (f64, f64)) {
        // The menu needs the pointer, and opens over the picture.
        if let Some(v) = self.views.get_mut(n) {
            v.local.left();
            v.hide_pointer(false);
        }
        let Some(view) = self.views.get(n) else {
            return;
        };
        let Some(window) = view.window.clone() else {
            return;
        };
        let state = self.menu_state(view, &window);
        if let Some(mode) = &mut self.immersive {
            mode.pause();
        }
        let chosen = match menu::show(&window, at, &state) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("viewer: the session menu: {e:#}");
                None
            }
        };
        // The shortcut's keys went to the host before the menu took them.
        if let Some(v) = self.views.get(n) {
            v.tell(&ToHost::ReleaseAll);
        }
        if let Some(choice) = chosen {
            self.choose(event_loop, n, &window, choice);
        }
        // (Unless that ended it, or the session.)
        self.hold_keyboard(n);
    }

    /// What the session menu shows in `view`'s window.
    fn menu_state(&self, view: &View, window: &Window) -> menu::State {
        menu::State {
            live: view.live,
            input: view.input,
            cad: view.platform != "macos",
            kbps: self.kbps,
            fps: self.fps,
            fps_most: view.fps_most,
            sound: self
                .views
                .first()
                .filter(|_| !self.sounds.is_empty())
                .map(|_| self.sound_on),
            clipboard: self
                .views
                .first()
                .is_some_and(|v| v.clipboard && v.open)
                .then_some(self.clipboard_on),
            immersive: self.immersive.is_some(),
            stats: self.show_stats,
            fullscreen: window.fullscreen().is_some(),
            monitors: if self.views.len() > 1 {
                self.monitor_names.clone()
            } else {
                Vec::new()
            },
            current: view.monitor,
            button: self.button_shown,
            pointer: self.pointer_shown,
            control: view.controllable.then_some(view.input),
        }
    }

    /// Does what was chosen in the session menu of view `n`'s `window`.
    fn choose(
        &mut self,
        event_loop: &ActiveEventLoop,
        n: usize,
        window: &Window,
        choice: menu::Choice,
    ) {
        use menu::Choice;
        match choice {
            Choice::CtrlAltDel => {
                if let Some(v) = self.views.get(n) {
                    v.tell(&ToHost::SecureAttention);
                }
            }
            Choice::Bitrate(kbps) => {
                self.kbps = kbps;
                for v in &mut self.views {
                    v.again.kbps = kbps;
                    if v.live {
                        v.tell(&ToHost::Bitrate(kbps));
                    }
                }
            }
            Choice::FrameRate(fps) => {
                self.fps = fps;
                for v in &mut self.views {
                    v.again.fps = fps;
                    if v.fps_most > 0 {
                        v.tell(&ToHost::FrameRate(fps));
                    }
                }
            }
            Choice::Sound(on) => {
                self.sound_on = on;
                if !on {
                    self.sound = None;
                }
                if let Some(v) = self.views.first_mut() {
                    v.again.audio = if on { self.sounds.clone() } else { Vec::new() };
                    v.tell(&ToHost::Sound(on));
                }
            }
            Choice::Clipboard(on) => {
                self.clipboard_on = on;
                self.order(Order::Share(on));
                if let Some(v) = self.views.first().filter(|v| v.clipboard) {
                    v.tell(&ToHost::ShareClipboard(on));
                }
                self.look_at_clipboard();
            }
            Choice::Immersive(true) => self.start_immersive(n),
            Choice::Immersive(false) => self.leave_immersive(),
            Choice::Stats(on) => {
                self.show_stats = on;
                for v in &mut self.views {
                    v.stats.on = on;
                    v.stats.next_ping = None;
                    v.retitle();
                }
            }
            Choice::Fullscreen(on) => {
                window.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
            }
            Choice::Monitor(m) => {
                if let Some(w) = self
                    .views
                    .iter()
                    .find(|v| v.monitor == m)
                    .and_then(|v| v.window.as_ref())
                {
                    w.focus_window();
                }
            }
            Choice::ReleaseKeys => {
                for v in &self.views {
                    v.tell(&ToHost::ReleaseAll);
                }
            }
            Choice::RequestControl => {
                if let Some(v) = self.views.get_mut(n) {
                    v.tell(&ToHost::RequestControl);
                    v.requested = true;
                    v.retitle();
                }
            }
            Choice::ReleaseControl => {
                if let Some(v) = self.views.get_mut(n) {
                    v.tell(&ToHost::ReleaseAll);
                    v.tell(&ToHost::ReleaseControl);
                    v.input = false;
                    v.requested = false;
                    v.retitle();
                }
            }
            // Applied before the loop waits again (`about_to_wait`).
            Choice::Pointer(on) => self.pointer_shown = on,
            Choice::Button(on) => {
                self.button_shown = on;
                for v in &self.views {
                    if let Some(b) = &v.button {
                        b.set_visible(on);
                    }
                }
            }
            Choice::Disconnect => {
                for v in &mut self.views {
                    if v.open {
                        v.tell(&ToHost::End);
                        v.close();
                    }
                }
                self.exit_if_done(event_loop);
            }
        }
    }
}

/// Ends the event loop, and with it the viewer.
fn exit(event_loop: &ActiveEventLoop) {
    #[cfg(target_os = "macos")]
    crate::remote::screen::keep_closed_windows();
    event_loop.exit();
}

/// The session menu's shortcut: ⌘⇧M on a Mac, Ctrl+Shift+M elsewhere.
fn is_menu_shortcut(event: &winit::event::KeyEvent, mods: winit::keyboard::ModifiersState) -> bool {
    use winit::keyboard::{KeyCode, PhysicalKey};
    let main = if cfg!(target_os = "macos") {
        mods.super_key()
    } else {
        mods.control_key()
    };
    event.state == ElementState::Pressed
        && !event.repeat
        && main
        && mods.shift_key()
        && event.physical_key == PhysicalKey::Code(KeyCode::KeyM)
}

impl ApplicationHandler<(usize, Incoming)> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Once the app is in the Dock, which gives it the bundle's icon.
        #[cfg(target_os = "macos")]
        connecting::dock_icon();
        if let Some(p) = &self.pending
            && self.connecting.is_none()
        {
            match connecting::Connecting::open(event_loop, &p.title) {
                Ok(c) => self.connecting = Some(c),
                Err(e) => log::warn!("viewer: no window while connecting: {e:#}"),
            }
        }
        for (n, view) in self.views.iter_mut().enumerate() {
            if view.open
                && view.window.is_none()
                && let Err(e) = view.open_window(event_loop, n, None)
            {
                self.ended = Some(format!("could not open the window: {e:#}"));
                view.close();
            }
        }
        self.exit_if_done(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, (n, event): (usize, Incoming)) {
        if n == CONNECTING {
            match event {
                Incoming::Ready(sessions) => self.start(event_loop, sessions),
                Incoming::Failed(why) => {
                    self.pending = None;
                    self.connecting = None;
                    self.ended = Some(why);
                    self.exit_if_done(event_loop);
                }
                _ => {}
            }
            return;
        }
        if matches!(event, Incoming::LeaveImmersive) {
            self.leave_immersive();
            return;
        }
        if let Incoming::Key { usage, down } = event {
            // (One that was on its way as the mode ended would stay down.)
            let focused = |v: &&View| v.window.as_ref().is_some_and(|w| w.has_focus());
            if self.immersive.is_some()
                && let Some(v) = self.views.iter().find(focused).or(self.views.get(n))
                && v.input
            {
                v.tell(&ToHost::Input(remotesync_input::Event::Key { usage, down }));
            }
            return;
        }
        let Some(view) = self.views.get_mut(n) else {
            return;
        };
        match event {
            Incoming::Frame {
                micros,
                keyframe,
                data,
            } => {
                view.show(keyframe, &data);
                // Taken: the host holds frames back while these lag.
                if view.acks {
                    view.tell(&ToHost::Received(micros));
                }
            }
            Incoming::AudioFormat {
                codec,
                rate,
                channels,
                config,
            } => {
                if !self.sound_on {
                    return;
                }
                self.sound = playback::Player::new(codec, rate, channels, &config)
                    .map_err(|e| log::warn!("viewer: no sound: {e:#}"))
                    .ok();
            }
            Incoming::Audio(data) => {
                if let Some(p) = self.sound.as_mut().filter(|_| self.sound_on) {
                    p.play(&data);
                }
            }
            Incoming::Pong(id) => {
                if let Some((sent, at)) = view.stats.ping
                    && sent == id
                {
                    view.stats.rtt = Some(at.elapsed());
                    view.stats.ping = None;
                    view.retitle();
                }
            }
            Incoming::Controllable(c) => {
                view.controllable = c;
                // For tests without anyone at the menu.
                if c && std::env::var_os("REMOTESYNC_REQUEST_CONTROL").is_some() {
                    view.tell(&ToHost::RequestControl);
                    view.requested = true;
                }
                view.retitle();
            }
            Incoming::Control(on) => {
                view.input = on;
                view.requested = false;
                view.retitle();
            }
            Incoming::Clipboard(text) => self.order(Order::Bring(text)),
            // (Lost meanwhile: the next session gets it, see `Again`.)
            Incoming::Copied(text) => {
                if view.open && view.clipboard && !view.reconnecting {
                    view.tell(&ToHost::Clipboard(text));
                }
            }
            Incoming::OpenMenu => {
                if let Some(w) = view.window.clone() {
                    let at = menu::below_button(&w);
                    self.open_menu(event_loop, n, at);
                }
            }
            // Only ever to `CONNECTING`; done above.
            Incoming::Ready(_)
            | Incoming::Failed(_)
            | Incoming::Key { .. }
            | Incoming::LeaveImmersive => {}
            Incoming::Decoded => {
                if let Some(w) = &view.window {
                    w.request_redraw();
                }
            }
            Incoming::Resized(width, height) => {
                view.size = (width, height);
                if let Some(s) = &mut view.screen {
                    s.picture(view.size);
                }
                if let Some(w) = &view.window {
                    fit_to(w, view.size);
                }
            }
            Incoming::Route(left) => {
                view.relay_ends = left.map(|s| Instant::now() + Duration::from_secs(u64::from(s)));
                view.retitle();
            }
            Incoming::Lost(why) => {
                // Closed here already, or waiting for its computer already.
                if view.open && !view.reconnecting {
                    view.reconnect(n, why);
                }
            }
            Incoming::Again(g) => {
                if !view.open {
                    return;
                }
                if let Err(e) = view.resume(n, *g) {
                    self.ended = Some(format!("{e:#}"));
                    view.close();
                    self.exit_if_done(event_loop);
                    return;
                }
                if n == 0 && view.clipboard {
                    if !self.clipboard_on {
                        view.tell(&ToHost::ShareClipboard(false));
                    }
                    let proxy = view.proxy.clone();
                    self.watch_clipboard(&proxy);
                    self.order(Order::Forget);
                    self.look_at_clipboard();
                }
            }
            Incoming::Ended(why) => {
                // Closed here already: nothing to say.
                if view.open {
                    self.ended = Some(why);
                    view.close();
                }
                self.exit_if_done(event_loop);
            }
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        // Before the windows' connection goes.
        self.immersive = None;
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Through the relay, the titles count down each second; with the
        // statistics shown, they change each second, and a ping goes every
        // two.
        let mut counting = false;
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        #[cfg(test)]
        if super::immersive::START.swap(false, std::sync::atomic::Ordering::Relaxed) {
            self.start_immersive(0);
        }
        let focused = self.focused();
        let controls = self.views.iter().any(|v| v.open && v.input);
        if let Some(mode) = &mut self.immersive {
            let (ends, look) = mode.unfocused(focused, now);
            wake = look;
            if ends || !controls {
                wake = None;
                self.leave_immersive();
            }
        }
        for view in self.views.iter_mut() {
            let look = view.update_pointer(self.pointer_shown, now);
            wake = [wake, look].into_iter().flatten().min();
            if view.stats.on && view.open {
                view.stats.tick(now);
                if view.live && view.stats.next_ping.is_none_or(|t| t <= now) {
                    view.stats.seq += 1;
                    let id = view.stats.seq;
                    view.stats.ping = Some((id, now));
                    view.stats.next_ping = Some(now + Duration::from_secs(2));
                    view.tell(&ToHost::Ping(id));
                }
                view.retitle();
                counting = true;
            } else if view.relay_ends.is_some() {
                view.retitle();
                counting = true;
            }
        }
        if let Some(c) = &self.connecting {
            c.tick();
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + connecting::FRAME));
            return;
        }
        let count = counting.then(|| Instant::now() + Duration::from_secs(1));
        event_loop.set_control_flow(
            [wake, count]
                .into_iter()
                .flatten()
                .min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
        );
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let WindowEvent::ModifiersChanged(m) = &event {
            self.modifiers = m.state();
        }
        // The window while connecting: closed, the viewer gives up.
        if let Some(c) = self.connecting.as_mut().filter(|c| c.id() == id) {
            match event {
                WindowEvent::CloseRequested => {
                    self.connecting = None;
                    self.pending = None;
                    exit(event_loop);
                }
                WindowEvent::RedrawRequested => c.draw(),
                _ => {}
            }
            return;
        }
        // The session button's own window (Windows, X11).
        if let Some(n) = self
            .views
            .iter()
            .position(|v| v.button.as_ref().and_then(|b| b.id()) == Some(id))
        {
            match event {
                WindowEvent::RedrawRequested => {
                    if let Some(b) = self.views.get_mut(n).and_then(|v| v.button.as_mut()) {
                        b.draw();
                    }
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(w) = self.views.get(n).and_then(|v| v.window.clone()) {
                        let at = menu::below_button(&w);
                        self.open_menu(event_loop, n, at);
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(n) = self
            .views
            .iter()
            .position(|v| v.window.as_ref().is_some_and(|w| w.id() == id))
        else {
            return;
        };
        // On Wayland, the window's keys are all there is.
        if let WindowEvent::KeyboardInput { event: key, .. } = &event
            && let Some(mode) = &mut self.immersive
            && let Some(usage) = usage_of(key.physical_key)
            && mode.key(usage, key.state == ElementState::Pressed)
        {
            self.leave_immersive();
            return;
        }
        if let WindowEvent::KeyboardInput { event: key, .. } = &event
            && self.immersive.is_none()
            && is_menu_shortcut(key, self.modifiers)
        {
            if let Some(w) = self.views.get(n).and_then(|v| v.window.clone()) {
                let at = menu::below_button(&w);
                self.open_menu(event_loop, n, at);
            }
            return;
        }
        let Some(view) = self.views.get_mut(n) else {
            return;
        };
        if let WindowEvent::CloseRequested = event {
            view.tell(&ToHost::End);
            view.close();
            self.exit_if_done(event_loop);
            return;
        }
        if let (WindowEvent::Resized(_), Some(b), Some(w)) = (&event, &view.button, &view.window) {
            b.place(w);
        }
        match (&event, &mut view.screen) {
            (WindowEvent::Resized(size), Some(s)) => s.resized(*size),
            (WindowEvent::RedrawRequested, Some(s)) => {
                let started = Instant::now();
                s.draw();
                let now = Instant::now();
                view.drawn.frame(now, false, 0, now - started);
            }
            _ => {}
        }
        let focused = matches!(event, WindowEvent::Focused(true));
        view.track_pointer(&event, self.button_shown);
        view.input_event(event);
        if focused {
            self.order(Order::Look);
        }
    }
}
