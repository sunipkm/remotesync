//! The receiving side: injects what arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use remotesync_input::Event;
use tokio::sync::mpsc;

use remotesync_core::Locked;
use remotesync_core::service::ServiceConn;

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
        let displays = local_displays(desktop.as_ref())
            .map(|l| l.1)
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

        // While input is here: the clipboard text it brought (to tell
        // whether it changed here), the edge already reported (once per
        // push), and where input last put the pointer, and when (a move
        // from there is this computer's own mouse).
        let mut here: Option<Option<String>> = None;
        let mut reported: Option<Edge> = None;
        let mut placed: Option<((i32, i32), Instant)> = None;
        // Where the pointer was seen away from `placed`, last check: moving
        // on from there is a hand on the mouse; staying, the system settling.
        let mut drift: Option<(i32, i32)> = None;
        let mut keys_typed: u32 = 0;
        let mut lost_said = false;
        let mut last_alive = Instant::now();
        let mut quit = self.kvm.quit.subscribe();
        self.kvm
            .receiving
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = loop {
            // Locked here (the lock screen ignores input from elsewhere),
            // or the desktop session ended: input goes back to the sharer,
            // and is sent back as it comes, until that's over.
            // The same for a device this computer disconnected from.
            let left = self.disconnected_from(&device);
            let blocked = left || desktop.locked() || !desktop.alive();
            if blocked && let Some(brought) = here.take() {
                reported = None;
                placed = None;
                let d = desktop.clone();
                let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                self.set_controlled_by(None);
                log::info!(
                    "keyboard and mouse: {}, input back to {device}",
                    if left {
                        "disconnected from the desk"
                    } else if desktop.alive() {
                        "the screen locked"
                    } else {
                        "the desktop session ended"
                    }
                );
                let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                if let Err(e) = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await {
                    break Err(e);
                }
            }
            // Quitting, asleep, or control no longer allowed here (it's
            // checked as it runs, not only as a link starts).
            let disallowed = !self.node.config.locked().keyboard_mouse.allow_control;
            if *quit.borrow_and_update() || disallowed {
                // Input on this computer goes back to its owner.
                if let Some(brought) = here.take() {
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                    log::info!(
                        "keyboard and mouse: {}, input back to {device}",
                        if disallowed {
                            "control turned off here"
                        } else {
                            "stopping"
                        }
                    );
                    let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                    let _ = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await;
                }
                break Ok(());
            }
            let m = tokio::select! {
                _ = quit.changed() => continue,
                m = frames.recv() => match m {
                    Some(m) => m,
                    None => break Ok(()),
                },
                _ = tick.tick() => {
                    if here.is_some() && last_alive.elapsed() >= ALIVE_EVERY {
                        last_alive = Instant::now();
                        if let Err(e) = write_frame(&mut wr, &ToSource::Alive).await {
                            break Err(e);
                        }
                    }
                    let Some((at, when)) = placed else { continue };
                    if here.is_none() || when.elapsed() < SETTLE {
                        continue;
                    }
                    let d = desktop.clone();
                    let Ok(Ok(p)) = tokio::task::spawn_blocking(move || d.pointer()).await else {
                        continue;
                    };
                    if (p.0 - at.0).abs() + (p.1 - at.1).abs() <= TOUCH_MOVE {
                        drift = None;
                        continue;
                    }
                    match drift {
                        // Moved once, then still: the system settling where
                        // it put the pointer (macOS after a warp, Windows'
                        // rounding), not a hand on the mouse. That's where
                        // input is now.
                        Some(q) if (p.0 - q.0).abs() + (p.1 - q.1).abs() <= 1 => {
                            placed = Some((p, Instant::now()));
                            drift = None;
                            continue;
                        }
                        None => {
                            drift = Some(p);
                            continue;
                        }
                        // Still moving: a hand on this computer's mouse.
                        Some(_) => {}
                    }
                    // Touched here: this computer is in charge again.
                    let brought = here.take().flatten();
                    reported = None;
                    placed = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                    log::info!(
                        "keyboard and mouse: taken back from {device} ({keys_typed} keys typed here)"
                    );
                    keys_typed = 0;
                    let clipboard = clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                    if let Err(e) = write_frame(&mut wr, &ToSource::TakenBack { clipboard }).await {
                        break Err(e);
                    }
                    continue;
                }
            };
            match m {
                ToTarget::Enter { x, y, clipboard } => {
                    if left || desktop.locked() || !desktop.alive() {
                        let msg = ToSource::TakenBack { clipboard: None };
                        if let Err(e) = write_frame(&mut wr, &msg).await {
                            break Err(e);
                        }
                        continue;
                    }
                    // At once: the sharer gives input back if this doesn't
                    // come (see ENTER_ACK).
                    if let Err(e) = write_frame(&mut wr, &ToSource::Alive).await {
                        break Err(e);
                    }
                    if let Some(text) = &clipboard {
                        crate::console::set_clipboard_text(text);
                    }
                    let d = desktop.clone();
                    let at = tokio::task::spawn_blocking(move || {
                        // A display gone dark wakes (macOS doesn't for
                        // posted input).
                        crate::console::user_active();
                        if let Ok(displays) = d.displays()
                            && let Some(b) = remotesync_input::around(&displays)
                        {
                            // Onto a display, the nearest to the point.
                            let to = (b.x + x, b.y + y);
                            let near = displays.iter().min_by_key(|d| {
                                let (cx, cy) = d.clamp(to.0, to.1);
                                (cx - to.0).abs() + (cy - to.1).abs()
                            });
                            if let Some(n) = near {
                                let (x, y) = n.clamp(to.0, to.1);
                                let _ = d.warp(x, y);
                            }
                        }
                        d.pointer().ok()
                    })
                    .await
                    .ok()
                    .flatten();
                    here = Some(clipboard);
                    reported = None;
                    lost_said = false;
                    placed = at.map(|p| (p, Instant::now()));
                    drift = None;
                    self.set_controlled_by(Some(device.clone()));
                }
                ToTarget::Input(e) => {
                    if here.is_none() {
                        continue;
                    }
                    if matches!(e, Event::Key { down: true, .. }) {
                        keys_typed += 1;
                    }
                    let d = desktop.clone();
                    let (pos, layout) = match tokio::task::spawn_blocking(move || {
                        (d.inject(&e), local_displays(d.as_ref()))
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => break Err(e.into()),
                    };
                    match (&pos, &mut placed) {
                        (Ok(p), _) => {
                            placed = Some((*p, Instant::now()));
                            drift = None;
                        }
                        (Err(_), Some(pl)) => pl.1 = Instant::now(),
                        (Err(_), None) => {}
                    }
                    let (Event::Motion { dx, dy }, Ok(pos), Some((b, mine))) = (e, pos, layout)
                    else {
                        continue;
                    };
                    let local = (pos.0 - b.x, pos.1 - b.y);
                    let Some(on) = mine.iter().find(|d| d.contains(local)).copied() else {
                        // Its edges can't be found from there: input would
                        // stay. Said once per visit (see input's wayland.rs).
                        if !lost_said {
                            lost_said = true;
                            log::warn!(
                                "keyboard and mouse: the pointer at {local:?} is on none of the displays {mine:?}"
                            );
                        }
                        continue;
                    };
                    // Out through an edge of the display it's on, with none
                    // of this computer's displays beyond.
                    let outer = |e: Edge| !mine.iter().any(|d| d.contains(e.beyond(local)));
                    let pushing = EDGES
                        .iter()
                        .copied()
                        .find(|&e| e.holds(&on, local) && e.outward(dx, dy) && outer(e));
                    match pushing {
                        Some(edge) if reported != Some(edge) => {
                            reported = Some(edge);
                            let brought = here.clone().flatten();
                            let clipboard =
                                clipboard_to_send().filter(|t| Some(t) != brought.as_ref());
                            let m = ToSource::AtEdge {
                                edge,
                                x: local.0,
                                y: local.1,
                                clipboard,
                            };
                            if let Err(e) = write_frame(&mut wr, &m).await {
                                break Err(e);
                            }
                        }
                        Some(_) => {}
                        None => {
                            if reported.is_some_and(|e| !e.holds(&on, local)) {
                                reported = None;
                            }
                        }
                    }
                }
                ToTarget::Leave => {
                    log::info!(
                        "keyboard and mouse: {keys_typed} keys typed here from {}",
                        remotesync_core::identity::short_id(&device)
                    );
                    keys_typed = 0;
                    here = None;
                    placed = None;
                    let d = desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
                    self.set_controlled_by(None);
                }
            }
        };
        reader.abort();
        self.kvm
            .receiving
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        // Gone: let go of anything held.
        let d = desktop.clone();
        let _ = tokio::task::spawn_blocking(move || d.release_all()).await;
        if self.kvm.status.locked().controlled_by.as_deref() == Some(device.as_str()) {
            self.set_controlled_by(None);
        }
        result
    }
}
