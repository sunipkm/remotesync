//! What the app and the API call: start, stop, arrange, options.

use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use remotesync_input::Desktop;

use remotesync_core::Locked;
use remotesync_core::service::{Flow, Who};

use super::*;

impl Kvm {
    /// Whether keyboard and mouse sharing's desktop still works here (see
    /// `desktop.rs`: a daemon restarts for a new session otherwise).
    pub(crate) fn desktop_working(&self) -> bool {
        self.kvm.desktop_working()
    }

    /// Starts keyboard and mouse sharing: the receiving service, the links
    /// to arranged devices and the pointer watcher. Once per process.
    pub fn start_keyboard_mouse(self: &Arc<Self>) {
        if self
            .kvm
            .started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        // An arrangement from before desks becomes the first desk.
        let migrated = {
            let mut cfg = self.node.config.locked();
            layout::migrate(&mut cfg.keyboard_mouse, self.node.id())
        };
        if migrated {
            let _ = self.node.save_config();
        }
        let me = Arc::downgrade(self);
        self.node
            .register_service(SERVICE, Flow::Both, Who::Own, move |conn| {
                let me = me.clone();
                async move {
                    if let Some(node) = me.upgrade()
                        && let Err(e) = node.receive_input(conn).await
                    {
                        log::info!("keyboard and mouse: {e:#}");
                    }
                }
            });
        // The arrangement, with names, and as devices from before names
        // swap it.
        for (service, named) in [(layout::SERVICE, true), (layout::SERVICE_V2, false)] {
            let me = Arc::downgrade(self);
            self.node
                .register_service(service, Flow::Both, Who::Own, move |conn| {
                    let me = me.clone();
                    async move {
                        if let Some(node) = me.upgrade()
                            && let Err(e) = node.answer_layout(conn, named).await
                        {
                            log::debug!("arrangement: {e:#}");
                        }
                    }
                });
        }
        // A desk's device disconnected: this one disconnects too.
        let me = Arc::downgrade(self);
        self.node.register_service(
            layout::DISCONNECT_SERVICE,
            Flow::Any,
            Who::Own,
            move |conn| {
                let me = me.clone();
                async move {
                    if let Some(node) = me.upgrade() {
                        node.disconnected_by(&conn.peer_id);
                    }
                    conn.stream.finish().await;
                }
            },
        );
        let node = self.clone();
        self.node.rt.spawn(async move { node.keep_layout().await });
        self.start_desk_awake();
        {
            let mut st = self.kvm.status.locked();
            match self.kvm.desktop() {
                Ok(d) => {
                    let a = d.access();
                    st.can_inject = a.inject;
                    st.can_capture = a.capture;
                    st.displays = self
                        .screens(d.as_ref())
                        .map(|s| s.rects.clone())
                        .unwrap_or_default();
                }
                Err(e) => st.unavailable = Some(e),
            }
        }
        let (tx, rx) = std_mpsc::channel();
        *self.kvm.events.locked() = Some(tx);
        let node = self.clone();
        self.node.rt.spawn(async move { node.keep_links().await });
        let node = self.clone();
        let _ = std::thread::Builder::new()
            .name("keyboard-mouse".into())
            .spawn(move || node.watch(rx));
    }

    /// Before quitting: tells every linked device. One whose keyboard and
    /// mouse are on this computer gets them back at once (as if touched),
    /// and if this computer's are on another, that one lets go of
    /// everything held and they come back here. Waits briefly for that to
    /// go out. (A crash or lost network can't say so: the other side
    /// notices the silence instead.)
    pub fn stop_keyboard_mouse(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        if !self.kvm.started.load(SeqCst) {
            return;
        }
        self.kvm.quit.send_replace(true);
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline
            && (self.kvm.receiving.load(SeqCst) > 0 || !self.kvm.released.load(SeqCst))
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Let the last messages leave before the process does.
        std::thread::sleep(Duration::from_millis(100));
    }

