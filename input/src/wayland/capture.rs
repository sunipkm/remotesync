//! The input capture portal: a session with its barriers, and the input it
//! hands over through libei.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use ashpd::desktop::Session;
use ashpd::desktop::input_capture::{self as ic, InputCapture};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};

use super::{Activation, NOTCH, PIXELS_PER_NOTCH, Portal, Shared, button_from};
use crate::{Bounds, Event, Exit, Side, keymap};

/// An input capture session with barriers set and enabled, and the tasks
/// following it.
pub(super) struct CaptureSession {
    proxy: InputCapture,
    session: Session<InputCapture>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The monitors, as the portal's zones give them (where an activation
    /// puts the pointer); read again with each set of barriers.
    regions: Arc<std::sync::Mutex<Vec<Bounds>>>,
}

/// The monitors in the portal's zones.
fn regions_of(zones: &ic::Zones) -> Vec<Bounds> {
    zones
        .regions()
        .iter()
        .map(|r| Bounds {
            x: r.x_offset(),
            y: r.y_offset(),
            width: r.width() as i32,
            height: r.height() as i32,
        })
        .collect()
}

/// A barrier along each exit, numbered from 1.
fn barriers_of(exits: &[Exit]) -> Vec<ic::Barrier> {
    exits
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let id = NonZeroU32::new(i as u32 + 1)?;
            Some(ic::Barrier::new(id, barrier(e)))
        })
        .collect()
}

impl CaptureSession {
    /// Replaces the barriers (for the zones as they are now), and enables
    /// the session again; the user is not asked again.
    pub(super) async fn set_barriers(&self, exits: &[Exit]) -> Result<()> {
        let _ = self.proxy.disable(&self.session, Default::default()).await;
        let zones = self
            .proxy
            .zones(&self.session, Default::default())
            .await?
            .response()?;
        *self.regions.lock().unwrap_or_else(|p| p.into_inner()) = regions_of(&zones);
        let barriers = barriers_of(exits);
        let set = self
            .proxy
            .set_pointer_barriers(
                &self.session,
                &barriers,
                zones.zone_set(),
                Default::default(),
            )
            .await?
            .response()?;
        if !set.failed_barriers().is_empty() {
            log::warn!("wayland: barriers refused: {:?}", set.failed_barriers());
        }
        self.proxy.enable(&self.session, Default::default()).await?;
        log::info!(
            "wayland: input capture barriers changed ({})",
            barriers.len()
        );
        Ok(())
    }

    /// No exits for now: the session stays, disabled.
    pub(super) async fn pause(&self) {
        if let Err(e) = self.proxy.disable(&self.session, Default::default()).await {
            log::info!("wayland: input capture: disabling: {e}");
        }
    }

    pub(super) async fn start(shared: &Arc<Shared>, exits: &[Exit]) -> Result<CaptureSession> {
        let proxy = InputCapture::new().await?;
        let (session, caps) = proxy
            .create_session(
                None,
                ic::CreateSessionOptions::default()
                    .set_capabilities(ic::Capabilities::KEYBOARD | ic::Capabilities::POINTER),
            )
            .await?;
        if !caps.contains(ic::Capabilities::POINTER) {
            bail!("permission to use the pointer was declined");
        }
        let zones = proxy
            .zones(&session, Default::default())
            .await?
            .response()?;
        let regions = Arc::new(std::sync::Mutex::new(regions_of(&zones)));
        let barriers = barriers_of(exits);
        let set = proxy
            .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
            .await?
            .response()?;
        if !set.failed_barriers().is_empty() {
            log::warn!(
                "wayland: barriers refused: {:?} of {:?}",
                set.failed_barriers(),
                barriers.iter().map(|b| b.position()).collect::<Vec<_>>()
            );
        }
        let fd = proxy.connect_to_eis(&session, Default::default()).await?;
        let context = ei::Context::new(UnixStream::from(fd))?;
        let (connection, events) = context
            .handshake_tokio("RemoteSync", ei::handshake::ContextType::Receiver)
            .await
            .map_err(|e| anyhow!("libei: {e:?}"))?;

        // The signals, each on its own proxy (a signal stream borrows its
        // proxy), subscribed before enabling.
        let mut tasks = Vec::new();
        let mut ready = Vec::new();
        {
            let shared = shared.clone();
            let regions = regions.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut activated) = p.receive_activated().await else {
                    return;
                };
                let _ = ok.send(());
                while let Some(a) = activated.next().await {
                    let Some((x, y)) = a.cursor_position() else {
                        continue;
                    };
                    let (x, y) = (x.round() as i32, y.round() as i32);
                    // Onto the monitor the barrier is on.
                    let regions = regions.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let at = regions
                        .iter()
                        .min_by_key(|r| {
                            let (cx, cy) = r.clamp(x, y);
                            (cx - x).abs() + (cy - y).abs()
                        })
                        .map(|r| r.clamp(x, y))
                        .unwrap_or((x, y));
                    shared.st().activation = Some(Activation {
                        id: a.activation_id(),
                        at,
                        since: Instant::now(),
                        claimed: false,
                    });
                }
            }));
        }
        {
            let shared = shared.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut deactivated) = p.receive_deactivated().await else {
                    return;
                };
                let _ = ok.send(());
                while let Some(d) = deactivated.next().await {
                    let mut st = shared.st();
                    if st
                        .activation
                        .as_ref()
                        .is_some_and(|a| a.id == d.activation_id())
                    {
                        st.activation = None;
                        st.sink = None;
                    }
                }
            }));
        }
        {
            // Disabled (e.g. the monitors changed): set up again on the
            // next barriers.
            let shared = shared.clone();
            let (ok, subscribed) = tokio::sync::oneshot::channel::<()>();
            ready.push(subscribed);
            tasks.push(tokio::spawn(async move {
                let Ok(p) = InputCapture::new().await else {
                    return;
                };
                let Ok(mut disabled) = p.receive_disabled().await else {
                    return;
                };
                let _ = ok.send(());
                if disabled.next().await.is_some() {
                    log::info!("wayland: input capture disabled by the desktop");
                    let mut st = shared.st();
                    st.activation = None;
                    st.sink = None;
                    st.exits = None;
                    st.ic = Portal::Off;
                }
            }));
        }
        {
            let shared = shared.clone();
            tasks.push(tokio::task::spawn_local(receive_events(
                shared, context, connection, events,
            )));
        }
        for r in ready {
            if r.await.is_err() {
                bail!("could not follow the input capture portal's signals");
            }
        }
        proxy.enable(&session, Default::default()).await?;
        log::info!("wayland: input capture on ({} barriers)", barriers.len());
        Ok(CaptureSession {
            proxy,
            session,
            tasks,
            regions,
        })
    }

    pub(super) async fn release(&self, id: Option<u32>, at: Option<(i32, i32)>) {
        let mut o = ic::ReleaseOptions::default().set_activation_id(id);
        if let Some((x, y)) = at {
            o = o.set_cursor_position((x as f64, y as f64));
        }
        if let Err(e) = self.proxy.release(&self.session, o).await {
            log::info!("wayland: release: {e}");
        }
    }

    pub(super) async fn close(self) {
        for t in &self.tasks {
            t.abort();
        }
        let _ = self.proxy.disable(&self.session, Default::default()).await;
        let _ = self.session.close().await;
    }
}

