//! The Linux window: shows the picture and passes on input. Speaks Wayland directly, so the
//! program needs no libraries on the laptop.
use crate::client::Client;
use crate::codec::{Frame, Rect};
use crate::net::{both, to_host};
use anyhow::{Context, Result};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::WlDataDeviceManager,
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
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

const OWN_MIME: &str = "application/x-sidescreen";
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub const HELP: &str = "Ctrl+Alt+Shift with:\nF1 this help and numbers\nF2 next screen\nF3 sound on/off\nF4 close\nF11 full screen\nF12 keep Alt+Tab and Super on the laptop";

/// Which buffer a release event is about.
#[derive(Clone, Copy)]
enum Role {
    Picture(u32, usize),
    Cursor,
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

struct App {
    client: Arc<Client>,
    qh: QueueHandle<App>,
    shm: WlShm,
    surface: WlSurface,
    viewport: WpViewport,
    toplevel: XdgToplevel,
    inhibit: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    seat: WlSeat,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    data_manager: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,

    picture: Option<Shm>,
    generation: u32,
    /// Changed areas not yet handed to the compositor.
    damage: Vec<Rect>,
    overlay: Option<String>,
    redraw: bool,

    configured: bool,
    closed: bool,
    fullscreen: bool,
    asked: (i32, i32),
    /// Pixels per logical unit, in 1/120.
    scale: u32,
    /// Size of the picture on the laptop's desktop, in logical units.
    shown: (i32, i32),

    cursor: WlSurface,
    cursor_view: WpViewport,
    /// The PC's pointer, drawn when its own mouse is moving on this screen.
    ghost: WlSurface,
    ghost_view: WpViewport,
    ghost_place: WlSubsurface,
    ghost_on: bool,
    shape: Option<(usize, usize, i32, i32, Vec<u32>)>,
    enter: Option<u32>,
    local_move: Instant,
    at: Option<(u16, u16)>,
    wheel: (f64, f64),
    wheel120: (i32, i32),

    focus: bool,
    mods: [bool; 6],
    repeat: (i32, i32),
    held: Option<(u32, Instant)>,
    pin: Option<String>,
    help: bool,
    note: Option<(String, Instant)>,

    serial: u32,
    offer: Option<(WlDataOffer, Vec<String>)>,
    source: Option<(WlDataSource, String)>,
    to_copy: Option<String>,
    last_clip: Arc<std::sync::Mutex<String>>,
}

pub fn run(host: Option<String>) -> Result<()> {
    // A second click on "Open" must not start a second viewer.
    std::fs::create_dir_all(crate::net::data_dir())?;
    let lock = File::create(crate::net::data_dir().join("viewer.lock"))?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(());
    }
    let bell = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
    let ring = bell.clone();
    let client = Client::new(Box::new(move || {
        let _ = rustix::io::write(&*ring, &1u64.to_ne_bytes());
    }));

    let conn = Connection::connect_to_env().context("no Wayland session found")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=5, ())?;
    let sub: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
    let wm: XdgWmBase = globals.bind(&qh, 1..=3, ())?;
    let seat: WlSeat = globals.bind(&qh, 5..=8, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).context("this desktop lacks wp_viewporter")?;
    let data_manager: Option<WlDataDeviceManager> = globals.bind(&qh, 3..=3, ()).ok();

    let surface = compositor.create_surface(&qh, ());
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    if let Ok(m) = globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ()) {
        m.get_fractional_scale(&surface, &qh, ());
    }
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id("sidescreen".into());
    toplevel.set_title("SideScreen".into());
    toplevel.set_fullscreen(None);
    if let Ok(m) = globals.bind::<ZxdgDecorationManagerV1, _, _>(&qh, 1..=1, ()) {
        m.get_toplevel_decoration(&toplevel, &qh, ()).set_mode(Mode::ServerSide);
    }
    // A second screen should not go dark because the laptop itself is not being touched.
    if let Ok(m) = globals.bind::<ZwpIdleInhibitManagerV1, _, _>(&qh, 1..=1, ()) {
        m.create_inhibitor(&surface, &qh, ());
    }
    surface.commit();

    let cursor = compositor.create_surface(&qh, ());
    let ghost = compositor.create_surface(&qh, ());
    let ghost_place = sub.get_subsurface(&ghost, &surface, &qh, ());
    ghost_place.set_desync();
    // Clicks go through the drawn pointer to the picture.
    let nothing = compositor.create_region(&qh, ());
    ghost.set_input_region(Some(&nothing));
    nothing.destroy();

    let mut app = App {
        client: client.clone(),
        qh: qh.clone(),
        cursor_view: viewporter.get_viewport(&cursor, &qh, ()),
        ghost_view: viewporter.get_viewport(&ghost, &qh, ()),
        data_device: data_manager.as_ref().map(|m| m.get_data_device(&seat, &qh, ())),
        inhibit: globals.bind(&qh, 1..=1, ()).ok(),
        inhibitor: None,
        shm,
        surface,
        viewport,
        toplevel,
        seat,
        pointer: None,
        keyboard: None,
        data_manager,
        picture: None,
        generation: 0,
        damage: vec![],
        overlay: None,
        redraw: true,
        configured: false,
        closed: false,
        fullscreen: true,
        asked: (0, 0),
        scale: 120,
        shown: (1, 1),
        cursor,
        ghost,
        ghost_place,
        ghost_on: false,
        shape: None,
        enter: None,
        local_move: Instant::now() - Duration::from_secs(9),
        at: None,
        wheel: (0.0, 0.0),
        wheel120: (0, 0),
        focus: false,
        mods: [false; 6],
        repeat: (25, 500),
        held: None,
        pin: None,
        help: false,
        note: None,
        serial: 0,
        offer: None,
        source: None,
        to_copy: None,
        last_clip: Arc::default(),
    };
    app.grab_shortcuts(true);
    std::thread::spawn(move || client.run(host));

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

