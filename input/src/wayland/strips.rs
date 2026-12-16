//! Sharing where the desktop has no input capture portal (COSMIC, and
//! wlroots desktops such as Sway): an invisible strip, one pixel wide,
//! along each edge the pointer can leave by (wlr layer shell). The pointer
//! touching one is the barrier's activation; taking input locks the
//! pointer there (pointer constraints), reads its motion (relative
//! pointer) and takes the keyboard (the strip asks for it, and the
//! desktop's shortcuts are held off while it has it).
//!
//! The strips live on their own Wayland connection and thread; they share
//! [`Shared`]'s activation and sink with the portal's way, so the rest of
//! [`super::WaylandDesktop`] doesn't tell them apart.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard,
    wl_output::WlOutput, wl_pointer, wl_pointer::WlPointer, wl_registry, wl_seat, wl_seat::WlSeat,
    wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::{Activation, NOTCH, PIXELS_PER_NOTCH, Shared, button_from};
use crate::{Bounds, Event, Exit, Side, keymap};

/// How long giving input back may take before the caller goes on.
const RELEASE_WAIT: Duration = Duration::from_millis(300);

/// The strips' thread, from the others.
pub(super) struct Strips {
    cmds: Mutex<Vec<StripCmd>>,
    wake: UnixStream,
}

enum StripCmd {
    Exits(Vec<Exit>),
    Claim,
    Release(mpsc::Sender<()>),
}

impl Strips {
    /// Connects to the compositor and starts the strips' thread; fails if
    /// the compositor lacks what they need.
    pub(super) fn start(shared: Arc<Shared>) -> Result<Arc<Strips>> {
        let conn = Connection::connect_to_env().context("connecting to the compositor")?;
        let mut queue: EventQueue<State> = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::new(shared);
        queue.roundtrip(&mut state)?;
        // The monitors' places (xdg-output) and the seat's devices.
        queue.roundtrip(&mut state)?;
        let missing: Vec<&str> = [
            ("layer shell", state.layer_shell.is_none()),
            ("pointer constraints", state.constraints.is_none()),
            ("relative pointer", state.relative_mgr.is_none()),
            ("shm", state.shm.is_none()),
            ("compositor", state.compositor.is_none()),
            ("seat", state.seat.is_none()),
        ]
        .into_iter()
        .filter(|(_, m)| *m)
        .map(|(n, _)| n)
        .collect();
        if !missing.is_empty() {
            bail!("the desktop lacks {}", missing.join(", "));
        }
        let (wake_rx, wake) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        let strips = Arc::new(Strips {
            cmds: Mutex::new(Vec::new()),
            wake,
        });
        {
            let strips = strips.clone();
            std::thread::Builder::new()
                .name("wayland-strips".into())
                .spawn(move || {
                    if let Err(e) = run(&conn, &mut queue, &mut state, &strips, wake_rx) {
                        log::warn!("wayland: edge strips stopped: {e:#}");
                    }
                    let mut st = state.shared.st();
                    st.activation = None;
                    st.sink = None;
                    st.strips = None;
                    st.exits = None;
                })?;
        }
        Ok(strips)
    }

    fn send(&self, c: StripCmd) {
        self.cmds.lock().unwrap_or_else(|p| p.into_inner()).push(c);
        let _ = (&self.wake).write_all(&[1]);
    }

    pub(super) fn set_exits(&self, exits: Vec<Exit>) {
        self.send(StripCmd::Exits(exits));
    }

    /// Takes input: the pointer is on a strip.
    pub(super) fn claim(&self) {
        self.send(StripCmd::Claim);
    }

    /// Gives input back, and waits (briefly) until it has.
    pub(super) fn release(&self) {
        let (tx, rx) = mpsc::channel();
        self.send(StripCmd::Release(tx));
        let _ = rx.recv_timeout(RELEASE_WAIT);
    }
}

fn run(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    strips: &Strips,
    mut wake: UnixStream,
) -> Result<()> {
    let qh = queue.handle();
    loop {
        let cmds = std::mem::take(&mut *strips.cmds.lock().unwrap_or_else(|p| p.into_inner()));
        for c in cmds {
            match c {
                StripCmd::Exits(exits) => state.set_exits(&exits, &qh),
                StripCmd::Claim => state.claim(&qh),
                StripCmd::Release(done) => {
                    state.release();
                    let _ = conn.flush();
                    let _ = done.send(());
                }
            }
        }
        queue.dispatch_pending(state)?;
        conn.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two valid pollfds, for the call's length.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 1000) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e.into());
            }
        }
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            bail!("the compositor went away");
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop(guard);
        }
        let mut buf = [0u8; 64];
        while matches!(wake.read(&mut buf), Ok(n) if n > 0) {}
        queue.dispatch_pending(state)?;
    }
}

