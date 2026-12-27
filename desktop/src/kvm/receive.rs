//! The receiving side: injects what arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use remotesync_input::{Desktop, Event};
use tokio::io::WriteHalf;
use tokio::sync::{mpsc, watch};

use remotesync_core::Locked;
use remotesync_core::service::ServiceConn;
use remotesync_core::transport::Stream;

use super::*;

/// Moved this far from where input left it: touched here (pixels).
const TOUCH_MOVE: i32 = 3;

/// How long after injecting the pointer has to stay put to tell a touch
/// here from input still arriving (macOS posts asynchronously).
const SETTLE: Duration = Duration::from_millis(60);

/// How often the receiving side looks for its own mouse being used.
const TOUCH_CHECK: Duration = Duration::from_millis(25);

impl Kvm {
    /// The receiving side of one sharing device's link.
    pub(crate) async fn receive_input(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let mut stream = conn.stream;
        let allowed = self.node.config.locked().keyboard_mouse.allow_control;
        let desktop = self.kvm.desktop();
        let refusal = match (&desktop, allowed) {
            (Err(e), _) => Some(e.clone()),
            (Ok(_), false) => Some("Not allowed".into()),
            (Ok(d), true) if !d.access().inject => Some("Input permissions required".into()),
            _ => None,
        };
        if let Some(why) = refusal {
            write_frame(&mut stream, &ToSource::Refused(why)).await?;
            // Finished, not dropped: a dropped stream is reset, and the
            // refusal would never arrive.
            stream.finish().await;
            return Ok(());
        }
        let (mut rd, mut wr) = tokio::io::split(stream);
        let Ok(desktop) = desktop else {
            return Ok(());
        };
        let displays = self
            .screens(desktop.as_ref())
            .map(|s| s.rects.clone())
            .unwrap_or_default();
        write_frame(&mut wr, &ToSource::Ready { displays }).await?;

        // Frames from the sharer, read on their own (reading isn't safe to
        // interrupt); the stream ends when the sharer goes away.
        let (ftx, mut frames) = mpsc::unbounded_channel::<ToTarget>();
        let reader = tokio::spawn(async move {
            while let Ok(m) = read_frame::<_, ToTarget>(&mut rd).await {
                if ftx.send(m).is_err() {
                    break;
                }
            }
        });
        let mut tick = tokio::time::interval(TOUCH_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut receiving = Receiving {
            kvm: self.clone(),
            device,
            desktop,
            wr,
            here: None,
            reported: None,
            placed: None,
            drift: None,
            keys_typed: 0,
            lost_said: false,
            last_alive: Instant::now(),
        };
        let mut quit = self.kvm.quit.subscribe();
        self.kvm
            .receiving
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = receiving.run(&mut frames, &mut tick, &mut quit).await;
        reader.abort();
        self.kvm
            .receiving
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        // Gone: let go of anything held.
        let d = receiving.desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        if self.kvm.status.locked().controlled_by.as_deref() == Some(receiving.device.as_str()) {
            self.set_controlled_by(None);
        }
        result
    }
}

/// One sharing device's link, and its input while it is here.
struct Receiving {
    kvm: Arc<Kvm>,
    /// The sharing device.
    device: String,
    desktop: Arc<dyn Desktop>,
    wr: WriteHalf<Stream>,
    /// While input is here: the clipboard text it brought (to tell whether
    /// it changed here).
    here: Option<Option<String>>,
    /// The edge already reported (once per push).
    reported: Option<Edge>,
    /// Where input last put the pointer, and when (a move from there is
    /// this computer's own mouse).
    placed: Option<((i32, i32), Instant)>,
    /// Where the pointer was seen away from `placed`, last check: moving
    /// on from there is a hand on the mouse; staying, the system settling.
    drift: Option<(i32, i32)>,
    keys_typed: u32,
    lost_said: bool,
    last_alive: Instant,
}

impl Receiving {
    /// Until the sharer goes away, this computer quits or no longer allows
    /// control, or the link fails.
    async fn run(
        &mut self,
        frames: &mut mpsc::UnboundedReceiver<ToTarget>,
        tick: &mut tokio::time::Interval,
        quit: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            // Locked here (the lock screen ignores input from elsewhere),
            // or the desktop session ended: input goes back to the sharer,
            // and is sent back as it comes, until that's over.
            // The same for a device this computer disconnected from.
            let left = self.kvm.disconnected_from(&self.device);
            if self.blocked(left)
                && let Some(brought) = self.here.take()
            {
                self.give_back(left, brought).await?;
            }
            // Quitting, asleep, or control no longer allowed here (it's
            // checked as it runs, not only as a link starts).
            let disallowed = !self.kvm.node.config.locked().keyboard_mouse.allow_control;
            if *quit.borrow_and_update() || disallowed {
                // Input on this computer goes back to its owner.
                if let Some(brought) = self.here.take() {
                    self.stop(disallowed, brought).await;
                }
                return Ok(());
            }
            let m = tokio::select! {
                _ = quit.changed() => continue,
                m = frames.recv() => match m {
                    Some(m) => m,
                    None => return Ok(()),
                },
                _ = tick.tick() => {
                    self.look_for_touch().await?;
                    continue;
                }
            };
            match m {
                ToTarget::Enter { x, y, clipboard } => {
                    self.enter(left, (x, y), clipboard).await?;
                }
                ToTarget::Input(e) => self.input(e).await?,
                ToTarget::Leave => self.leave().await,
            }
        }
    }