/// Neighbouring tiles become one area, so the compositor gets a short list.
fn merge(rects: &[Rect]) -> Vec<Rect> {
    let mut v = rects.to_vec();
    v.sort_by_key(|r| (r.y, r.h, r.x));
    let mut rows: Vec<Rect> = Vec::new();
    for r in v {
        match rows.last_mut() {
            Some(l) if l.y == r.y && l.h == r.h && r.x <= l.x + l.w => l.w = l.w.max(r.x + r.w - l.x),
            _ => rows.push(r),
        }
    }
    let mut out: Vec<Rect> = Vec::new();
    for r in rows {
        match out.iter_mut().find(|l| l.x == r.x && l.w == r.w && l.y + l.h == r.y) {
            Some(l) => l.h += r.h,
            None => out.push(r),
        }
    }
    out
}

fn draw_text(px: &mut [u32], w: usize, h: usize, text: &str) {
    let lines: Vec<Vec<u8>> = text.lines().map(|l| l.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect()).collect();
    let longest = lines.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let s = (w / (longest * 8 + 16)).clamp(1, 3);
    let (bw, bh) = ((longest * 8 + 8) * s, (lines.len() * 12 + 8) * s);
    let (x0, y0) = (w.saturating_sub(bw) / 2, h.saturating_sub(bh) / 2);
    for y in y0..(y0 + bh).min(h) {
        px[y * w + x0..y * w + (x0 + bw).min(w)].fill(0x20_2428);
    }
    for (n, l) in lines.iter().enumerate() {
        let left = x0 + (bw - l.len() * 8 * s) / 2;
        for (k, &c) in l.iter().enumerate() {
            let glyph = font8x8::legacy::BASIC_LEGACY[(c & 127) as usize];
            for gy in 0..8 * s {
                for gx in 0..8 * s {
                    let (x, y) = (left + k * 8 * s + gx, y0 + (n * 12 + 6) * s + gy);
                    if glyph[gy / s] >> (gx / s) & 1 != 0 && x < w && y < h {
                        px[y * w + x] = 0xf0f0f0;
                    }
                }
            }
        }
    }
}

impl App {
    fn next_wakeup(&self) -> Duration {
        let now = Instant::now();
        let mut t = Duration::from_millis(500);
        if let Some((_, at)) = self.held {
            t = t.min(at.saturating_duration_since(now));
        }
        if let Some((_, until)) = &self.note {
            t = t.min(until.saturating_duration_since(now));
        }
        t
    }

    fn say(&mut self, text: &str) {
        self.note = Some((text.into(), Instant::now() + Duration::from_millis(1500)));
    }

