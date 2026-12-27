//! The sharing side: follows the pointer from screen to screen.

use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remotesync_input::{Desktop, Event};

use remotesync_core::Locked;

use super::*;

/// A sharer that hears nothing for this long from the device its input
/// is on takes it back.
const SILENT_FOR: Duration = Duration::from_secs(3);

/// How often the places the pointer can leave are worked out again.
const EXITS_EVERY: Duration = Duration::from_millis(500);

/// How far inside the edge the pointer comes back when input is taken
/// back over there.
const HOME_INSET: i32 = 48;

/// Clipboard text larger than this doesn't follow the pointer.
const CLIPBOARD_MAX: usize = 1 << 20;

/// How often the sharing side looks at the pointer.
const POLL: Duration = Duration::from_millis(8);

pub(crate) fn clipboard_to_send() -> Option<String> {
    crate::console::clipboard_text().filter(|t| !t.is_empty() && t.len() <= CLIPBOARD_MAX)
}

/// Where input is, on the sharing side.
pub(crate) enum Where {
    Here,
    /// On `device`, with the capture that keeps it from this desktop;
    /// `home`: where the pointer comes back if input is taken back over
    /// there (just inside the edge it left by, desktop coordinates).
    Away {
        device: String,
        home: (i32, i32),
        capture: Box<dyn remotesync_input::Capture>,
    },
}

/// Input comes back here, with the pointer at `at` (desktop coordinates).
/// False if it wasn't away.
fn come_back(desktop: &Arc<dyn Desktop>, now: &mut Where, at: (i32, i32)) -> bool {
    let Where::Away { mut capture, .. } = std::mem::replace(now, Where::Here) else {
        return false;
    };
    // Where only the system can put the pointer back (Wayland), as it
    // lets go; elsewhere once the capture is dropped.
    let placed = capture.release_to(at.0, at.1);
    drop(capture);
    if !placed {
        let _ = desktop.warp(at.0, at.1);
    }
    true
}

/// The key for this computer in the arrangement's lookups.
pub(crate) const ME: &str = "";