struct Out {
    /// The registry's name for it.
    name: u32,
    wl: WlOutput,
    bounds: Bounds,
}

struct Strip {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// Where it is, in the layout's coordinates.
    rect: Bounds,
    buffer: Option<WlBuffer>,
}

impl Drop for Strip {
    fn drop(&mut self) {
        if let Some(b) = self.buffer.take() {
            b.destroy();
        }
        self.layer.destroy();
        self.surface.destroy();
    }
}

struct State {
    shared: Arc<Shared>,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    seat: Option<WlSeat>,
    layer_shell: Option<ZwlrLayerShellV1>,
    constraints: Option<ZwpPointerConstraintsV1>,
    relative_mgr: Option<ZwpRelativePointerManagerV1>,
    inhibit_mgr: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    xdg_mgr: Option<ZxdgOutputManagerV1>,
    outputs: Vec<Out>,

    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    relative: Option<ZwpRelativePointerV1>,
    strips: Vec<Strip>,
    /// The pointer's last enter (for hiding it), and the strip it's on.
    enter_serial: u32,
    on: Option<usize>,

    // While input is taken.
    claimed: bool,
    lock: Option<ZwpLockedPointerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    motion: (f64, f64),
    smooth: (f64, f64),
    discrete: bool,
    keys_down: HashSet<u16>,
}

impl State {
    fn new(shared: Arc<Shared>) -> State {
        State {
            shared,
            compositor: None,
            shm: None,
            seat: None,
            layer_shell: None,
            constraints: None,
            relative_mgr: None,
            inhibit_mgr: None,
            xdg_mgr: None,
            outputs: Vec::new(),
            pointer: None,
            keyboard: None,
            relative: None,
            strips: Vec::new(),
            enter_serial: 0,
            on: None,
            claimed: false,
            lock: None,
            inhibitor: None,
            motion: (0.0, 0.0),
            smooth: (0.0, 0.0),
            discrete: false,
            keys_down: HashSet::new(),
        }
    }

    fn set_exits(&mut self, exits: &[Exit], qh: &QueueHandle<State>) {
        self.release();
        self.on = None;
        self.strips.clear();
        let (Some(compositor), Some(layer_shell)) = (&self.compositor, &self.layer_shell) else {
            return;
        };
        for e in exits {
            let d = e.display;
            let output = self
                .outputs
                .iter()
                .find(|o| o.bounds == d)
                .or_else(|| {
                    self.outputs
                        .iter()
                        .find(|o| o.bounds.contains(d.x + d.width / 2, d.y + d.height / 2))
                })
                .map(|o| &o.wl);
            let len = (e.to - e.from + 1).max(1);
            let (anchor, rect, size, margin) = match e.side {
                Side::Left => (
                    Anchor::Left | Anchor::Top,
                    Bounds {
                        x: d.x,
                        y: e.from,
                        width: 1,
                        height: len,
                    },
                    (1, len),
                    (e.from - d.y, 0),
                ),
                Side::Right => (
                    Anchor::Right | Anchor::Top,
                    Bounds {
                        x: d.right(),
                        y: e.from,
                        width: 1,
                        height: len,
                    },
                    (1, len),
                    (e.from - d.y, 0),
                ),
                Side::Top => (
                    Anchor::Top | Anchor::Left,
                    Bounds {
                        x: e.from,
                        y: d.y,
                        width: len,
                        height: 1,
                    },
                    (len, 1),
                    (0, e.from - d.x),
                ),
                Side::Bottom => (
                    Anchor::Bottom | Anchor::Left,
                    Bounds {
                        x: e.from,
                        y: d.bottom(),
                        width: len,
                        height: 1,
                    },
                    (len, 1),
                    (0, e.from - d.x),
                ),
            };
            let surface = compositor.create_surface(qh, ());
            let layer = layer_shell.get_layer_surface(
                &surface,
                output,
                Layer::Overlay,
                "remotesync-edge".into(),
                qh,
                (),
            );
            layer.set_anchor(anchor);
            layer.set_size(size.0 as u32, size.1 as u32);
            // (top, right, bottom, left)
            layer.set_margin(margin.0, 0, 0, margin.1);
            // Over panels, at the very edge, reserving nothing.
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();
            self.strips.push(Strip {
                surface,
                layer,
                rect,
                buffer: None,
            });
        }
        if !exits.is_empty() {
            log::info!("wayland: {} edge strips", self.strips.len());
        }
    }

    fn strip_of(&self, surface: &WlSurface) -> Option<usize> {
        self.strips.iter().position(|s| &s.surface == surface)
    }

