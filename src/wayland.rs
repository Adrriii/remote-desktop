//! The viewer's window on Wayland desktops. Speaks Wayland directly, so that it needs no libraries.
use crate::client::Client;
use crate::codec::{Frame, Rect};
use crate::net::{self, both, to_host};
use crate::ui::{self, Area, Paint};
use crate::viewer::{self, Cursor, Do, Edge, Image, Lock, NAME, Prefs, merge};
use anyhow::{Context, Result};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_keyboard::{self, WlKeyboard},
    wl_pointer::{self, WlPointer},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1, zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, ResizeEdge, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

const OWN_MIME: &str = "application/x-remote-desktop";
const FILES_MIME: &str = "text/uri-list";
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// Which buffer a release event is about.
#[derive(Clone, Copy)]
enum Role {
    Picture(u32, usize),
    /// Used for one commit, then thrown away.
    Once,
}

struct Buf {
    wl: WlBuffer,
    busy: bool,
    /// Areas where this buffer is older than the picture.
    stale: Vec<Rect>,
}

struct Shm {
    generation: u32,
    w: usize,
    h: usize,
    map: *mut u32,
    bufs: Vec<Buf>,
}

impl Shm {
    fn pixels(&mut self, i: usize) -> &mut [u32] {
        let n = self.w * self.h;
        assert!(i < self.bufs.len());
        unsafe { std::slice::from_raw_parts_mut(self.map.add(i * n), n) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        for b in &self.bufs {
            b.wl.destroy();
        }
        let _ = unsafe { munmap(self.map.cast(), self.w * self.h * 4 * self.bufs.len()) };
    }
}

struct Layer {
    surface: WlSurface,
    view: WpViewport,
    place: WlSubsurface,
}

type App = viewer::App<Desk>;
type Offer = (WlDataOffer, Vec<String>);

pub struct Desk {
    qh: QueueHandle<App>,
    conn: Connection,
    shm: WlShm,
    surface: WlSurface,
    viewport: WpViewport,
    xdg: XdgSurface,
    toplevel: XdgToplevel,
    inhibit: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    seat: WlSeat,
    pointer: Option<WlPointer>,
    constraints: Option<ZwpPointerConstraintsV1>,
    relative: Option<ZwpRelativePointerManagerV1>,
    lock: Option<(ZwpLockedPointerV1, ZwpRelativePointerV1)>,
    keyboard: Option<WlKeyboard>,
    data_manager: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,
    picture: Option<Shm>,
    picture_layer: Layer,
    generation: u32,
    sheets: [Layer; 4],
    ghost: Layer,
    cursor: WlSurface,
    cursor_view: WpViewport,
    /// Of the pointer's last arrival, and of the last input.
    enter: u32,
    serial: u32,
    offers: Vec<Offer>,
    selection: Option<Offer>,
    dropping: Option<Offer>,
    source: Option<(WlDataSource, String)>,
}

viewer::is_window!(Desk);

pub fn show(target: Option<net::Id>, address: Option<String>, _: &str) -> Result<()> {
    let bell = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
    let ring = bell.clone();
    let client = Client::new(target, Box::new(move || {
        let _ = rustix::io::write(&*ring, &1u64.to_ne_bytes());
    }));
    let prefs = Prefs::load();

    let conn = Connection::connect_to_env().context("No desktop was found to open a window on.")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=5, ())?;
    let sub: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
    let wm: XdgWmBase = globals.bind(&qh, 1..=3, ())?;
    let seat: WlSeat = globals.bind(&qh, 5..=8, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).context("This desktop is too old: it lacks wp_viewporter.")?;
    let data_manager: Option<WlDataDeviceManager> = globals.bind(&qh, 3..=3, ()).ok();

