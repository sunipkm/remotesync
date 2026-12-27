//! The portal side, on its own thread: carries out what the desktop asks,
//! in order.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ashpd::desktop::Session;
use ashpd::desktop::remote_desktop::{self as rd, Axis, KeyState, RemoteDesktop};
use tokio::sync::mpsc;

use super::capture::{CaptureSession, no_portal};
use super::remote_desktop::start_remote_desktop;
use super::{Portal, Shared, outputs, strips};
use crate::Exit;

/// Pressing against a barrier with nothing taking input (the device
/// beyond isn't reachable): let go after this.
const UNCLAIMED: Duration = Duration::from_millis(150);

/// How often the monitors' layout is read again.
const OUTPUTS_EVERY: Duration = Duration::from_secs(3);

pub(super) enum Cmd {
    StartRemoteDesktop {
        ask: bool,
    },
    Motion {
        stream: u32,
        x: f64,
        y: f64,
    },
    Button {
        code: u32,
        down: bool,
    },
    Key {
        code: u32,
        down: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    ScrollSteps {
        axis: Axis,
        steps: i32,
    },
    Exits(Vec<Exit>),
    Release {
        id: Option<u32>,
        at: Option<(i32, i32)>,
    },
}

/// The portal side, on its own thread: calls in order, and the input
/// capture session's signals and events.
pub(super) async fn worker(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    let mut worker = Worker {
        capture: None,
        rd: None,
        shared,
    };
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut outputs_read = Instant::now();
    loop {
        let cmd = tokio::select! {
            c = rx.recv() => match c {
                Some(c) => c,
                None => break,
            },
            _ = tick.tick() => {
                worker.look_after(&mut outputs_read).await;
                continue;
            }
        };
        worker.carry_out(cmd).await;
    }
}

/// The portals' sessions, as far as they were started.
struct Worker {
    capture: Option<CaptureSession>,
    rd: Option<(RemoteDesktop, Session<RemoteDesktop>)>,
    shared: Arc<Shared>,
}

impl Worker {
    /// What time brings: an activation let go, and the monitors' layout
    /// read again (last at `outputs_read`).
    async fn look_after(&mut self, outputs_read: &mut Instant) {
        // An activation nobody took: let go.
        let stale = {
            let mut st = self.shared.st();
            match &st.activation {
                Some(a) if !a.claimed && a.since.elapsed() > UNCLAIMED => {
                    st.activation.take().map(|a| a.id)
                }
                _ => None,
            }
        };
        if let (Some(id), Some(c)) = (stale, &self.capture) {
            c.release(id, None).await;
        }
        if outputs_read.elapsed() > OUTPUTS_EVERY {
            *outputs_read = Instant::now();
            if let Ok(Ok(o)) = tokio::task::spawn_blocking(outputs::read).await
                && !o.is_empty()
            {
                let mut st = self.shared.st();
                st.outputs = o;
                st.sync_uinput();
            }
        }
    }

    /// Carries out one command.
    async fn carry_out(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::StartRemoteDesktop { ask } => self.start_receiving(ask).await,
            Cmd::Motion { stream, x, y } => {
                if let Some((p, s)) = &self.rd {
                    let _ = p
                        .notify_pointer_motion_absolute(s, stream, x, y, Default::default())
                        .await;
                }
            }
            Cmd::Button { code, down } => {
                if let Some((p, s)) = &self.rd {
                    let state = if down {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let _ = p
                        .notify_pointer_button(s, code as i32, state, Default::default())
                        .await;
                }
            }
            Cmd::Key { code, down } => {
                if let Some((p, s)) = &self.rd {
                    let state = if down {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let _ = p
                        .notify_keyboard_keycode(s, code as i32, state, Default::default())
                        .await;
                }
            }
            Cmd::Scroll { dx, dy } => {
                if let Some((p, s)) = &self.rd {
                    let _ = p
                        .notify_pointer_axis(s, dx, dy, rd::NotifyPointerAxisOptions::default())
                        .await;
                }
            }
            Cmd::ScrollSteps { axis, steps } => {
                if let Some((p, s)) = &self.rd {
                    let _ = p
                        .notify_pointer_axis_discrete(s, axis, steps, Default::default())
                        .await;
                }
            }
            Cmd::Exits(exits) => self.set_exits(exits).await,
            Cmd::Release { id, at } => {
                if let Some(c) = &self.capture {
                    c.release(id, at).await;
                }
            }
        }
    }

    /// Starts the remote desktop portal's session, unless it runs.
    async fn start_receiving(&mut self, ask: bool) {
        if self.rd.is_some() {
            return;
        }
        self.shared.st().rd = Portal::Starting;
        match start_remote_desktop(ask).await {
            Ok((proxy, session, streams)) => {
                let mut st = self.shared.st();
                // Both layouts: the portal's streams (where input
                // is placed) and the compositor's monitors (where
                // edges are looked for) must agree.
                log::info!(
                    "wayland: remote desktop portal on: streams {:?}; monitors {:?}",
                    streams.iter().map(|s| s.1).collect::<Vec<_>>(),
                    st.outputs
                );
                st.rd = Portal::On;
                st.streams = streams;
                self.rd = Some((proxy, session));
            }
            Err(e) => {
                log::warn!("wayland: remote desktop portal: {e:#}");
                self.shared.st().rd = Portal::Failed(format!("{e:#}"));
            }
        }
    }

    /// Puts barriers (or edge strips) at `exits`, for input to leave there.
    async fn set_exits(&mut self, exits: Vec<Exit>) {
        {
            let mut st = self.shared.st();
            st.activation = None;
            st.sink = None;
        }
        let strips = self.shared.st().strips.clone();
        if let Some(s) = strips {
            s.set_exits(exits);
            return;
        }
        // One session for the run, its barriers changed in place:
        // a new session asks the user again (GNOME asks for each).
        if exits.is_empty() {
            if let Some(c) = &self.capture {
                c.pause().await;
            }
            self.shared.st().ic = Portal::Off;
            return;
        }
        if let Some(c) = &self.capture {
            match c.set_barriers(&exits).await {
                Ok(()) => {
                    self.shared.st().ic = Portal::On;
                    return;
                }
                Err(e) => {
                    log::info!("wayland: input capture: new barriers: {e:#}; a new session");
                    if let Some(old) = self.capture.take() {
                        old.close().await;
                    }
                }
            }
        }
        self.shared.st().ic = Portal::Starting;
        match CaptureSession::start(&self.shared, &exits).await {
            Ok(c) => {
                self.shared.st().ic = Portal::On;
                self.capture = Some(c);
            }
            Err(e) if no_portal(&e) => match strips::Strips::start(self.shared.clone()) {
                Ok(s) => {
                    log::info!("wayland: no input capture portal: edge strips instead");
                    s.set_exits(exits);
                    let mut st = self.shared.st();
                    st.strips = Some(s);
                    st.ic = Portal::On;
                }
                Err(e2) => {
                    log::warn!("wayland: no input capture portal, and no edge strips: {e2:#}");
                    self.shared.st().ic = Portal::Failed(format!("{e2:#}"));
                }
            },
            Err(e) => {
                log::warn!("wayland: input capture portal: {e:#}");
                self.shared.st().ic = Portal::Failed(format!("{e:#}"));
            }
        }
    }
}
