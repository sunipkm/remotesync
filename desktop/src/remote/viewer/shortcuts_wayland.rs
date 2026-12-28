//! Wayland: the desktop's own shortcuts go to the viewer's window while it
//! asks for them (keyboard-shortcuts-inhibit). GNOME asks the user first.

use anyhow::{Context, Result};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use winit::window::Window;

/// The desktop leaves its shortcuts to the window while this exists.
pub(super) struct Inhibitor {
    inhibitor: ZwpKeyboardShortcutsInhibitorV1,
    conn: Connection,
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        self.inhibitor.destroy();
        let _ = self.conn.flush();
    }
}

#[derive(Default)]
struct Globals {
    manager: Option<Manager>,
    seat: Option<WlSeat>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.manager = Some(registry.bind(name, 1, qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(Globals: ignore Manager);
delegate_noop!(Globals: ignore WlSeat);
delegate_noop!(Globals: ignore ZwpKeyboardShortcutsInhibitorV1);

/// Asks for the shortcuts, for `window`; None if it isn't a Wayland window.
pub(super) fn inhibit(window: &Window) -> Option<Result<Inhibitor>> {
    let (display, surface) = match (
        window.display_handle().ok()?.as_raw(),
        window.window_handle().ok()?.as_raw(),
    ) {
        (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => (d.display, w.surface),
        _ => return None,
    };
    // SAFETY: winit's connection and the window's surface, which outlive
    // this: the viewer lets go of the keyboard before it closes a window.
    let conn =
        Connection::from_backend(unsafe { Backend::from_foreign_display(display.as_ptr().cast()) });
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) };
    Some(ask(conn, id))
}

fn ask(
    conn: Connection,
    surface: std::result::Result<ObjectId, impl std::fmt::Debug>,
) -> Result<Inhibitor> {
    let surface = surface
        .map_err(|e| anyhow::anyhow!("the window's surface: {e:?}"))
        .and_then(|id| Ok(WlSurface::from_id(&conn, id)?))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut globals = Globals::default();
    queue.roundtrip(&mut globals)?;
    let manager = globals
        .manager
        .context("this desktop does not pass its shortcuts on")?;
    let seat = globals.seat.context("this desktop has no keyboard")?;
    let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &qh, ());
    // An error (one is asked for already) comes now.
    queue.roundtrip(&mut Globals::default())?;
    Ok(Inhibitor { inhibitor, conn })
}
