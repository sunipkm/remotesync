//! The monitors' layout, from the compositor (xdg-output's logical
//! positions and sizes: the coordinates the portals use).

use anyhow::{Context, Result};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};

use crate::Bounds;

#[derive(Default)]
struct State {
    outputs: Vec<wl_output::WlOutput>,
    manager: Option<ZxdgOutputManagerV1>,
    found: Vec<Bounds>,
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
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => state
                    .outputs
                    .push(registry.bind(name, version.min(4), qh, ())),
                "zxdg_output_manager_v1" => {
                    state.manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(b) = state.found.get_mut(*i) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                b.x = x;
                b.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                b.width = width;
                b.height = height;
            }
            _ => {}
        }
    }
}

pub fn read() -> Result<Vec<Bounds>> {
    let conn = Connection::connect_to_env().context("connecting to the compositor")?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    let manager = state
        .manager
        .clone()
        .context("the compositor does not say where its monitors are (no xdg-output)")?;
    let outputs = state.outputs.clone();
    state.found = vec![
        Bounds {
            x: 0,
            y: 0,
            width: 0,
            height: 0
        };
        outputs.len()
    ];
    let xdg: Vec<ZxdgOutputV1> = outputs
        .iter()
        .enumerate()
        .map(|(i, o)| manager.get_xdg_output(o, &qh, i))
        .collect();
    queue.roundtrip(&mut state)?;
    for x in xdg {
        x.destroy();
    }
    Ok(state
        .found
        .into_iter()
        .filter(|b| b.width > 0 && b.height > 0)
        .collect())
}