    let surface = compositor.create_surface(&qh, ());
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    if let Ok(m) = globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ()) {
        m.get_fractional_scale(&surface, &qh, ());
    }
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(NAME.into());
    toplevel.set_title(NAME.into());
    toplevel.set_min_size(560, 420);
    toplevel.set_maximized();
    if prefs.full {
        toplevel.set_fullscreen(None);
    }
    // The tab strip is the title bar.
    if let Ok(m) = globals.bind::<ZxdgDecorationManagerV1, _, _>(&qh, 1..=1, ()) {
        m.get_toplevel_decoration(&toplevel, &qh, ()).set_mode(Mode::ClientSide);
    }
    // A second screen should not go dark because the viewing computer itself is not being touched.
    if let Ok(m) = globals.bind::<ZwpIdleInhibitManagerV1, _, _>(&qh, 1..=1, ()) {
        m.create_inhibitor(&surface, &qh, ());
    }
    surface.commit();

    // Input goes through every layer to the window itself. Later layers are higher.
    let nothing = compositor.create_region(&qh, ());
    let layer = || {
        let s = compositor.create_surface(&qh, ());
        let place = sub.get_subsurface(&s, &surface, &qh, ());
        place.set_desync();
        s.set_input_region(Some(&nothing));
        Layer { view: viewporter.get_viewport(&s, &qh, ()), surface: s, place }
    };
    let (picture_layer, ghost) = (layer(), layer());
    let sheets = [(); 4].map(|_| layer());
    nothing.destroy();
    let cursor = compositor.create_surface(&qh, ());

    let desk = Desk {
        qh: qh.clone(),
        conn: conn.clone(),
        cursor_view: viewporter.get_viewport(&cursor, &qh, ()),
        data_device: data_manager.as_ref().map(|m| m.get_data_device(&seat, &qh, ())),
        inhibit: globals.bind(&qh, 1..=1, ()).ok(),
        inhibitor: None,
        constraints: globals.bind(&qh, 1..=1, ()).ok(),
        relative: globals.bind(&qh, 1..=1, ()).ok(),
        lock: None,
        shm,
        surface,
        viewport,
        xdg,
        toplevel,
        seat,
        pointer: None,
        keyboard: None,
        data_manager,
        picture: None,
        picture_layer,
        generation: 0,
        sheets,
        ghost,
        cursor,
        enter: 0,
        serial: 0,
        offers: vec![],
        selection: None,
        dropping: None,
        source: None,
    };
    let mut app = App::new(client.clone(), desk, prefs);
    // Someone is looking at it, even if nothing here is touched.
    let _awake = crate::portal::stay_awake();
    std::thread::spawn(move || client.run(address));

    while !app.closed {
        queue.dispatch_pending(&mut app)?;
        app.update()?;
        would_block(conn.flush())?;
        let Some(guard) = queue.prepare_read() else { continue };
        let wait = app.next_wakeup();
        let t = Timespec { tv_sec: wait.as_secs() as i64, tv_nsec: wait.subsec_nanos() as i64 };
        let (wl, rung) = {
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN), PollFd::new(&*bell, PollFlags::IN)];
            match poll(&mut fds, Some(&t)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            (!fds[0].revents().is_empty(), !fds[1].revents().is_empty())
        };
        if wl {
            would_block(guard.read().map(|_| ()))?;
        } else {
            drop(guard);
        }
        if rung {
            let _ = rustix::io::read(&*bell, &mut [0u8; 8]);
        }
        app.repeat_key();
    }
    app.client.send(to_host::RELEASE, &[]);
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
}

fn would_block(r: std::result::Result<(), wayland_client::backend::WaylandError>) -> Result<()> {
    match r {
        Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        r => Ok(r?),
    }
}

/// Local paths in a dropped `text/uri-list`.
pub fn dropped_paths(list: &str) -> Vec<PathBuf> {
    let decode = |s: &str| {
        let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
        while i < b.len() {
            let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
            out.push(hex.unwrap_or(b[i]));
            i += if hex.is_some() { 3 } else { 1 };
        }
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(out).into()
    };
    // "file:///path", or with the machine's name before the path.
    list.lines().filter_map(|l| l.trim().strip_prefix("file://")).filter_map(|l| l.find('/').map(|i| decode(&l[i..]))).collect()
}

