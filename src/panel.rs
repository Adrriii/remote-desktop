//! The app's own small windows on Linux, such as the PIN. The same drawings as on Windows.
use crate::ui::{self, Action, Hits, PANEL_SIZE, Paint, Panel};
use anyhow::{Context, Result};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_keyboard::{self, WlKeyboard},
    wl_pointer::{self, WlPointer},
    wl_registry::{self, WlRegistry},
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

pub const PIN_TIME: Duration = Duration::from_secs(120);

/// Closes the window from anywhere.
#[derive(Clone)]
pub struct Handle(Arc<OwnedFd>);

impl Handle {
    pub fn close(&self) {
        let _ = rustix::io::write(&*self.0, &1u64.to_ne_bytes());
    }
}

struct Window {
    panel: Panel,
    act: Box<dyn Fn(Action)>,
    started: Instant,
    qh: QueueHandle<Window>,
    shm: WlShm,
    seat: WlSeat,
    surface: WlSurface,
    view: Option<WpViewport>,
    toplevel: XdgToplevel,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    shapes: Option<WpCursorShapeManagerV1>,
    scale: u32,
    ready: bool,
    closed: bool,
    redraw: bool,
    hits: Hits,
    hover: Option<Action>,
    at: (f64, f64),
}

/// Shows a panel until a button is pressed, it is closed, or its time is over.
pub fn open(panel: Panel, act: impl Fn(Action) + Send + 'static) -> Result<Handle> {
    let bell = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
    let h = Handle(bell.clone());
    if crate::linux::on_x11() {
        return crate::x11::open_panel(panel, Box::new(act), bell).map(|_| h);
    }
    let conn = Connection::connect_to_env().context("no desktop to open a window on")?;
    std::thread::spawn(move || {
        if let Err(e) = show(&conn, panel, Box::new(act), &bell) {
            crate::net::log(&format!("window: {e:#}"));
        }
    });
    Ok(h)
}

fn show(conn: &Connection, panel: Panel, act: Box<dyn Fn(Action)>, bell: &OwnedFd) -> Result<()> {
    let (globals, mut queue) = registry_queue_init::<Window>(conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=5, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
    let wm: XdgWmBase = globals.bind(&qh, 1..=3, ())?;
    let seat: WlSeat = globals.bind(&qh, 5..=8, ())?;
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let surface = compositor.create_surface(&qh, ());
    let view = viewporter.map(|v| v.get_viewport(&surface, &qh, ()));
    if let (Some(_), Ok(m)) = (&view, globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())) {
        m.get_fractional_scale(&surface, &qh, ());
    }
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    let (w, h) = (PANEL_SIZE.0 as i32, PANEL_SIZE.1 as i32);
    toplevel.set_app_id("remote-desktop".into());
    toplevel.set_title(ui::title(&panel));
    toplevel.set_min_size(w, h);
    toplevel.set_max_size(w, h);
    surface.commit();
    let mut a = Window {
        panel,
        act,
        started: Instant::now(),
        qh: qh.clone(),
        shm,
        seat,
        surface,
        view,
        toplevel,
        pointer: None,
        keyboard: None,
        shapes: globals.bind(&qh, 1..=1, ()).ok(),
        scale: 120,
        ready: false,
        closed: false,
        redraw: true,
        hits: vec![],
        hover: None,
        at: (0.0, 0.0),
    };
    while !a.closed && a.started.elapsed() < PIN_TIME {
        queue.dispatch_pending(&mut a)?;
        if a.ready && std::mem::take(&mut a.redraw) {
            a.draw()?;
        }
        let _ = conn.flush();
        let Some(guard) = queue.prepare_read() else { continue };
        let (wl, over) = {
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN), PollFd::new(bell, PollFlags::IN)];
            let r = poll(&mut fds, Some(&Timespec { tv_sec: 0, tv_nsec: 200_000_000 }));
            // The bar that shows the time left.
            a.redraw |= matches!(r, Ok(0));
            (!fds[0].revents().is_empty(), !fds[1].revents().is_empty())
        };
        if wl {
            if let Err(wayland_client::backend::WaylandError::Io(e)) = guard.read() {
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(e.into());
                }
            }
        } else {
            drop(guard);
        }
        if over {
            break;
        }
    }
    a.toplevel.destroy();
    a.surface.destroy();
    let _ = conn.flush();
    Ok(())
}