    /// Brings window, pointer and clipboard in line with what arrived from the PC.
    fn update(&mut self) -> Result<()> {
        let client = self.client.clone();
        let mut v = client.view.lock().unwrap();
        self.damage.append(&mut v.damage);
        if v.ask_pin && self.pin.is_none() {
            self.pin = Some(String::new());
        } else if !v.ask_pin {
            self.pin = None;
        }
        if self.note.as_ref().is_some_and(|(_, t)| *t <= Instant::now()) {
            self.note = None;
        }
        let overlay = if let Some(p) = &self.pin {
            Some(format!("{}\n\n{}{}", v.status.as_deref().unwrap_or(""), p, "_ ".repeat(6 - p.len())))
        } else if v.status.is_some() {
            v.status.clone()
        } else if self.help {
            Some(format!("{HELP}\n\n{}", v.stats.replace("  ", "\n")))
        } else {
            self.note.as_ref().map(|(t, _)| t.clone())
        };
        if overlay != self.overlay {
            self.overlay = overlay;
            self.redraw = true;
        }
        if let Some(s) = v.shape.take() {
            self.shape = Some(s);
            self.set_shape();
        }
        if let Some(t) = v.clipboard.take() {
            self.to_copy = Some(t);
        }
        if std::mem::take(&mut v.pointer_new) {
            let (on, x, y) = v.pointer;
            let moved_here = self.enter.is_some() && self.local_move.elapsed() < Duration::from_millis(400);
            self.place_ghost(on && !moved_here && v.status.is_none(), x, y, (v.frame.w, v.frame.h));
        }
        if self.configured && (self.redraw || !self.damage.is_empty()) {
            self.present(&v.frame)?;
        }
        // Acknowledged once handed to the compositor: a slow display slows the PC, not the picture.
        if self.damage.is_empty() || !self.configured {
            if let Some(id) = v.ack.take() {
                client.send(to_host::ACK, &id.to_le_bytes());
            }
        }
        drop(v);
        if self.focus {
            if let Some(t) = self.to_copy.take() {
                self.offer_text(t);
            }
        }
        Ok(())
    }

    /// Where the picture goes: pixel for pixel when it matches the panel, else as large as fits.
    fn fit(&mut self, w: usize, h: usize) {
        let (aw, ah) = self.asked;
        let k = self.scale as f64 / 120.0;
        self.shown = if aw <= 0 || ah <= 0 {
            ((w as f64 / k).round() as i32, (h as f64 / k).round() as i32)
        } else if (aw as f64 * k - w as f64).abs() < 1.5 && (ah as f64 * k - h as f64).abs() < 1.5 {
            (aw, ah)
        } else {
            let f = (aw as f64 / w as f64).min(ah as f64 / h as f64);
            (((w as f64 * f).round() as i32).clamp(1, aw), ((h as f64 * f).round() as i32).clamp(1, ah))
        };
    }