    /// Whether input can't be taken here; `left`: this computer
    /// disconnected from the sharer.
    fn blocked(&self, left: bool) -> bool {
        left || self.desktop.locked() || !self.desktop.alive()
    }

    /// Lets go of every key and button held here: input is elsewhere.
    async fn let_go(&self) {
        let d = self.desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        self.kvm.set_controlled_by(None);
    }

    /// Tells the sharer that input goes back to it, with the clipboard's
    /// text if it changed from what input `brought`.
    async fn taken_back(&mut self, brought: Option<String>) -> Result<()> {
        let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
        write_frame(&mut self.wr, &ToSource::TakenBack { clipboard }).await
    }

    /// Input can't stay here (see [`Receiving::blocked`]).
    async fn give_back(&mut self, left: bool, brought: Option<String>) -> Result<()> {
        self.reported = None;
        self.placed = None;
        self.let_go().await;
        log::info!(
            "keyboard and mouse: {}, input back to {}",
            if left {
                "disconnected from the desk"
            } else if self.desktop.alive() {
                "the screen locked"
            } else {
                "the desktop session ended"
            },
            self.device
        );
        self.taken_back(brought).await
    }

    /// The link ends here, with input on this computer.
    async fn stop(&mut self, disallowed: bool, brought: Option<String>) {
        self.let_go().await;
        log::info!(
            "keyboard and mouse: {}, input back to {}",
            if disallowed {
                "control turned off here"
            } else {
                "stopping"
            },
            self.device
        );
        let _ = self.taken_back(brought).await;
    }

    /// Whether this computer's own mouse is used while input is here: it is
    /// in charge again then. Tells the sharer from time to time that this
    /// device is there.
    async fn look_for_touch(&mut self) -> Result<()> {
        if self.here.is_some() && self.last_alive.elapsed() >= ALIVE_EVERY {
            self.last_alive = Instant::now();
            write_frame(&mut self.wr, &ToSource::Alive).await?;
        }
        let Some((at, when)) = self.placed else {
            return Ok(());
        };
        if self.here.is_none() || when.elapsed() < SETTLE {
            return Ok(());
        }
        let d = self.desktop.clone();
        let Ok(Ok(p)) = tokio::task::spawn_blocking(move || d.pointer()).await else {
            return Ok(());
        };
        if (p.0 - at.0).abs() + (p.1 - at.1).abs() <= TOUCH_MOVE {
            self.drift = None;
            return Ok(());
        }
        match self.drift {
            // Moved once, then still: the system settling where
            // it put the pointer (macOS after a warp, Windows'
            // rounding), not a hand on the mouse. That's where
            // input is now.
            Some(q) if (p.0 - q.0).abs() + (p.1 - q.1).abs() <= 1 => {
                self.placed = Some((p, Instant::now()));
                self.drift = None;
                return Ok(());
            }
            None => {
                self.drift = Some(p);
                return Ok(());
            }
            // Still moving: a hand on this computer's mouse.
            Some(_) => {}
        }
        // Touched here: this computer is in charge again.
        let brought = self.here.take().flatten();
        self.reported = None;
        self.placed = None;
        self.let_go().await;
        log::info!(
            "keyboard and mouse: taken back from {} ({} keys typed here)",
            self.device,
            self.keys_typed
        );
        self.keys_typed = 0;
        self.taken_back(brought).await
    }

