//! What the compositor tells the strips: its globals, the monitors, and
//! the pointer and keyboard on them.

use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard,
    wl_output::WlOutput, wl_pointer, wl_pointer::WlPointer, wl_registry, wl_seat, wl_seat::WlSeat,
    wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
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
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use super::super::{NOTCH, PIXELS_PER_NOTCH, button_from};
use super::{Out, State};
use crate::{Bounds, Event, keymap};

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
                let Some(r) = state.strips.get(i).map(|s| s.rect) else {
                    return;
                };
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
