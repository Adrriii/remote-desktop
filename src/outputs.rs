//! Where a Wayland desktop has its screens. Programs may always ask for that.
use crate::kms::Place;
use anyhow::Result;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output::{self, WlOutput}, wl_registry::{self, WlRegistry}};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::{self, ZxdgOutputV1}};

#[derive(Default)]
struct Found(Vec<Place>);

pub fn list() -> Result<Vec<Place>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Found>(&conn)?;
    let qh = queue.handle();
    let manager: ZxdgOutputManagerV1 = globals.bind(&qh, 2..=3, ())?;
    let mut found = Found::default();
    let outputs = globals.contents().clone_list().into_iter().filter(|g| g.interface == WlOutput::interface().name);
    for (i, g) in outputs.enumerate() {
        let o: WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, ());
        found.0.push(Place { connector: String::new(), units: [0; 4], is_main: false });
        manager.get_xdg_output(&o, &qh, i);
    }
    queue.roundtrip(&mut found)?;
    queue.roundtrip(&mut found)?;
    found.0.retain(|p| !p.connector.is_empty() && p.units[2] > 0 && p.units[3] > 0);
    Ok(found.0)
}

impl Dispatch<ZxdgOutputV1, usize> for Found {
    fn event(me: &mut Self, _: &ZxdgOutputV1, e: zxdg_output_v1::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(p) = me.0.get_mut(*i) else { return };
        match e {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (p.units[0], p.units[1]) = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => (p.units[2], p.units[3]) = (width, height),
            zxdg_output_v1::Event::Name { name } => p.connector = name,
            _ => {}
        }
    }
}
impl Dispatch<ZxdgOutputManagerV1, ()> for Found {
    fn event(_: &mut Self, _: &ZxdgOutputManagerV1, _: <ZxdgOutputManagerV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<WlOutput, ()> for Found {
    fn event(_: &mut Self, _: &WlOutput, _: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<WlRegistry, GlobalListContents> for Found {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