    /// Input comes here, with the pointer at `at` (arrangement units,
    /// relative to this computer's box).
    async fn enter(
        &mut self,
        left: bool,
        (x, y): (i32, i32),
        clipboard: Option<String>,
    ) -> Result<()> {
        if self.blocked(left) {
            let msg = ToSource::TakenBack { clipboard: None };
            return write_frame(&mut self.wr, &msg).await;
        }
        // At once: the sharer gives input back if this doesn't
        // come (see ENTER_ACK).
        write_frame(&mut self.wr, &ToSource::Alive).await?;
        if let Some(text) = &clipboard {
            crate::console::set_clipboard_text(text);
        }
        let d = self.desktop.clone();
        let node = self.kvm.clone();
        let at = tokio::task::spawn_blocking(move || {
            // A display gone dark wakes (macOS doesn't for
            // posted input).
            crate::console::user_active();
            // Onto a display, the nearest to the point.
            if let Some(s) = node.screens(d.as_ref()) {
                let (x, y) = s.to_desktop((x, y));
                let _ = d.warp(x, y);
            }
            d.pointer().ok()
        })
        .await
        .ok()
        .flatten();
        self.here = Some(clipboard);
        self.reported = None;
        self.lost_said = false;
        self.placed = at.map(|p| (p, Instant::now()));
        self.drift = None;
        self.kvm.set_controlled_by(Some(self.device.clone()));
        Ok(())
    }

    /// The sharer's input, injected here.
    async fn input(&mut self, e: Event) -> Result<()> {
        if self.here.is_none() {
            return Ok(());
        }
        if matches!(e, Event::Key { down: true, .. }) {
            self.keys_typed += 1;
        }
        let d = self.desktop.clone();
        let node = self.kvm.clone();
        let (pos, screens) =
            tokio::task::spawn_blocking(move || (d.inject(&e), node.screens(d.as_ref()))).await?;
        match (&pos, &mut self.placed) {
            (Ok(p), _) => {
                self.placed = Some((*p, Instant::now()));
                self.drift = None;
            }
            (Err(_), Some(pl)) => pl.1 = Instant::now(),
            (Err(_), None) => {}
        }
        if let (Event::Motion { dx, dy }, Ok(pos), Some(screens)) = (e, pos, screens) {
            self.moved((dx, dy), pos, &screens).await?;
        }
        Ok(())
    }

    /// The pointer was moved by (`dx`, `dy`) to `pos`: tells the sharer
    /// when it pushes out of this computer.
    async fn moved(
        &mut self,
        (dx, dy): (i32, i32),
        pos: (i32, i32),
        screens: &Screens,
    ) -> Result<()> {
        let (b, mine) = (screens.b, &screens.pixels);
        let local = (pos.0 - b.x, pos.1 - b.y);
        let Some(on) = mine.iter().find(|d| d.contains(local)).copied() else {
            // Its edges can't be found from there: input would
            // stay. Said once per visit (see input's wayland.rs).
            if !self.lost_said {
                self.lost_said = true;
                log::warn!(
                    "keyboard and mouse: the pointer at {local:?} is on none of the displays {mine:?}"
                );
            }
            return Ok(());
        };
        // Out through an edge of the display it's on, with none
        // of this computer's displays beyond.
        let outer = |e: Edge| !mine.iter().any(|d| d.contains(e.beyond(local)));
        let pushing = EDGES
            .iter()
            .copied()
            .find(|&e| e.holds(&on, local) && e.outward(dx, dy) && outer(e));
        match pushing {
            Some(edge) if self.reported != Some(edge) => {
                self.reported = Some(edge);
                let brought = self.here.clone().flatten();
                let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                let (x, y) = screens.to_units(local);
                let m = ToSource::AtEdge {
                    edge,
                    x,
                    y,
                    clipboard,
                };
                write_frame(&mut self.wr, &m).await?;
            }
            Some(_) => {}
            None => {
                if self.reported.is_some_and(|e| !e.holds(&on, local)) {
                    self.reported = None;
                }
            }
        }
        Ok(())
    }

    /// Input left for the sharer, or another device.
    async fn leave(&mut self) {
        log::info!(
            "keyboard and mouse: {} keys typed here from {}",
            self.keys_typed,
            remotesync_core::identity::short_id(&self.device)
        );
        self.keys_typed = 0;
        self.here = None;
        self.placed = None;
        self.let_go().await;
    }
}