    fn present(&mut self, f: &Frame) -> Result<()> {
        if self.picture.as_ref().is_none_or(|p| (p.w, p.h) != (f.w, f.h)) {
            self.generation += 1;
            self.picture = None;
            self.picture = Some(self.make_buffers(f.w, f.h)?);
            self.redraw = true;
        }
        self.fit(f.w, f.h);
        let whole = Rect { x: 0, y: 0, w: f.w, h: f.h };
        if self.redraw {
            self.damage = vec![whole];
        }
        let damage = merge(&std::mem::take(&mut self.damage));
        let p = self.picture.as_mut().unwrap();
        for b in &mut p.bufs {
            b.stale.extend_from_slice(&damage);
            if b.stale.len() > 400 {
                b.stale = vec![whole];
            }
        }
        let Some(i) = p.bufs.iter().position(|b| !b.busy) else {
            // All three are with the compositor; a release event brings us back here.
            self.damage = damage;
            for b in &mut p.bufs {
                b.stale = merge(&b.stale);
            }
            return Ok(());
        };
        let stale = std::mem::take(&mut p.bufs[i].stale);
        let px = p.pixels(i);
        for r in merge(&stale) {
            for y in r.y..r.y + r.h {
                let a = y * f.w + r.x;
                px[a..a + r.w].copy_from_slice(&f.px[a..a + r.w]);
            }
        }
        let mut shown = damage;
        if let Some(t) = &self.overlay {
            let over_picture = self.pin.is_none() && (self.help || self.note.is_some());
            if !over_picture {
                px.iter_mut().zip(&f.px).for_each(|(o, p)| *o = p >> 2 & 0x3f3f3f);
            }
            draw_text(px, f.w, f.h, t);
            p.bufs[i].stale = vec![whole];
            shown = vec![whole];
        }
        p.bufs[i].busy = true;
        self.surface.attach(Some(&p.bufs[i].wl), 0, 0);
        for r in &shown {
            self.surface.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
        self.viewport.set_destination(self.shown.0, self.shown.1);
        self.surface.commit();
        self.redraw = false;
        Ok(())
    }

    fn map(&self, bytes: usize) -> Result<(OwnedFd, *mut u32)> {
        let fd = rustix::fs::memfd_create("sidescreen", rustix::fs::MemfdFlags::CLOEXEC)?;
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
                stale: vec![],
            })
            .collect();
        pool.destroy();
        Ok(Shm { generation: self.generation, w, h, map, bufs })
    }

    // ------------------------------------------------------------ pointer

    /// Laptop units per PC pixel.
    fn ratio(&self) -> f64 {
        self.picture.as_ref().map_or(1.0, |p| self.shown.0 as f64 / p.w as f64)
    }

    fn set_shape(&mut self) {
        let Some((w, h, hx, hy, px)) = &self.shape else { return };
        let (w, h, k) = (*w, *h, self.ratio());
        let hot = ((*hx as f64 * k).round() as i32, (*hy as f64 * k).round() as i32);
        let size = (((w as f64 * k).round() as i32).max(1), ((h as f64 * k).round() as i32).max(1));
        let bytes = w * h * 4;
        let Ok((fd, map)) = self.map(bytes) else { return };
        for (i, &p) in px.iter().enumerate() {
            let a = p >> 24;
            let c = |s: u32| ((p >> s & 255) * a + 127) / 255 << s;
            unsafe { *map.add(i) = a << 24 | c(16) | c(8) | c(0) };
        }
        let _ = unsafe { munmap(map.cast(), bytes) };
        let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &self.qh, ());
        for (s, v) in [(&self.cursor, &self.cursor_view), (&self.ghost, &self.ghost_view)] {
            if s == &self.ghost && !self.ghost_on {
                continue;
            }
            let b = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888, &self.qh, Role::Cursor);
            s.attach(Some(&b), 0, 0);
            s.damage_buffer(0, 0, w as i32, h as i32);
            v.set_destination(size.0, size.1);
            s.commit();
        }
        pool.destroy();
        if let (Some(serial), Some(p), false) = (self.enter, &self.pointer, self.ghost_on) {
            p.set_cursor(serial, Some(&self.cursor), hot.0, hot.1);
        }
    }

    /// Shows the PC's pointer as part of the picture, or hands over to the laptop's own.
    fn place_ghost(&mut self, on: bool, x: i32, y: i32, frame: (usize, usize)) {
        let was = std::mem::replace(&mut self.ghost_on, on);
        if on {
            let k = self.shown.0 as f64 / frame.0 as f64;
            self.ghost_place.set_position((x as f64 * k).round() as i32, (y as f64 * k).round() as i32);
            if !was {
                self.set_shape();
                if let (Some(s), Some(p)) = (self.enter, &self.pointer) {
                    p.set_cursor(s, None, 0, 0);
                }
            }
            // The position takes effect with the picture's next commit.
            self.surface.commit();
        } else if was {
            self.ghost.attach(None, 0, 0);
            self.ghost.commit();
            self.surface.commit();
            self.set_shape();
        }
    }

    fn moved(&mut self, x: f64, y: f64) {
        let Some((w, h)) = self.picture.as_ref().map(|p| (p.w, p.h)) else { return };
        let f = |v: f64, n: usize, s: i32| (v * n as f64 / s.max(1) as f64).clamp(0.0, n as f64 - 1.0) as u16;
        self.at = Some((f(x, w, self.shown.0), f(y, h, self.shown.1)));
        self.local_move = Instant::now();
        if self.ghost_on {
            self.place_ghost(false, 0, 0, (w, h));
        }
    }

    fn pointer_frame(&mut self) {
        if let Some((x, y)) = self.at.take() {
            self.client.send(to_host::MOVE, &[x.to_le_bytes(), y.to_le_bytes()].concat());
        }
        // Wheels report notches; touchpads report distance, about 15 units a notch.
        let exact = std::mem::take(&mut self.wheel120);
        if exact != (0, 0) {
            self.wheel = (exact.0 as f64, exact.1 as f64);
        }
        let (x, y) = (self.wheel.0.trunc() as i16, self.wheel.1.trunc() as i16);
        if (x, y) != (0, 0) {
            self.wheel = (self.wheel.0.fract(), self.wheel.1.fract());
            self.client.send(to_host::WHEEL, &[x.to_le_bytes(), (-y).to_le_bytes()].concat());
        }
    }

    // ------------------------------------------------------------ keyboard

    fn grab_shortcuts(&mut self, on: bool) {
        if let Some(i) = self.inhibitor.take() {
            i.destroy();
        }
        if on {
            self.inhibitor = self.inhibit.as_ref().map(|m| m.inhibit_shortcuts(&self.surface, &self.seat, &self.qh, ()));
        }
    }

    fn key(&mut self, k: u32, down: bool) {
        // Left and right Ctrl, Alt, Shift.
        let m = [29, 97, 56, 100, 42, 54].iter().position(|&c| c == k);
        if let Some(i) = m {
            self.mods[i] = down;
        }
        let m3 = (self.mods[0] || self.mods[1]) && (self.mods[2] || self.mods[3]) && (self.mods[4] || self.mods[5]);
        if down && m3 && matches!(k, 59..=62 | 87 | 88) {
            self.held = None;
            self.client.send(to_host::RELEASE, &[]);
            match k {
                59 => self.help = !self.help,
                60 => self.client.send(to_host::SCREEN, &[]),
                61 => {
                    let on = !self.client.audio.load(Relaxed);
                    self.client.audio.store(on, Relaxed);
                    self.client.send(to_host::AUDIO, &[on as u8]);
                    self.say(if on { "Sound on" } else { "Sound off" });
                }
                62 => self.closed = true,
                87 => {
                    self.fullscreen = !self.fullscreen;
                    if self.fullscreen { self.toplevel.set_fullscreen(None) } else { self.toplevel.unset_fullscreen() }
                }
                _ => {
                    let on = self.inhibitor.is_none();
                    self.grab_shortcuts(on);
                    self.say(if on { "Alt+Tab and Super go to the PC" } else { "Alt+Tab and Super stay on the laptop" });
                }
            }
            return;
        }
        if let Some(p) = &mut self.pin {
            if down {
                // By position, so digits work without Shift on any layout; then the keypad.
                let digit = match k {
                    2..=10 => Some(k - 1),
                    11 | 82 => Some(0),
                    79..=81 => Some(k - 78),
                    75..=77 => Some(k - 71),
                    71..=73 => Some(k - 64),
                    _ => None,
                };
                if let Some(d) = digit.filter(|_| p.len() < 6) {
                    p.push((b'0' + d as u8) as char);
                } else if k == 14 {
                    p.pop();
                }
                if p.len() == 6 {
                    self.client.enter_pin(std::mem::take(p));
                }
            }
            return;
        }
        if down && matches!(k, 28 | 96) && self.client.paused.swap(false, Relaxed) {
            return;
        }
        self.send_key(k, down);
        if down && m.is_none() && self.repeat.0 > 0 {
            self.held = Some((k, Instant::now() + Duration::from_millis(self.repeat.1.max(1) as u64)));
        } else if !down && self.held.is_some_and(|(h, _)| h == k) {
            self.held = None;
        }
    }

    fn send_key(&self, k: u32, down: bool) {
        if let Ok(k) = u16::try_from(k) {
            self.client.send(to_host::KEY, &[&k.to_le_bytes()[..], &[down as u8]].concat());
        }
    }

    fn repeat_key(&mut self) {
        if let Some((k, at)) = self.held {
            let now = Instant::now();
            if now >= at {
                self.send_key(k, true);
                self.held = Some((k, now + Duration::from_micros(1_000_000 / self.repeat.0.max(1) as u64)));
            }
        }
    }

    // ------------------------------------------------------------ clipboard

    /// Puts text copied on the PC on the laptop's clipboard.
    fn offer_text(&mut self, text: String) {
        let (Some(m), Some(d)) = (&self.data_manager, &self.data_device) else { return };
        *self.last_clip.lock().unwrap() = text.clone();
        let s = m.create_data_source(&self.qh, ());
        for t in TEXT_MIMES {
            s.offer(t.into());
        }
        s.offer(OWN_MIME.into());
        d.set_selection(Some(&s), self.serial);
        self.source = Some((s, text));
    }

    /// Text copied on the laptop goes to the PC.
    fn selection(&mut self, conn: &Connection) {
        let Some((offer, mimes)) = &self.offer else { return };
        if self.to_copy.is_some() || mimes.iter().any(|m| m == OWN_MIME) {
            return;
        }
        let Some(mime) = TEXT_MIMES.iter().find(|t| mimes.iter().any(|m| m == *t)) else { return };
        // Password managers mark what should not leave the machine.
        if mimes.iter().any(|m| m == "x-kde-passwordManagerHint") {
            return;
        }
        let Ok((r, w)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else { return };
        offer.receive(mime.to_string(), w.as_fd());
        let _ = conn.flush();
        drop(w);
        let (client, last) = (self.client.clone(), self.last_clip.clone());
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if File::from(r).take(4 << 20).read_to_end(&mut b).is_ok() && !b.is_empty() {
                let t = String::from_utf8_lossy(&b).into_owned();
                let mut last = last.lock().unwrap();
                if *last != t {
                    client.send(both::CLIPBOARD, t.as_bytes());
                    *last = t;
                }
            }
        });
    }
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
            a.redraw = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for App {
    fn event(a: &mut Self, _: &XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            xdg_toplevel::Event::Configure { width, height, .. } => a.asked = (width, height),
            xdg_toplevel::Event::Close => a.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(a: &mut Self, _: &WpFractionalScaleV1, e: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = e {
            a.scale = scale.max(1);
            a.redraw = true;
        }
    }
}

impl Dispatch<WlBuffer, Role> for App {
    fn event(a: &mut Self, b: &WlBuffer, e: wl_buffer::Event, role: &Role, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            match *role {
                Role::Picture(g, i) => {
                    if let Some(p) = a.picture.as_mut().filter(|p| p.generation == g) {
                        p.bufs[i].busy = false;
                    }
                }
                Role::Cursor => b.destroy(),
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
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

impl Dispatch<WlPointer, ()> for App {
    fn event(a: &mut Self, _: &WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::{Axis, ButtonState, Event};
        match e {
            Event::Enter { serial, surface_x, surface_y, .. } => {
                a.enter = Some(serial);
                a.moved(surface_x, surface_y);
                a.set_shape();
            }
            Event::Leave { .. } => a.enter = None,
            Event::Motion { surface_x, surface_y, .. } => a.moved(surface_x, surface_y),
            Event::Button { serial, button, state, .. } => {
                a.serial = serial;
                a.pointer_frame();
                if let Some(b) = button.checked_sub(0x110).filter(|b| *b < 5) {
                    a.client.send(to_host::BUTTON, &[b as u8, (state == WEnum::Value(ButtonState::Pressed)) as u8]);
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

impl Dispatch<WlKeyboard, ()> for App {
    fn event(a: &mut Self, _: &WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_keyboard::{Event, KeyState};
        match e {
            Event::Enter { serial, .. } => {
                a.serial = serial;
                a.focus = true;
            }
            Event::Leave { .. } => {
                a.focus = false;
                a.held = None;
                a.mods = [false; 6];
                a.client.send(to_host::RELEASE, &[]);
            }
            Event::Key { serial, key, state: WEnum::Value(state), .. } if state != KeyState::Repeated => {
                a.serial = serial;
                a.key(key, state == KeyState::Pressed);
            }
            Event::RepeatInfo { rate, delay } => a.repeat = (rate, delay),
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for App {
    fn event(a: &mut Self, _: &WlDataDevice, e: wl_data_device::Event, _: &(), conn: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_device::Event::DataOffer { id } => {
                if let Some((old, _)) = a.offer.replace((id, vec![])) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Selection { id: Some(_) } => a.selection(conn),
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
            if let Some((_, m)) = a.offer.as_mut().filter(|(cur, _)| cur.id() == o.id()) {
                m.push(mime_type);
            }
        }
    }
}

impl Dispatch<WlDataSource, ()> for App {
    fn event(a: &mut Self, s: &WlDataSource, e: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_source::Event::Send { fd, .. } => {
                if let Some((_, t)) = a.source.as_ref().filter(|(cur, _)| cur.id() == s.id()) {
                    let t = t.clone();
                    std::thread::spawn(move || File::from(fd).write_all(t.as_bytes()));
                }
            }
            wl_data_source::Event::Cancelled => {
                s.destroy();
                if a.source.as_ref().is_some_and(|(cur, _)| cur.id() == s.id()) {
                    a.source = None;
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
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore ZwpKeyboardShortcutsInhibitorV1);
delegate_noop!(App: ignore ZxdgToplevelDecorationV1);