impl Kvm {
    /// The sharing side: watches the pointer, moves input to the screen
    /// beyond the edge it reaches, and follows it from device to device.
    pub(crate) fn watch(self: Arc<Self>, events: std_mpsc::Receiver<(String, ToSource)>) {
        let Ok(desktop) = self.kvm.desktop() else {
            self.kvm
                .released
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        Watcher {
            kvm: self,
            desktop,
            target: Arc::default(),
            now: Where::Here,
            warned: false,
            last_exits: Instant::now() - EXITS_EVERY,
            armed: true,
            ended_said: false,
        }
        .run(&events)
    }

    /// Whether `device`, which input is on, is gone, and whether input comes
    /// back here: the device went away, or the system took input back.
    fn comes_back(&self, device: &str, capture: &dyn remotesync_input::Capture) -> (bool, bool) {
        let silent = self
            .kvm
            .heard
            .locked()
            .get(device)
            .is_none_or(|t| t.elapsed() > SILENT_FOR);
        // A device that answers at once didn't: asleep, or gone.
        let unanswered = self.kvm.quick.locked().contains(device)
            && self
                .kvm
                .entered
                .locked()
                .get(device)
                .is_some_and(|t| t.elapsed() > ENTER_ACK);
        if unanswered {
            log::info!("keyboard and mouse: {device} did not answer, input back here");
        } else if silent {
            log::info!("keyboard and mouse: {device} went quiet, input back here");
        }
        if silent || unanswered {
            self.kvm.entered.locked().remove(device);
            self.kvm
                .cool
                .locked()
                .insert(device.to_string(), Instant::now() + COOL_DOWN);
        }
        let silent = silent || unanswered;
        // Not at the desk in use any more (disconnected, or
        // another desk chosen): no edge leads back.
        let parted = self.placement(device).is_none();
        let gone = silent || !self.kvm.links.locked().contains_key(device);
        let escaped = self
            .kvm
            .escape
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        if escaped {
            log::info!("keyboard and mouse: escape keys, input back here from {device}");
            self.kvm
                .cool
                .locked()
                .insert(device.to_string(), Instant::now() + COOL_DOWN);
        }
        (gone, gone || escaped || parted || capture.ended())
    }

    /// At an edge with a reachable screen beyond it: hands input over.
    fn try_leave(
        self: &Arc<Self>,
        desktop: &Arc<dyn Desktop>,
        target: &Arc<Mutex<String>>,
        warned: &mut bool,
    ) -> Option<Where> {
        if self.arranged_screens().is_empty() {
            return None;
        }
        let (natural_mouse, natural_trackpad) = {
            let cfg = self.node.config.locked();
            (
                cfg.keyboard_mouse.natural_scrolling_mouse,
                cfg.keyboard_mouse.natural_scrolling_trackpad,
            )
        };
        let screens = self.screens(desktop.as_ref())?;
        let (b, mine) = (screens.b, &screens.pixels);
        let (px, py) = desktop.pointer().ok()?;
        let local = (px - b.x, py - b.y);
        // The display the pointer is on, and the edges of it the pointer is
        // at with none of this computer's displays beyond.
        let (on, placed) = mine
            .iter()
            .zip(&screens.rects)
            .find(|(d, _)| d.contains(local))
            .map(|(d, r)| (*d, *r))?;
        let all = self.arrangement(&screens.rects);
        let others: Vec<(String, Rect)> = all
            .into_iter()
            .filter(|(k, _)| *k != ME && self.reachable(k))
            .collect();
        let (edge, (device, entry)) = EDGES
            .iter()
            .filter(|e| e.holds(&on, local) && !mine.iter().any(|d| d.contains(e.beyond(local))))
            .find_map(|&e| {
                crossing(&placed, e, screens.to_units(local), &others).map(|c| (e, c))
            })?;
        // Just inside the edge it leaves by, on the same display.
        let home = {
            let out = edge.beyond(local);
            let (ix, iy) = (
                local.0 - (out.0 - local.0) * HOME_INSET,
                local.1 - (out.1 - local.1) * HOME_INSET,
            );
            (
                b.x + ix.clamp(on.x, on.x + on.width - 1),
                b.y + iy.clamp(on.y, on.y + on.height - 1),
            )
        };
        let o = self.placement(&device)?;
        let (ex, ey) = (entry.0 - o.0, entry.1 - o.1);
        *target.locked() = device.clone();
        let capture = {
            let node = self.clone();
            let target = target.clone();
            // Modifiers held (bits: left Ctrl, Shift, Alt, Super, then the
            // right ones), for the escape keys.
            let mut mods = 0u8;
            desktop.capture(Box::new(move |e| {
                if let Event::Key { usage, down } = e
                    && (0xE0..=0xE7).contains(&usage)
                {
                    let bit = 1u8 << (usage - 0xE0);
                    if down {
                        mods |= bit;
                    } else {
                        mods &= !bit;
                    }
                    if down && (mods | mods >> 4) & ESCAPE == ESCAPE {
                        node.kvm
                            .escape
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
                let e = match e {
                    Event::Wheel { dx, dy, trackpad }
                        if (trackpad && natural_trackpad) || (!trackpad && natural_mouse) =>
                    {
                        Event::Wheel {
                            dx: -dx,
                            dy: -dy,
                            trackpad,
                        }
                    }
                    e => e,
                };
                if matches!(e, Event::Key { down: true, .. }) {
                    node.kvm
                        .keys_sent
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let device = target.locked().clone();
                node.send_to(&device, ToTarget::Input(e));
            }))
        };
        let capture = match capture {
            Ok(c) => c,
            Err(e) => {
                if !*warned {
                    log::warn!("keyboard and mouse: {e:#}");
                    *warned = true;
                }
                return None;
            }
        };
        *warned = false;
        self.handed_to(&device);
        let entered = self.send_to(
            &device,
            ToTarget::Enter {
                x: ex,
                y: ey,
                clipboard: clipboard_to_send(),
            },
        );
        if !entered {
            return None; // dropping the capture gives input back
        }
        log::info!(
            "keyboard and mouse: to {} through the {edge:?} edge at {local:?}",
            remotesync_core::identity::short_id(&device)
        );
        self.set_controlling(Some(device.clone()));
        Some(Where::Away {
            device,
            home,
            capture,
        })
    }

    fn set_controlling(&self, device: Option<String>) {
        let was = std::mem::replace(&mut self.kvm.status.locked().controlling, device.clone());
        let keys = self
            .kvm
            .keys_sent
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        if let Some(was) = was
            && device.as_deref() != Some(&was)
        {
            log::info!(
                "keyboard and mouse: {keys} keys sent to {}",
                remotesync_core::identity::short_id(&was)
            );
        }
        self.node.notify();
    }

    pub(crate) fn set_controlled_by(&self, device: Option<String>) {
        self.kvm.status.locked().controlled_by = device;
        self.node.notify();
    }
}

/// The sharing side, on its thread.
struct Watcher {
    kvm: Arc<Kvm>,
    desktop: Arc<dyn Desktop>,
    /// Where the capture sends input: the device it's on now.
    target: Arc<Mutex<String>>,
    now: Where,
    /// That input can't be captured was logged.
    warned: bool,
    last_exits: Instant,
    /// Input may leave through an edge (see [`Watcher::step`]).
    armed: bool,
    ended_said: bool,
}

impl Watcher {
    fn run(mut self, events: &std_mpsc::Receiver<(String, ToSource)>) {
        loop {
            // The desktop session ended under this process: a daemon starts
            // again for the next one (an app goes with its session).
            if !self.ended_said && !self.desktop.alive() {
                self.ended_said = true;
                self.call_back();
                remotesync_core::desktop::session_ended(&self.kvm.node);
            }
            // Quitting: input comes back here, and stays.
            if *self.kvm.kvm.quit.borrow() {
                self.call_back();
                self.kvm
                    .kvm
                    .released
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(POLL);
                continue;
            }
            // Messages from the device input is on.
            while let Ok((device, m)) = events.try_recv() {
                if !matches!(&self.now, Where::Away { device: d, .. } if *d == device) {
                    continue;
                }
                self.message(&device, m);
            }
            // Where the pointer can leave (barriers, where the system wants
            // them).
            if self.last_exits.elapsed() >= EXITS_EVERY {
                self.last_exits = Instant::now();
                self.set_exits();
            }
            self.step();
            std::thread::sleep(POLL);
        }
    }

    /// Input comes back here if it is away, and the device it is on hears
    /// so.
    fn call_back(&mut self) {
        if let Where::Away { device, home, .. } = &self.now {
            self.kvm.send_to(device, ToTarget::Leave);
            let home = *home;
            come_back(&self.desktop, &mut self.now, home);
            self.kvm.set_controlling(None);
        }
    }

    /// A message from `device`, which input is on.
    fn message(&mut self, device: &str, m: ToSource) {
        match m {
            ToSource::AtEdge {
                edge,
                x,
                y,
                clipboard,
            } => {
                self.at_edge(device, edge, (x, y), clipboard);
            }
            // Touched over there: it's in charge now. Input comes
            // back here, without taking the pointer over.
            ToSource::TakenBack { clipboard } => {
                if let Some(text) = &clipboard {
                    crate::console::set_clipboard_text(text);
                }
                if let Where::Away { home, .. } = self.now {
                    come_back(&self.desktop, &mut self.now, home);
                }
                self.kvm.set_controlling(None);
            }
            _ => {}
        }
    }

    /// The pointer pushes out of `device` through `edge` at (`x`, `y`): to
    /// what lies beyond. None if nothing does (input stays).
    fn at_edge(
        &mut self,
        device: &str,
        edge: Edge,
        (x, y): (i32, i32),
        clipboard: Option<String>,
    ) -> Option<()> {
        let screens = self.kvm.screens(self.desktop.as_ref())?;
        let origin = self.kvm.placement(device)?;
        let at = (origin.0 + x, origin.1 + y);
        let all = self.kvm.arrangement(&screens.rects);
        // The display it's pushing out of.
        let from = all
            .iter()
            .find(|(k, r)| *k == device && r.contains(at))
            .map(|e| e.1)?;
        let beyond: Vec<(String, Rect)> = all
            .into_iter()
            .filter(|(k, _)| *k == ME || (*k != device && self.kvm.reachable(k)))
            .collect();
        // (Nothing beyond that point: input stays.)
        let (next, entry) = crossing(&from, edge, at, &beyond)?;
        let o = self.kvm.placement(&next)?;
        let (ex, ey) = (entry.0 - o.0, entry.1 - o.1);
        self.kvm.send_to(device, ToTarget::Leave);
        if let Some(text) = &clipboard {
            crate::console::set_clipboard_text(text);
        }
        log::info!(
            "keyboard and mouse: {} through its {edge:?} edge at ({x}, {y}) to {}",
            remotesync_core::identity::short_id(device),
            if next == ME {
                "here".to_string()
            } else {
                remotesync_core::identity::short_id(&next).to_string()
            }
        );
        if next == ME {
            come_back(&self.desktop, &mut self.now, screens.to_desktop((ex, ey)));
            self.armed = false;
            self.kvm.set_controlling(None);
        } else {
            *self.target.locked() = next.clone();
            let clipboard = clipboard.or_else(clipboard_to_send);
            self.kvm.handed_to(&next);
            self.kvm.send_to(
                &next,
                ToTarget::Enter {
                    x: ex,
                    y: ey,
                    clipboard,
                },
            );
            if let Where::Away { device, .. } = &mut self.now {
                *device = next.clone();
            }
            self.kvm.set_controlling(Some(next));
        }
        Some(())
    }

    fn set_exits(&self) {
        if let Some(screens) = self.kvm.screens(self.desktop.as_ref()) {
            let others: Vec<Rect> = self
                .kvm
                .arrangement(&screens.rects)
                .into_iter()
                .filter(|(k, _)| *k != ME)
                .map(|(_, r)| r)
                .collect();
            self.desktop.set_exits(&exits(&screens, &others));
        }
    }

    /// One look at the pointer, or at the device input is on.
    fn step(&mut self) {
        match &self.now {
            Where::Away {
                device,
                home,
                capture,
            } => {
                let (gone, back) = self.kvm.comes_back(device, capture.as_ref());
                if back {
                    if !gone {
                        self.kvm.send_to(device, ToTarget::Leave);
                    }
                    let home = *home;
                    come_back(&self.desktop, &mut self.now, home);
                    self.kvm.set_controlling(None);
                }
            }
            // Another computer's keyboard and mouse are on this one:
            // it doesn't share its own until they leave or it's
            // touched (the receiving side tells which).
            Where::Here if self.kvm.kvm.status.locked().controlled_by.is_some() => {
                self.armed = false;
            }
            // Input that just came or went through an edge left the
            // pointer by it: this computer shares again once its
            // pointer has been clear of every edge (else input would
            // bounce straight back).
            Where::Here if !self.armed => {
                self.kvm
                    .kvm
                    .escape
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.armed = !self
                    .kvm
                    .screens(self.desktop.as_ref())
                    .is_some_and(|s| near_outer_edge(self.desktop.as_ref(), &s));
            }
            Where::Here => {
                if let Some(w) = self
                    .kvm
                    .try_leave(&self.desktop, &self.target, &mut self.warned)
                {
                    self.now = w;
                }
            }
        }
    }
}