    /// A transparent buffer for a strip, once it's configured.
    fn fill(&mut self, i: usize, width: i32, height: i32, qh: &QueueHandle<State>) {
        let Some(shm) = &self.shm else {
            return;
        };
        let Some(s) = self.strips.get_mut(i) else {
            return;
        };
        let size = width * height * 4;
        let Ok(file) = memfd(size as u64) else {
            log::warn!("wayland: no memory for an edge strip");
            return;
        };
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();
        s.surface.attach(Some(&buffer), 0, 0);
        s.surface.damage_buffer(0, 0, width, height);
        s.surface.commit();
        if let Some(old) = s.buffer.replace(buffer) {
            old.destroy();
        }
    }

    fn claim(&mut self, qh: &QueueHandle<State>) {
        let (Some(i), Some(pointer), Some(constraints)) =
            (self.on, &self.pointer, &self.constraints)
        else {
            // The pointer moved off meanwhile: not taken.
            self.shared.st().activation = None;
            return;
        };
        let s = &self.strips[i];
        self.lock =
            Some(constraints.lock_pointer(&s.surface, pointer, None, Lifetime::Oneshot, qh, ()));
        pointer.set_cursor(self.enter_serial, None, 0, 0);
        s.layer
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        if let (Some(m), Some(seat)) = (&self.inhibit_mgr, &self.seat) {
            self.inhibitor = Some(m.inhibit_shortcuts(&s.surface, seat, qh, ()));
        }
        s.surface.commit();
        self.claimed = true;
        self.motion = (0.0, 0.0);
        self.smooth = (0.0, 0.0);
        self.keys_down.clear();
    }

    fn release(&mut self) {
        if !self.claimed {
            return;
        }
        self.claimed = false;
        if let Some(l) = self.lock.take() {
            l.destroy();
        }
        if let Some(i) = self.inhibitor.take() {
            i.destroy();
        }
        for s in &self.strips {
            s.layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            s.surface.commit();
        }
    }

    /// Input taken, to the sink.
    fn emit(&self, events: &[Event]) {
        if !self.claimed {
            return;
        }
        let mut st = self.shared.st();
        if !st.activation.as_ref().is_some_and(|a| a.claimed) {
            return;
        }
        if let Some(sink) = st.sink.as_mut() {
            for e in events {
                sink(*e);
            }
        }
    }

    /// The pointer on strip `i` at (x, y) on it.
    fn touch(&mut self, i: usize, x: f64, y: f64) {
        if self.claimed {
            return;
        }
        let r = self.strips[i].rect;
        let at = r.clamp(r.x + x.floor() as i32, r.y + y.floor() as i32);
        let mut st = self.shared.st();
        match &mut st.activation {
            Some(a) if a.claimed => {}
            Some(a) => a.at = at,
            None => {
                st.activation = Some(Activation {
                    id: None,
                    at,
                    since: Instant::now(),
                    claimed: false,
                })
            }
        }
    }
}

/// An anonymous file of `size` zero bytes (transparent pixels).
fn memfd(size: u64) -> std::io::Result<File> {
    // The system call itself: glibc before 2.27 (the aarch64 build's)
    // has no wrapper for it.
    // SAFETY: a constant C string; the descriptor returned is owned here.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            c"remotesync-edge".as_ptr(),
            libc::MFD_CLOEXEC,
        )
    } as libc::c_int;
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just created, owned by nothing else.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(size)?;
    Ok(file)
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(8), qh, ()))
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "zwp_pointer_constraints_v1" => {
                    state.constraints = Some(registry.bind(name, 1, qh, ()))
                }
                "zwp_relative_pointer_manager_v1" => {
                    state.relative_mgr = Some(registry.bind(name, 1, qh, ()));
                    state.relative_pointer(qh);
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.inhibit_mgr = Some(registry.bind(name, 1, qh, ()))
                }
                "zxdg_output_manager_v1" => {
                    let m: ZxdgOutputManagerV1 = registry.bind(name, version.min(3), qh, ());
                    for o in &state.outputs {
                        m.get_xdg_output(&o.wl, qh, o.name);
                    }
                    state.xdg_mgr = Some(m);
                }
                "wl_output" => {
                    let wl: WlOutput = registry.bind(name, version.min(4), qh, ());
                    if let Some(m) = &state.xdg_mgr {
                        m.get_xdg_output(&wl, qh, name);
                    }
                    state.outputs.push(Out {
                        name,
                        wl,
                        bounds: Bounds {
                            x: 0,
                            y: 0,
                            width: 0,
                            height: 0,
                        },
                    });
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|o| o.name != name);
            }
            _ => {}
        }
    }
}

