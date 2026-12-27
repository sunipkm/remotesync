//! A call in progress, as the app and the command line hold it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use remotesync_core::service::relay::Link;

use super::wire::Msg;
use super::{Event, Events, send, share, video};

/// A call in progress: muting, hanging up.
pub struct Control {
    muted: AtomicBool,
    pub(super) hung_up: AtomicBool,
    /// Ended (said once).
    over: AtomicBool,
    events: Events,
    /// Every link of the call: while it rings, one for each device rung.
    pub(super) links: Mutex<Vec<Arc<Link>>>,
    /// The other device, once connected (a name or ID).
    pub(super) peer: Mutex<Option<String>>,
    /// This side's share, while it runs.
    sharing: Mutex<Option<share::Sharing>>,
    /// This side's camera, while it is sent.
    camera: Mutex<Option<video::Sending>>,
    /// The other side's video, while it comes.
    watching: Mutex<Option<video::Receiving>>,
    /// Where frames go (the call's window, while open).
    sink: Mutex<Option<video::Sink>>,
}

impl Control {
    pub(super) fn new(events: Events) -> Arc<Control> {
        Arc::new(Control {
            muted: AtomicBool::new(false),
            hung_up: AtomicBool::new(false),
            over: AtomicBool::new(false),
            events,
            links: Mutex::new(Vec::new()),
            peer: Mutex::new(None),
            sharing: Mutex::new(None),
            camera: Mutex::new(None),
            watching: Mutex::new(None),
            sink: Mutex::new(None),
        })
    }

    /// The other device, once connected.
    fn connected_peer(&self) -> Result<String> {
        self.peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("The call is not connected"))
    }

    /// Frames to wherever [`Control::set_video_sink`] says, while the call
    /// lasts.
    fn frames(self: &Arc<Self>) -> video::Sink {
        let c = Arc::downgrade(self);
        Arc::new(move |f| {
            let sink = c
                .upgrade()
                .and_then(|c| c.sink.lock().unwrap_or_else(|e| e.into_inner()).clone());
            if let Some(sink) = sink {
                sink(f);
            }
        })
    }

    /// Where the call's frames go (None: nowhere); both sides' next frames
    /// are keyframes, for a decoder starting.
    pub fn set_video_sink(&self, sink: Option<video::Sink>) {
        let on = sink.is_some();
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
        if on {
            self.video_keyframes();
        }
    }

    /// Asks for keyframes from this side's camera and the other side's.
    pub fn video_keyframes(&self) {
        if let Some(c) = self
            .camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.keyframe();
        }
        if let Some(w) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            w.keyframe();
        }
    }

    /// Turns this side's camera on (sent to the other device) or off.
    /// Reported as [`Event::Camera`].
    pub fn set_camera(self: &Arc<Self>, home: &std::path::Path, on: bool) -> Result<()> {
        let mut camera = self.camera.lock().unwrap_or_else(|e| e.into_inner());
        if !on {
            if let Some(c) = camera.as_ref() {
                log::info!("call: turning the camera off");
                c.stop();
            }
            return Ok(());
        }
        if camera.is_some() {
            return Ok(());
        }
        let peer = self.connected_peer()?;
        log::info!("call: sending the camera to {peer}");
        let c = self.clone();
        let started = video::start(
            home,
            &peer,
            self.frames(),
            Box::new(move |why| {
                log::info!(
                    "call: the camera stopped ({})",
                    if why.is_empty() { "turned off" } else { &why }
                );
                c.camera.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::Camera { on: false, why });
            }),
        )?;
        *camera = Some(started);
        drop(camera);
        self.say(Event::Camera {
            on: true,
            why: String::new(),
        });
        Ok(())
    }

    /// Whether this side's camera is sent.
    pub fn camera_on(&self) -> bool {
        self.camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Takes the other device's video (its parked stream `id`). Reported as
    /// [`Event::PeerVideo`].
    pub fn take_video(self: &Arc<Self>, home: &std::path::Path, id: u64) -> Result<()> {
        if self.is_over() {
            bail!("No call is in progress");
        }
        let c = self.clone();
        let receiving = video::receive(
            home,
            id,
            self.frames(),
            Box::new(move || {
                c.watching.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::PeerVideo { on: false });
            }),
        )?;
        if let Some(old) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(receiving)
        {
            old.stop();
        }
        self.say(Event::PeerVideo { on: true });
        Ok(())
    }

    /// Shares a screen or a window with the other device: the system's
    /// picker first. Reported as [`Event::Sharing`].
    pub fn share(self: &Arc<Self>, home: &std::path::Path) -> Result<()> {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "The call is not connected, or the other device requires a newer RemoteSync"
                )
            })?;
        let mut sharing = self.sharing.lock().unwrap_or_else(|e| e.into_inner());
        if sharing.is_some() {
            return Ok(());
        }
        let c = self.clone();
        log::info!("call: sharing with {peer}");
        let news = {
            let c = self.clone();
            Arc::new(move |n: share::News| match n {
                share::News::Requested => c.say(Event::ControlRequested),
                share::News::Control(on) => c.say(Event::Controlled { on }),
            }) as share::Notify
        };
        let started = share::start(
            home,
            &peer,
            news,
            Box::new(move |why| {
                log::info!(
                    "call: the share ended ({})",
                    if why.is_empty() { "stopped" } else { &why }
                );
                c.sharing.lock().unwrap_or_else(|e| e.into_inner()).take();
                c.say(Event::Sharing { on: false, why });
            }),
        )?;
        *sharing = Some(started);
        drop(sharing);
        self.say(Event::Sharing {
            on: true,
            why: String::new(),
        });
        Ok(())
    }

    /// Answers the other device's request to control the shared screen.
    pub fn answer_control(&self, allow: bool) -> Result<()> {
        match self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(s) => s.answer_control(allow),
            None => bail!("Nothing is shared"),
        }
    }

    /// Takes control of the shared screen back.
    pub fn take_back_control(&self) {
        if let Some(s) = self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            s.take_back();
        }
    }

    /// Whether this side shares.
    pub fn is_sharing(&self) -> bool {
        self.sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Stops this side's share, if one runs.
    pub fn stop_sharing(&self) {
        match self
            .sharing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(s) => {
                log::info!("call: stopping the share");
                s.stop();
            }
            None => log::debug!("call: no share to stop"),
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Hangs up (or, while ringing, gives up). The call says it ended once
    /// its sound has stopped (a recording finished, the echo canceller
    /// unloaded).
    pub fn hang_up(&self) {
        self.hung_up.store(true, Ordering::Relaxed);
        let links = std::mem::take(&mut *self.links.lock().unwrap_or_else(|e| e.into_inner()));
        for l in links {
            let _ = send(&l, &Msg::End);
            l.close();
        }
    }

    /// The call is over: said once. Video ends with it.
    pub(super) fn end(&self, why: String) {
        if let Some(c) = self
            .camera
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.stop();
        }
        if let Some(w) = self
            .watching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            w.stop();
        }
        if !self.over.swap(true, Ordering::Relaxed) {
            (self.events)(Event::Ended { why });
        }
    }

    /// The call's thread is done: its end, unless said already (a hang-up
    /// while ringing makes the wait fail: no error).
    pub(super) fn finish(&self, done: Result<()>) {
        match done {
            Err(_) if self.hung_up.load(Ordering::Relaxed) => self.end(String::new()),
            Err(e) => self.end(format!("{e:#}")),
            Ok(()) => self.end(String::new()),
        }
    }

    pub fn is_over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    pub(super) fn say(&self, e: Event) {
        if !self.is_over() {
            (self.events)(e);
        }
    }
}