    /// Asleep: input goes back where it belongs, links end, and none are
    /// made again until awake (see `sleep/`).
    pub(crate) fn pause_keyboard_mouse(&self, paused: bool) {
        self.kvm.quit.send_replace(paused);
        if paused {
            self.kvm.links.locked().clear();
        } else {
            self.kvm
                .released
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Uses `desktop` for keyboard and mouse sharing instead of this
    /// computer's own (tests: a virtual display per node). Before
    /// [`Kvm::start_keyboard_mouse`]; false if it's too late.
    pub fn use_input_desktop(&self, desktop: Arc<dyn Desktop>) -> bool {
        self.kvm.desktop.set(Ok(desktop)).is_ok()
    }

    pub fn keyboard_mouse_status(&self) -> Status {
        let mut st = self.kvm.status.locked().clone();
        if let Ok(d) = self.kvm.desktop() {
            let a = d.access();
            st.can_inject = a.inject;
            st.can_capture = a.capture;
            if let Some(s) = self.screens(d.as_ref()) {
                st.displays = s.rects.clone();
            }
        }
        st
    }

    /// Asks the system for the permissions sharing needs (macOS).
    pub fn request_keyboard_mouse_access(&self) {
        if let Ok(d) = self.kvm.desktop() {
            d.request_access();
        }
    }

    /// Places `device`'s desktop box with its top-left at (x, y) in the
    /// desk in use, or takes it out (None). With no desk in use: the one it
    /// was last used in, or a new one.
    pub fn place_screen(&self, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        self.place(None, device, at)
    }

    /// The same in the desk `desk`, in use or not: a desk not in use stays
    /// so (and keeps when it was last used), and its devices get the
    /// change once reachable.
    pub fn place_screen_in(&self, desk: &str, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        self.place(Some(desk), device, at)
    }

    fn place(&self, desk: Option<&str>, device: &str, at: Option<(i32, i32)>) -> Result<()> {
        {
            let mut cfg = self.node.config.locked();
            if cfg.relation(device) != Some(remotesync_core::config::Relation::Device) {
                bail!("only devices of this account may share a keyboard and mouse");
            }
            let active = self.kvm.active.locked().clone();
            let km = &mut cfg.keyboard_mouse;
            // Its displays as known: as it said them on its link, else as
            // another desk has them; the placeholder only if neither.
            let known = self.kvm.said.locked().get(device).cloned().or_else(|| {
                km.desks
                    .iter()
                    .flat_map(|d| d.screens.iter())
                    .find(|s| s.device == device && s.displays != default_displays())
                    .map(|s| s.displays.clone())
            });
            let id = match desk {
                Some(d) if km.desks.iter().any(|x| x.id == d && x.is_listed()) => {
                    Some(d.to_string())
                }
                Some(_) => bail!("No such desk"),
                None => {
                    layout::desk_for(km, active.as_deref(), device, at.is_some(), self.node.id())
                }
            };
            let Some(id) = id else {
                return Ok(()); // taking out what isn't arranged
            };
            let in_use = desk.is_none() || active.as_deref() == Some(id.as_str());
            let desk = km
                .desks
                .iter_mut()
                .find(|d| d.id == id)
                .ok_or_else(|| anyhow::anyhow!("no such arrangement"))?;
            match (at, desk.screens.iter_mut().find(|s| s.device == device)) {
                (Some((x, y)), Some(s)) => {
                    s.x = x;
                    s.y = y;
                    if s.displays == default_displays()
                        && let Some(k) = known
                    {
                        s.displays = k;
                    }
                }
                (Some((x, y)), None) => {
                    desk.left.retain(|d| d != device);
                    desk.screens.push(Screen {
                        device: device.to_string(),
                        x,
                        y,
                        displays: known.unwrap_or_else(default_displays),
                    });
                }
                (None, _) => {
                    desk.screens.retain(|s| s.device != device);
                    if !desk.left.iter().any(|d| d == device) {
                        desk.left.push(device.to_string());
                    }
                }
            }
            let used = desk.used;
            self.layout_edited(desk);
            // Arranged, but not used while a session keeps it from being.
            if in_use && !self.in_session(desk) {
                // Arranged to be used: no longer disconnected, here or on
                // the desk's other devices (a choice newer than their
                // disconnection connects them again).
                if active.is_none() {
                    if km.disconnected.is_some() {
                        desk.chosen = desk.used;
                    }
                    km.disconnected = None;
                }
                *self.kvm.active.locked() = Some(id);
            } else {
                desk.used = used;
            }
        }
        self.node.save_config()?;
        self.leave_session_desk();
        self.forget_unarranged();
        self.node.notify();
        Ok(())
    }

    /// Keep this screen on while another device at the desk is used (or
    /// let it sleep on its own timer).
    pub fn set_keep_screens_on(&self, on: bool) -> Result<()> {
        self.node.config.locked().keyboard_mouse.let_screens_sleep = !on;
        self.node.save_config()?;
        self.node.notify();
        Ok(())
    }

    pub fn set_keyboard_mouse_options(
        &self,
        allow_control: bool,
        natural_mouse: bool,
        natural_trackpad: bool,
    ) -> Result<()> {
        // Whether this computer may be controlled is for whoever is at it:
        // not changed with the keyboard and mouse of the device controlling
        // it.
        let controlling = self.kvm.status.locked().controlled_by.clone();
        if let Some(by) = controlling
            && allow_control != self.node.config.locked().keyboard_mouse.allow_control
        {
            let name = self.node.device_name(&by).unwrap_or(by);
            bail!(
                "{name} controls this computer. Change this setting with the keyboard and mouse attached to this computer."
            );
        }
        {
            let mut cfg = self.node.config.locked();
            cfg.keyboard_mouse.allow_control = allow_control;
            cfg.keyboard_mouse.natural_scrolling_mouse = natural_mouse;
            cfg.keyboard_mouse.natural_scrolling_trackpad = natural_trackpad;
        }
        self.node.save_config()?;
        self.node.notify();
        Ok(())
    }
}