impl Window {
    fn draw(&mut self) -> Result<()> {
        if let Panel::Pin(.., left) = &mut self.panel {
            *left = 1.0 - self.started.elapsed().as_secs_f32() / PIN_TIME.as_secs_f32();
        }
        let k = if self.view.is_some() { self.scale as f32 / 120.0 } else { 1.0 };
        let mut p = Paint::new(PANEL_SIZE.0, PANEL_SIZE.1, k);
        self.hits = ui::panel(&mut p, &self.panel, self.started.elapsed().as_secs_f32(), self.hover);
        // Without a frame from the desktop its edge would be lost on a dark background.
        p.outline(ui::area(0.5, 0.5, PANEL_SIZE.0 - 1.0, PANEL_SIZE.1 - 1.0), 0.0, 1.0, ui::LINE);
        let bytes = p.w * p.h * 4;
        let fd = rustix::fs::memfd_create("remote-desktop", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, bytes as u64)?;
        unsafe {
            let map = mmap(std::ptr::null_mut(), bytes, ProtFlags::READ | ProtFlags::WRITE, MapFlags::SHARED, &fd, 0)?;
            map.cast::<u32>().copy_from_nonoverlapping(p.px.as_ptr(), p.px.len());
            let _ = munmap(map, bytes);
        }
        let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &self.qh, ());
        let b = pool.create_buffer(0, p.w as i32, p.h as i32, p.w as i32 * 4, wl_shm::Format::Xrgb8888, &self.qh, ());
        pool.destroy();
        self.surface.attach(Some(&b), 0, 0);
        self.surface.damage_buffer(0, 0, p.w as i32, p.h as i32);
        if let Some(v) = &self.view {
            v.set_destination(PANEL_SIZE.0 as i32, PANEL_SIZE.1 as i32);
        }
        self.surface.commit();
        Ok(())
    }
    fn press(&mut self, a: Action) {
        (self.act)(a);
        self.closed = true;
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Window {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<XdgWmBase, ()> for Window {
    fn event(_: &mut Self, wm: &XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            wm.pong(serial);
        }
    }
}
impl Dispatch<XdgSurface, ()> for Window {
    fn event(a: &mut Self, s: &XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            s.ack_configure(serial);
            (a.ready, a.redraw) = (true, true);
        }
    }
}
impl Dispatch<XdgToplevel, ()> for Window {
    fn event(a: &mut Self, _: &XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Close = e {
            a.press(Action::Close);
        }
    }
}
impl Dispatch<WpFractionalScaleV1, ()> for Window {
    fn event(a: &mut Self, _: &WpFractionalScaleV1, e: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = e {
            (a.scale, a.redraw) = (scale.max(1), true);
        }
    }
}
impl Dispatch<WlBuffer, ()> for Window {
    fn event(_: &mut Self, b: &WlBuffer, e: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            b.destroy();
        }
    }
}
impl Dispatch<WlSeat, ()> for Window {
    fn event(a: &mut Self, s: &WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            if c.contains(wl_seat::Capability::Pointer) && a.pointer.is_none() {
                a.pointer = Some(s.get_pointer(qh, ()));
            }
            if c.contains(wl_seat::Capability::Keyboard) && a.keyboard.is_none() {
                a.keyboard = Some(s.get_keyboard(qh, ()));
            }
        }
    }
}
impl Dispatch<WlPointer, ()> for Window {
    fn event(a: &mut Self, p: &WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        use wl_pointer::{ButtonState, Event};
        let now = match e {
            Event::Enter { serial, surface_x, surface_y, .. } => {
                if let Some(m) = &a.shapes {
                    let d = m.get_pointer(p, qh, ());
                    d.set_shape(serial, Shape::Default);
                    d.destroy();
                }
                Some((surface_x, surface_y))
            }
            Event::Motion { surface_x, surface_y, .. } => Some((surface_x, surface_y)),
            Event::Leave { .. } => Some((-1.0, -1.0)),
            Event::Button { serial, button: 0x110, state, .. } => {
                let on = ui::hit(&a.hits, a.at.0 as f32, a.at.1 as f32);
                match (on, state) {
                    (Some(x), WEnum::Value(ButtonState::Released)) => a.press(x),
                    (None, WEnum::Value(ButtonState::Pressed)) => a.toplevel._move(&a.seat, serial),
                    _ => {}
                }
                None
            }
            _ => None,
        };
        if let Some(at) = now {
            a.at = at;
            let h = ui::hit(&a.hits, at.0 as f32, at.1 as f32);
            a.redraw |= h != a.hover;
            a.hover = h;
        }
    }
}
impl Dispatch<WlKeyboard, ()> for Window {
    fn event(a: &mut Self, _: &WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Key { key: 1, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } = e {
            a.press(Action::Close);
        }
    }
}
delegate_noop!(Window: WlCompositor);
delegate_noop!(Window: WlShmPool);
delegate_noop!(Window: WpViewporter);
delegate_noop!(Window: WpViewport);
delegate_noop!(Window: WpFractionalScaleManagerV1);
delegate_noop!(Window: WpCursorShapeManagerV1);
delegate_noop!(Window: WpCursorShapeDeviceV1);
delegate_noop!(Window: ignore WlShm);
delegate_noop!(Window: ignore WlSurface);