impl Desk {
    pub fn commit(&mut self) {
        self.surface.commit();
    }
    pub fn finish(&mut self) -> Result<()> {
        Ok(())
    }

    /// Gives the window its size; a single pixel fills it with the background.
    pub fn size(&mut self, (w, h): (i32, i32), _: u32) -> Result<()> {
        self.attach_once(&self.surface, &self.viewport, 1, 1, &[0xff00_0000 | ui::INK], (w, h))?;
        self.xdg.set_window_geometry(0, 0, w, h);
        Ok(())
    }

    /// Gets ready for pictures of this size.
    pub fn picture(&mut self, w: usize, h: usize) -> Result<()> {
        self.generation += 1;
        self.picture = None;
        self.picture = Some(self.make_buffers(w, h)?);
        Ok(())
    }

    pub fn place_picture(&mut self, shown: (i32, i32, i32, i32)) {
        self.picture_layer.place.set_position(shown.0, shown.1);
    }

    /// Shows what changed. False when it cannot take anything now; it asks again by itself.
    pub fn present(&mut self, f: &Frame, damage: &[Rect], (cx, cy, cw, ch): (usize, usize, usize, usize), shown: (i32, i32, i32, i32)) -> bool {
        let whole = Rect { x: 0, y: 0, w: f.w, h: f.h };
        let view = &self.picture_layer.view;
        view.set_source(cx as f64, cy as f64, cw as f64, ch as f64);
        view.set_destination(shown.2, shown.3);
        if damage.is_empty() {
            self.picture_layer.surface.commit();
            return true;
        }
        let Some(p) = self.picture.as_mut() else { return true };
        let Some(i) = p.bufs.iter().position(|b| !b.busy) else { return false };
        for b in &mut p.bufs {
            b.stale.extend_from_slice(damage);
            if b.stale.len() > 400 {
                b.stale = vec![whole];
            }
        }
        let stale = std::mem::take(&mut p.bufs[i].stale);
        let px = p.pixels(i);
        for r in merge(&stale) {
            for y in r.y..r.y + r.h {
                let a = y * f.w + r.x;
                px[a..a + r.w].copy_from_slice(&f.px[a..a + r.w]);
            }
        }
        p.bufs[i].busy = true;
        let s = &self.picture_layer.surface;
        s.attach(Some(&p.bufs[i].wl), 0, 0);
        for r in damage {
            s.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
        s.commit();
        true
    }

    pub fn draw_sheet(&mut self, i: usize, place: Area, moved: bool, p: Paint) -> Result<()> {
        let l = &self.sheets[i];
        if moved {
            l.place.set_position(place.x as i32, place.y as i32);
        }
        self.attach_once(&l.surface, &l.view, p.w, p.h, &p.px, (place.w as i32, place.h as i32))?;
        l.surface.commit();
        if moved {
            // Places take effect with the window's own commit.
            self.surface.commit();
        }
        Ok(())
    }
    pub fn clear_sheet(&mut self, i: usize) {
        self.clear(&self.sheets[i]);
    }

    fn draw_image(&self, s: &WlSurface, v: &WpViewport, i: &Image) -> Option<(i32, i32)> {
        self.attach_once(s, v, i.w, i.h, &i.px, i.size).ok()?;
        s.commit();
        Some(i.hot)
    }
    pub fn draw_ghost(&mut self, i: Image) {
        self.draw_image(&self.ghost.surface, &self.ghost.view, &i);
    }
    pub fn move_ghost(&mut self, x: i32, y: i32) {
        self.ghost.place.set_position(x, y);
    }
    pub fn hide_ghost(&mut self) {
        self.clear(&self.ghost);
    }

    pub fn set_cursor(&mut self, want: Cursor, image: Option<Image>, scale: u32) {
        let Some(p) = self.pointer.clone() else { return };
        let hot = match want {
            Cursor::Remote => image.and_then(|i| self.draw_image(&self.cursor, &self.cursor_view, &i)),
            Cursor::Arrow => {
                let mut a = Paint::new(16.0, 24.0, scale as f32 / 120.0);
                ui::arrow(&mut a);
                let r = self.attach_once(&self.cursor, &self.cursor_view, a.w, a.h, &a.px, (16, 24));
                self.cursor.commit();
                r.ok().map(|_| (1, 1))
            }
            _ => None,
        };
        match hot {
            Some((x, y)) => p.set_cursor(self.enter, Some(&self.cursor), x, y),
            None => p.set_cursor(self.enter, None, 0, 0),
        }
    }

    pub fn lock(&mut self) -> Lock {
        let (Some(c), Some(r), Some(p)) = (&self.constraints, &self.relative, &self.pointer) else { return Lock::Unsupported };
        self.lock = Some((c.lock_pointer(&self.surface, p, None, Lifetime::Persistent, &self.qh, ()), r.get_relative_pointer(p, &self.qh, ())));
        self.surface.commit();
        Lock::Asked
    }
    pub fn unlock(&mut self, at: Option<(f64, f64)>) {
        if let Some((lock, relative)) = self.lock.take() {
            if let Some((x, y)) = at {
                lock.set_cursor_position_hint(x, y);
                self.surface.commit();
            }
            lock.destroy();
            relative.destroy();
            self.surface.commit();
        }
    }

    pub fn window(&mut self, what: Do) {
        let t = &self.toplevel;
        match what {
            Do::Minimize => t.set_minimized(),
            Do::Maximize(true) => t.set_maximized(),
            Do::Maximize(false) => t.unset_maximized(),
            Do::Full(true) => t.set_fullscreen(None),
            Do::Full(false) => t.unset_fullscreen(),
            Do::Move => t._move(&self.seat, self.serial),
            Do::Resize(e) => {
                let e = match e {
                    Edge::Left => ResizeEdge::Left,
                    Edge::Right => ResizeEdge::Right,
                    Edge::Top => ResizeEdge::Top,
                    Edge::Bottom => ResizeEdge::Bottom,
                    Edge::TopLeft => ResizeEdge::TopLeft,
                    Edge::TopRight => ResizeEdge::TopRight,
                    Edge::BottomLeft => ResizeEdge::BottomLeft,
                    Edge::BottomRight => ResizeEdge::BottomRight,
                };
                t.resize(&self.seat, self.serial, e);
            }
        }
    }

    pub fn grab_keys(&mut self, on: bool) {
        if on && self.inhibitor.is_none() {
            self.inhibitor = self.inhibit.as_ref().map(|m| m.inhibit_shortcuts(&self.surface, &self.seat, &self.qh, ()));
        } else if !on {
            if let Some(i) = self.inhibitor.take() {
                i.destroy();
            }
        }
    }

    /// Leaves one see-through pixel. Some desktops do not redraw what was below a layer that is
    /// taken away, but all of them do when it shrinks.
    fn clear(&self, l: &Layer) {
        if let Err(e) = self.attach_once(&l.surface, &l.view, 1, 1, &[0], (1, 1)) {
            eprintln!("{e:#}");
        }
        l.surface.commit();
    }

    /// Hands pixels to a surface in a buffer of their own, shown at `size` logical units.
    fn attach_once(&self, s: &WlSurface, v: &WpViewport, w: usize, h: usize, px: &[u32], size: (i32, i32)) -> Result<()> {
        let bytes = w * h * 4;
        let (fd, map) = self.map(bytes)?;
        unsafe {
            map.copy_from_nonoverlapping(px[..w * h].as_ptr(), w * h);
            let _ = munmap(map.cast(), bytes);
        }
        let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &self.qh, ());
        let b = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888, &self.qh, Role::Once);
        pool.destroy();
        s.attach(Some(&b), 0, 0);
        s.damage_buffer(0, 0, w as i32, h as i32);
        v.set_destination(size.0, size.1);
        Ok(())
    }

    fn map(&self, bytes: usize) -> Result<(OwnedFd, *mut u32)> {
        let fd = rustix::fs::memfd_create(NAME, rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, bytes as u64)?;
        let p = unsafe { mmap(std::ptr::null_mut(), bytes, ProtFlags::READ | ProtFlags::WRITE, MapFlags::SHARED, &fd, 0)? };
        Ok((fd, p.cast()))
    }

    fn make_buffers(&self, w: usize, h: usize) -> Result<Shm> {
        let one = w * h * 4;
        let (fd, map) = self.map(one * 3)?;
        let pool = self.shm.create_pool(fd.as_fd(), (one * 3) as i32, &self.qh, ());
        let bufs = (0..3)
            .map(|i| Buf {
                wl: pool.create_buffer((one * i) as i32, w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Xrgb8888, &self.qh, Role::Picture(self.generation, i)),
                busy: false,
                stale: vec![Rect { x: 0, y: 0, w, h }],
            })
            .collect();
        pool.destroy();
        Ok(Shm { generation: self.generation, w, h, map, bufs })
    }

    /// Puts text copied on the other computer on this one's clipboard.
    pub fn copy(&mut self, text: String) {
        let (Some(m), Some(d)) = (&self.data_manager, &self.data_device) else { return };
        let s = m.create_data_source(&self.qh, ());
        for t in TEXT_MIMES {
            s.offer(t.into());
        }
        s.offer(OWN_MIME.into());
        d.set_selection(Some(&s), self.serial);
        self.source = Some((s, text));
    }

    fn take_offer(&mut self, id: &WlDataOffer) -> Option<Offer> {
        let i = self.offers.iter().position(|(o, _)| o.id() == id.id())?;
        Some(self.offers.swap_remove(i))
    }

    fn receive(&self, offer: &WlDataOffer, mime: &str) -> Option<OwnedFd> {
        let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
        offer.receive(mime.to_string(), w.as_fd());
        let _ = self.conn.flush();
        Some(r)
    }
}