/// The desktop has no input capture portal at all (not refused).
pub(super) fn no_portal(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("InputCapture")
        && (s.contains("No such interface") || s.contains("UnknownInterface"))
}

/// The barrier along an exit, in the portal's terms: on the monitor's
/// edge, the right and bottom ones just past its last pixel.
fn barrier(e: &Exit) -> (i32, i32, i32, i32) {
    let d = &e.display;
    match e.side {
        Side::Left => (d.x, e.from, d.x, e.to),
        Side::Right => (d.x + d.width, e.from, d.x + d.width, e.to),
        Side::Top => (e.from, d.y, e.to, d.y),
        Side::Bottom => (e.from, d.y + d.height, e.to, d.y + d.height),
    }
}

/// Captured input, from libei, to the sink while input is claimed.
async fn receive_events(
    shared: Arc<Shared>,
    context: ei::Context,
    // Kept for as long as events come.
    _connection: reis::event::Connection,
    mut events: reis::tokio::EiConvertEventStream,
) {
    let mut motion = (0f32, 0f32);
    let mut smooth = (0f32, 0f32);
    let mut discrete = false;
    let mut keys_down = HashSet::new();
    while let Some(Ok(event)) = events.next().await {
        let out: Vec<Event> = match event {
            EiEvent::SeatAdded(s) => {
                s.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Scroll
                        | DeviceCapability::Button,
                );
                let _ = context.flush();
                continue;
            }
            EiEvent::PointerMotion(m) => {
                motion.0 += m.dx;
                motion.1 += m.dy;
                let (dx, dy) = (motion.0.trunc(), motion.1.trunc());
                motion.0 -= dx;
                motion.1 -= dy;
                if (dx, dy) == (0.0, 0.0) {
                    continue;
                }
                vec![Event::Motion {
                    dx: dx as i32,
                    dy: dy as i32,
                }]
            }
            EiEvent::Button(b) => {
                let Some(button) = button_from(b.button) else {
                    continue;
                };
                vec![Event::Button {
                    button,
                    down: b.state == ei::button::ButtonState::Press,
                }]
            }
            EiEvent::ScrollDiscrete(s) => {
                discrete = true;
                // libei: 120 a notch, positive down and right.
                vec![Event::Wheel {
                    dx: s.discrete_dx,
                    dy: -s.discrete_dy,
                    trackpad: false,
                }]
            }
            EiEvent::ScrollDelta(s) => {
                smooth.0 += s.dx;
                smooth.1 += s.dy;
                continue;
            }
            EiEvent::Frame(_) => {
                let s = std::mem::take(&mut smooth);
                let was_discrete = std::mem::take(&mut discrete);
                if was_discrete || s == (0.0, 0.0) {
                    continue;
                }
                // A wheel sends both; a trackpad, smooth scrolling alone.
                let k = NOTCH as f32 / PIXELS_PER_NOTCH;
                vec![Event::Wheel {
                    dx: (s.0 * k).round() as i32,
                    dy: (-s.1 * k).round() as i32,
                    trackpad: true,
                }]
            }
            EiEvent::KeyboardKey(k) => {
                let Some(usage) = u16::try_from(k.key).ok().and_then(keymap::from_evdev) else {
                    continue;
                };
                let down = k.state == ei::keyboard::KeyState::Press;
                if down && !keys_down.insert(usage) {
                    continue;
                }
                if !down {
                    keys_down.remove(&usage);
                }
                vec![Event::Key { usage, down }]
            }
            EiEvent::Disconnected(_) => break,
            _ => continue,
        };
        let mut st = shared.st();
        if !st.activation.as_ref().is_some_and(|a| a.claimed) {
            continue;
        }
        if let Some(sink) = st.sink.as_mut() {
            for e in out {
                sink(e);
            }
        }
    }
}