impl State {
    fn relative_pointer(&mut self, qh: &QueueHandle<State>) {
        if self.relative.is_none()
            && let (Some(m), Some(p)) = (&self.relative_mgr, &self.pointer)
        {
            self.relative = Some(m.get_relative_pointer(p, qh, ()));
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.iter_mut().find(|o| o.name == *name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                o.bounds.x = x;
                o.bounds.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.bounds.width = width;
                o.bounds.height = height;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(c),
        } = event
        {
            if c.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
                state.relative_pointer(qh);
            }
            if c.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.enter_serial = serial;
                state.on = state.strip_of(&surface);
                if let Some(i) = state.on {
                    state.touch(i, surface_x, surface_y);
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(i) = state.on {
                    state.touch(i, surface_x, surface_y);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.on = None;
                if !state.claimed {
                    let mut st = state.shared.st();
                    if st.activation.as_ref().is_some_and(|a| !a.claimed) {
                        st.activation = None;
                    }
                }
            }
            wl_pointer::Event::Button {
                button, state: s, ..
            } => {
                if let Some(b) = button_from(button) {
                    state.emit(&[Event::Button {
                        button: b,
                        down: s == WEnum::Value(wl_pointer::ButtonState::Pressed),
                    }]);
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => match axis {
                WEnum::Value(wl_pointer::Axis::VerticalScroll) => state.smooth.1 += value,
                WEnum::Value(wl_pointer::Axis::HorizontalScroll) => state.smooth.0 += value,
                _ => {}
            },
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                state.discrete = true;
                // Wayland: positive down and right.
                let e = match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => Event::Wheel {
                        dx: 0,
                        dy: -value120,
                        trackpad: false,
                    },
                    _ => Event::Wheel {
                        dx: value120,
                        dy: 0,
                        trackpad: false,
                    },
                };
                state.emit(&[e]);
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                // Before value120 (seat version < 8).
                state.discrete = true;
                let v = discrete * NOTCH;
                let e = match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => Event::Wheel {
                        dx: 0,
                        dy: -v,
                        trackpad: false,
                    },
                    _ => Event::Wheel {
                        dx: v,
                        dy: 0,
                        trackpad: false,
                    },
                };
                state.emit(&[e]);
            }
            wl_pointer::Event::Frame => {
                let s = std::mem::take(&mut state.smooth);
                let was_discrete = std::mem::take(&mut state.discrete);
                if was_discrete || s == (0.0, 0.0) {
                    return;
                }
                let k = NOTCH as f64 / PIXELS_PER_NOTCH as f64;
                state.emit(&[Event::Wheel {
                    dx: (s.0 * k).round() as i32,
                    dy: (-s.1 * k).round() as i32,
                    trackpad: true,
                }]);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
            if !state.claimed {
                return;
            }
            state.motion.0 += dx;
            state.motion.1 += dy;
            let (x, y) = (state.motion.0.trunc(), state.motion.1.trunc());
            state.motion.0 -= x;
            state.motion.1 -= y;
            if (x, y) != (0.0, 0.0) {
                state.emit(&[Event::Motion {
                    dx: x as i32,
                    dy: y as i32,
                }]);
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key { key, state: s, .. } => {
                let Some(usage) = u16::try_from(key).ok().and_then(keymap::from_evdev) else {
                    return;
                };
                let down = s == WEnum::Value(wl_keyboard::KeyState::Pressed);
                if down && !state.keys_down.insert(usage) {
                    return;
                }
                if !down && !state.keys_down.remove(&usage) {
                    // Held from before input was taken.
                    return;
                }
                state.emit(&[Event::Key { usage, down }]);
            }
            wl_keyboard::Event::Leave { .. } => {
                let ups: Vec<Event> = state
                    .keys_down
                    .drain()
                    .map(|usage| Event::Key { usage, down: false })
                    .collect();
                state.emit(&ups);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_locked_pointer_v1::Event::Unlocked = event
            && state.claimed
        {
            // The desktop took the pointer back: input comes back here.
            log::info!("wayland: the desktop let go of the pointer");
            state.release();
            let mut st = state.shared.st();
            st.activation = None;
            st.sink = None;
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(i) = state.strips.iter().position(|s| &s.layer == layer) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                let r = state.strips[i].rect;
                let w = if width > 0 { width as i32 } else { r.width };
                let h = if height > 0 { height as i32 } else { r.height };
                state.fill(i, w, h, qh);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if state.on == Some(i) {
                    state.on = None;
                }
                state.strips.remove(i);
                state.on = state.on.map(|o| if o > i { o - 1 } else { o });
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore ZwpPointerConstraintsV1);
delegate_noop!(State: ignore ZwpRelativePointerManagerV1);
delegate_noop!(State: ignore ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(State: ignore ZwpKeyboardShortcutsInhibitorV1);