// ---------------------------------------------------------------- clipboard and dropped files

/// Text copied here goes to the other computer.
fn send_selection(a: &App) {
    let Some((offer, mimes)) = &a.desk.selection else { return };
    // Password managers mark what should not leave the machine.
    if !a.prefs.clipboard || a.to_copy.is_some() || mimes.iter().any(|m| m == OWN_MIME || m == "x-kde-passwordManagerHint") {
        return;
    }
    let Some(mime) = TEXT_MIMES.iter().find(|t| mimes.iter().any(|m| m == *t)) else { return };
    let Some(r) = a.desk.receive(offer, mime) else { return };
    let (client, last) = (a.client.clone(), a.last_clip.clone());
    std::thread::spawn(move || {
        let mut b = Vec::new();
        if File::from(r).take(4 << 20).read_to_end(&mut b).is_ok() {
            let t = String::from_utf8_lossy(&b).into_owned();
            if App::is_news(&last, &t) {
                client.send(both::CLIPBOARD, t.as_bytes());
            }
        }
    });
}

/// Files dropped on the picture go to the other computer's Downloads folder.
fn receive_files(a: &mut App) {
    let Some((offer, _)) = a.desk.dropping.take() else { return };
    a.unsay();
    let Some(r) = a.desk.receive(&offer, FILES_MIME) else { return offer.destroy() };
    let (client, conn) = (a.client.clone(), a.desk.conn.clone());
    std::thread::spawn(move || {
        let mut b = String::new();
        let _ = File::from(r).take(1 << 20).read_to_string(&mut b);
        offer.finish();
        offer.destroy();
        let _ = conn.flush();
        client.drop_files(dropped_paths(&b));
    });
}

// ---------------------------------------------------------------- Wayland events

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<XdgWmBase, ()> for App {
    fn event(_: &mut Self, wm: &XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            wm.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for App {
    fn event(a: &mut Self, s: &XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            s.ack_configure(serial);
            a.configured = true;
            a.relayout = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for App {
    fn event(a: &mut Self, _: &XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            xdg_toplevel::Event::Configure { width, height, states } => {
                let has = |s: xdg_toplevel::State| states.chunks_exact(4).any(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) == s as u32);
                let full = has(xdg_toplevel::State::Fullscreen);
                let maximized = has(xdg_toplevel::State::Maximized);
                if width > 0 && height > 0 {
                    a.window = (width, height);
                } else if a.fullscreen != full || a.maximized != maximized {
                    // Left to us: something that fits any screen.
                    a.window = (1280, 800);
                }
                a.maximized = maximized;
                if std::mem::replace(&mut a.fullscreen, full) != full {
                    a.controls = false;
                    a.grab_shortcuts();
                    a.tell_about_tabs();
                }
            }
            xdg_toplevel::Event::Close => a.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(a: &mut Self, _: &WpFractionalScaleV1, e: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = e {
            a.scale = scale.max(1);
            a.relayout = true;
            a.cursor_now = Cursor::Unset;
        }
    }
}

impl Dispatch<WlBuffer, Role> for App {
    fn event(a: &mut Self, b: &WlBuffer, e: wl_buffer::Event, role: &Role, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            match *role {
                Role::Picture(g, i) => {
                    if let Some(p) = a.desk.picture.as_mut().filter(|p| p.generation == g) {
                        p.bufs[i].busy = false;
                    }
                }
                Role::Once => b.destroy(),
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(a: &mut Self, s: &WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            // Docks and Bluetooth mice come and go.
            match (c.contains(wl_seat::Capability::Pointer), a.desk.pointer.clone()) {
                (true, None) => a.desk.pointer = Some(s.get_pointer(qh, ())),
                (false, Some(p)) => {
                    a.end_lock();
                    p.release();
                    (a.desk.pointer, a.inside) = (None, false);
                }
                _ => {}
            }
            match (c.contains(wl_seat::Capability::Keyboard), &a.desk.keyboard) {
                (true, None) => a.desk.keyboard = Some(s.get_keyboard(qh, ())),
                (false, Some(k)) => {
                    k.release();
                    (a.desk.keyboard, a.focus, a.held) = (None, false, None);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for App {
    fn event(a: &mut Self, _: &WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::{Axis, ButtonState, Event};
        match e {
            Event::Enter { serial, surface_x, surface_y, .. } => {
                (a.desk.enter, a.inside) = (serial, true);
                a.cursor_now = Cursor::Unset;
                a.moved(surface_x, surface_y);
            }
            Event::Leave { .. } => {
                a.inside = false;
                a.pressed_here = None;
            }
            Event::Motion { surface_x, surface_y, .. } => a.moved(surface_x, surface_y),
            Event::Button { serial, button, state, .. } => {
                if let Some(b) = button.checked_sub(0x110).filter(|b| *b < 5) {
                    a.desk.serial = serial;
                    a.button(b as u8, state == WEnum::Value(ButtonState::Pressed));
                }
            }
            Event::Axis { axis: WEnum::Value(axis), value, .. } => match axis {
                Axis::VerticalScroll => a.wheel.1 += value * 8.0,
                Axis::HorizontalScroll => a.wheel.0 += value * 8.0,
                _ => {}
            },
            Event::AxisValue120 { axis: WEnum::Value(axis), value120 } => match axis {
                Axis::VerticalScroll => a.wheel120.1 += value120,
                Axis::HorizontalScroll => a.wheel120.0 += value120,
                _ => {}
            },
            Event::Frame => a.pointer_frame(),
            _ => {}
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for App {
    fn event(a: &mut Self, l: &ZwpLockedPointerV1, e: zwp_locked_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if a.desk.lock.as_ref().is_none_or(|(now, _)| now.id() != l.id()) {
            return;
        }
        match e {
            zwp_locked_pointer_v1::Event::Locked => a.set_free(),
            zwp_locked_pointer_v1::Event::Unlocked => a.locked = false,
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for App {
    fn event(a: &mut Self, _: &ZwpRelativePointerV1, e: zwp_relative_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = e {
            a.moved_by(dx, dy);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(a: &mut Self, _: &WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_keyboard::{Event, KeyState};
        match e {
            Event::Enter { serial, .. } => {
                a.desk.serial = serial;
                a.focus = true;
            }
            Event::Leave { .. } => {
                a.focus = false;
                a.held = None;
                a.mods = [false; 6];
                a.client.send(to_host::RELEASE, &[]);
            }
            Event::Key { serial, key, state: WEnum::Value(state), .. } if state != KeyState::Repeated => {
                a.desk.serial = serial;
                a.key(key, state == KeyState::Pressed);
            }
            Event::RepeatInfo { rate, delay } => a.repeat = (rate, delay),
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for App {
    fn event(a: &mut Self, _: &WlDataDevice, e: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_device::Event::DataOffer { id } => a.desk.offers.push((id, vec![])),
            wl_data_device::Event::Selection { id } => {
                if let Some((old, _)) = a.desk.selection.take() {
                    old.destroy();
                }
                a.desk.selection = id.and_then(|id| a.desk.take_offer(&id));
                send_selection(a);
            }
            wl_data_device::Event::Enter { serial, id: Some(id), .. } => {
                let Some((offer, mimes)) = a.desk.take_offer(&id) else { return };
                if a.live() && mimes.iter().any(|m| m == FILES_MIME) {
                    offer.accept(serial, Some(FILES_MIME.into()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    let host = a.client.view.lock().unwrap().host.clone();
                    a.say(format!("Drop to copy to the Downloads folder of {host}"), 60);
                    a.desk.dropping = Some((offer, mimes));
                } else {
                    offer.accept(serial, None);
                    offer.destroy();
                }
            }
            wl_data_device::Event::Leave => {
                if let Some((offer, _)) = a.desk.dropping.take() {
                    offer.destroy();
                    a.unsay();
                }
            }
            wl_data_device::Event::Drop => receive_files(a),
            _ => {}
        }
    }
    event_created_child!(App, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for App {
    fn event(a: &mut Self, o: &WlDataOffer, e: wl_data_offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = e {
            if let Some((_, m)) = a.desk.offers.iter_mut().find(|(cur, _)| cur.id() == o.id()) {
                m.push(mime_type);
            }
        }
    }
}

impl Dispatch<WlDataSource, ()> for App {
    fn event(a: &mut Self, s: &WlDataSource, e: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_source::Event::Send { fd, .. } => {
                if let Some((_, t)) = a.desk.source.as_ref().filter(|(cur, _)| cur.id() == s.id()) {
                    let t = t.clone();
                    std::thread::spawn(move || File::from(fd).write_all(t.as_bytes()));
                }
            }
            wl_data_source::Event::Cancelled => {
                s.destroy();
                if a.desk.source.as_ref().is_some_and(|(cur, _)| cur.id() == s.id()) {
                    a.desk.source = None;
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(App: WlCompositor);
delegate_noop!(App: WlSubcompositor);
delegate_noop!(App: WlSubsurface);
delegate_noop!(App: WlRegion);
delegate_noop!(App: WlShmPool);
delegate_noop!(App: WlDataDeviceManager);
delegate_noop!(App: WpViewporter);
delegate_noop!(App: WpViewport);
delegate_noop!(App: WpFractionalScaleManagerV1);
delegate_noop!(App: ZwpIdleInhibitManagerV1);
delegate_noop!(App: ZwpIdleInhibitorV1);
delegate_noop!(App: ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(App: ZxdgDecorationManagerV1);
delegate_noop!(App: ignore ZxdgToplevelDecorationV1);
delegate_noop!(App: ZwpPointerConstraintsV1);
delegate_noop!(App: ZwpRelativePointerManagerV1);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore ZwpKeyboardShortcutsInhibitorV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_files_are_found() {
        let l = "# comment\r\nfile:///home/a/caf%C3%A9%20100%25.txt\r\nfile://elsewhere/tmp/x\r\nhttps://example.com/y\r\n";
        assert_eq!(dropped_paths(l), [PathBuf::from("/home/a/café 100%.txt"), PathBuf::from("/tmp/x")]);
    }
}
