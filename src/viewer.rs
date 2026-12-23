//! The Linux window: shows the picture and passes on input. Speaks Wayland directly, so the
//! program needs no libraries on the viewer.
//!
//! Layers, bottom to top: background (gets all input), picture, the PC's pointer, then the
//! sheets of the interface.
use crate::client::{Client, notify};
use crate::codec::{Frame, Rect};
use crate::net::{self, both, to_host};
use crate::stream::ALL;
use crate::ui::{self, Action, Area, Hits, Options, Paint, Stage, Strip, area};
use anyhow::{Context, Result};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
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

const NAME: &str = "remote-desktop";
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

/// What a sheet shows; drawn again only when this changes.
#[derive(Clone, PartialEq)]
enum Look {
    Strip(Strip),
    Options(Options),
    Notice(String),
    Stage { stage: Stage, typed: String, tick: u32, over: bool },
}

/// One piece of the interface, from the lowest to the highest.
const STRIP: usize = 0;
const OPTIONS: usize = 1;
const NOTICE: usize = 2;
const STAGE: usize = 3;

struct Sheet {
    layer: Layer,
    /// What is on it now: content, hovered control, place and scale.
    drawn: Option<(Look, Option<Action>, Area, u32)>,
    /// In window coordinates.
    hits: Hits,
}

/// Choices kept between runs.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Prefs {
    full: bool,
    fit: bool,
    system_keys: bool,
    free_mouse: bool,
    keep_tabs: bool,
    clipboard: bool,
    sound: bool,
    /// Has been told how to get the tabs in full screen.
    told: bool,
}

impl Prefs {
    fn all(&mut self) -> [(&'static str, &mut bool); 8] {
        [("full screen", &mut self.full), ("scale to fit", &mut self.fit), ("system keys", &mut self.system_keys), ("free mouse", &mut self.free_mouse), ("keep tabs", &mut self.keep_tabs), ("clipboard", &mut self.clipboard), ("sound", &mut self.sound), ("told", &mut self.told)]
    }
    fn parse(text: &str) -> Self {
        let mut p = Prefs { full: false, fit: true, system_keys: true, free_mouse: false, keep_tabs: false, clipboard: true, sound: false, told: false };
        for (k, v) in p.all() {
            match text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(": ")) {
                Some("on") => *v = true,
                Some("off") => *v = false,
                _ => {}
            }
        }
        p
    }
    fn text(mut self) -> String {
        self.all().map(|(k, v)| format!("{k}: {}\n", if *v { "on" } else { "off" })).concat()
    }
}

fn prefs_file() -> PathBuf {
    net::data_dir().join("viewer.txt")
}

/// What the interface says about the session.
#[derive(Default)]
struct Info {
    host: String,
    screens: Vec<(String, String)>,
    screen: u8,
    seen: bool,
    facts: Vec<(&'static str, String)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Cursor {
    Unset,
    Hidden,
    Arrow,
    Remote,
}

type Offer = (WlDataOffer, Vec<String>);

struct App {
    client: Arc<Client>,
    qh: QueueHandle<App>,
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
    /// The free mouse: movements go to the PC and this desktop's pointer stays put, hidden.
    lock: Option<(ZwpLockedPointerV1, ZwpRelativePointerV1)>,
    /// The desktop has confirmed it. Until then, and whenever it takes it back, positions count.
    locked: bool,
    /// The hints about it were shown; once is enough, nothing should keep covering the picture.
    hinted: (bool, bool),
    /// When it was asked for, until the desktop has answered or the user was told that it did not.
    lock_asked: Option<Instant>,
    /// Ctrl+Alt gave the mouse back; a click on the picture hands it over again.
    mouse_here: bool,
    /// Ctrl+Alt is down and nothing else was pressed since.
    armed: bool,
    /// Movement not sent yet, in PC pixels.
    nudge: (f64, f64),
    /// Where a picture larger than the window is looked at, 0 to 1.
    look_at: (f64, f64),
    keyboard: Option<WlKeyboard>,
    data_manager: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,

    picture: Option<Shm>,
    picture_layer: Layer,
    generation: u32,
    /// Changed areas not yet handed to the compositor.
    damage: Vec<Rect>,
    redraw: bool,

    configured: bool,
    /// Window size, scale or picture size changed.
    relayout: bool,
    closed: bool,
    fullscreen: bool,
    maximized: bool,
    asked: (i32, i32),
    window: (i32, i32),
    /// Pixels per logical unit, in 1/120.
    scale: u32,
    /// Where the picture is in the window, in logical units.
    shown: (i32, i32, i32, i32),
    /// The part of the picture that is visible, in its own pixels.
    crop: (usize, usize, usize, usize),
    /// The crop moved, so the picture must be placed again.
    moved_crop: bool,

    sheets: [Sheet; 4],
    info: Info,
    prefs: Prefs,
    options_open: bool,
    scroll: f32,
    options_height: f32,
    stage: Stage,
    stage_since: Instant,
    typed: String,
    /// The tabs are out over a full-screen picture.
    controls: bool,
    controls_until: Instant,
    /// Since when the pointer rests at the top edge, or is away from the tabs.
    edge_since: Option<Instant>,
    away_since: Option<Instant>,
    last_press: Option<Instant>,
    note: Option<(String, Instant)>,

    cursor: WlSurface,
    cursor_view: WpViewport,
    cursor_now: Cursor,
    /// The PC's pointer, drawn when its own mouse is moving on this screen.
    ghost: Layer,
    ghost_on: bool,
    shape: Option<(usize, usize, i32, i32, Vec<u32>)>,
    enter: Option<u32>,
    mouse: (f64, f64),
    local_move: Instant,
    at: Option<(u16, u16)>,
    /// Buttons held down on the PC.
    pressed: u8,
    pressed_here: Option<Action>,
    wheel: (f64, f64),
    wheel120: (i32, i32),

    focus: bool,
    mods: [bool; 6],
    repeat: (i32, i32),
    held: Option<(u32, Instant)>,

    serial: u32,
    offers: Vec<Offer>,
    selection: Option<Offer>,
    dropping: Option<Offer>,
    source: Option<(WlDataSource, String)>,
    to_copy: Option<String>,
    last_clip: Arc<std::sync::Mutex<String>>,
}

/// Opens the PC `target`, or the one used last. `address` skips the search.
pub fn run(target: Option<net::Id>, address: Option<String>) -> Result<()> {
    std::fs::create_dir_all(net::data_dir())?;
    // The web page talks to the agent. It starts with the desktop; this covers the first run.
    if std::net::TcpStream::connect(("127.0.0.1", crate::agent::PORT)).is_err() {
        let _ = crate::spawn(&["agent"]);
    }
    // A second click on the same PC must not start a second viewer.
    let id = target.or_else(|| net::peers().first().map(|p| p.id)).unwrap_or_default();
    let name = if address.is_some() { "address".into() } else { net::hex(&id[..4]) };
    let lock = File::create(net::data_dir().join(format!("viewer-{name}.lock")))?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(());
    }
    show(target, address).inspect_err(|e| notify(&format!("Could not open. {e:#}")))
}

fn show(target: Option<net::Id>, address: Option<String>) -> Result<()> {
    let bell = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
    let ring = bell.clone();
    let client = Client::new(target, Box::new(move || {
        let _ = rustix::io::write(&*ring, &1u64.to_ne_bytes());
    }));
    let prefs = Prefs::parse(&std::fs::read_to_string(prefs_file()).unwrap_or_default());
    client.audio.store(prefs.sound, Relaxed);

    let conn = Connection::connect_to_env().context("It needs a Wayland session; choose one on the login screen.")?;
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
    let sheets = [(); 4].map(|_| Sheet { layer: layer(), drawn: None, hits: vec![] });
    nothing.destroy();
    let cursor = compositor.create_surface(&qh, ());

    let now = Instant::now();
    let mut app = App {
        client: client.clone(),
        qh: qh.clone(),
        cursor_view: viewporter.get_viewport(&cursor, &qh, ()),
        data_device: data_manager.as_ref().map(|m| m.get_data_device(&seat, &qh, ())),
        inhibit: globals.bind(&qh, 1..=1, ()).ok(),
        inhibitor: None,
        constraints: globals.bind(&qh, 1..=1, ()).ok(),
        relative: globals.bind(&qh, 1..=1, ()).ok(),
        lock: None,
        locked: false,
        lock_asked: None,
        hinted: (false, false),
        mouse_here: false,
        armed: false,
        nudge: (0.0, 0.0),
        look_at: (0.0, 0.0),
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
        damage: vec![],
        redraw: true,
        configured: false,
        relayout: true,
        closed: false,
        fullscreen: false,
        maximized: false,
        asked: (0, 0),
        window: (1280, 800),
        scale: 120,
        shown: (0, 0, 1, 1),
        crop: (0, 0, 1, 1),
        moved_crop: false,
        sheets,
        info: Info::default(),
        prefs,
        options_open: false,
        scroll: 0.0,
        options_height: 0.0,
        stage: Stage::Finding(false),
        stage_since: now,
        typed: String::new(),
        controls: false,
        controls_until: now,
        edge_since: None,
        away_since: None,
        last_press: None,
        note: None,
        cursor,
        cursor_now: Cursor::Unset,
        ghost,
        ghost_on: false,
        shape: None,
        enter: None,
        mouse: (-1.0, -1.0),
        local_move: now.checked_sub(Duration::from_secs(9)).unwrap_or(now),
        at: None,
        pressed: 0,
        pressed_here: None,
        wheel: (0.0, 0.0),
        wheel120: (0, 0),
        focus: false,
        mods: [false; 6],
        repeat: (25, 500),
        held: None,
        serial: 0,
        offers: vec![],
        selection: None,
        dropping: None,
        source: None,
        to_copy: None,
        last_clip: Arc::default(),
    };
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

/// Digits by position, so they work without Shift on any layout; then the keypad.
fn digit(k: u32) -> Option<char> {
    let d = match k {
        2..=10 => k - 1,
        11 | 82 => 0,
        79..=81 => k - 78,
        75..=77 => k - 71,
        71..=73 => k - 64,
        _ => return None,
    };
    char::from_digit(d, 10)
}

/// Local paths in a dropped `text/uri-list`.
fn dropped_paths(list: &str) -> Vec<PathBuf> {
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

impl App {
    fn live(&self) -> bool {
        self.stage == Stage::Live
    }

    fn next_wakeup(&self) -> Duration {
        let now = Instant::now();
        let mut t = Duration::from_millis(match (&self.stage, self.controls || self.edge_since.is_some()) {
            (s, _) if s.moves() => 33,
            (Stage::Pin(..), _) => 100,
            (_, true) => 50,
            _ => 500,
        });
        if let Some((_, at)) = self.held {
            t = t.min(at.saturating_duration_since(now));
        }
        if let Some((_, until)) = &self.note {
            t = t.min(until.saturating_duration_since(now));
        }
        t
    }

    fn say(&mut self, text: impl Into<String>, secs: u64) {
        self.note = Some((text.into(), Instant::now() + Duration::from_secs(secs)));
    }

    /// Brings window, pointer and clipboard in line with what arrived from the PC.
    fn update(&mut self) -> Result<()> {
        let client = self.client.clone();
        let mut v = client.view.lock().unwrap();
        self.damage.append(&mut v.damage);
        if v.stage != self.stage {
            self.enter_stage(v.stage.clone());
        }
        if let Some(t) = v.note.take() {
            self.say(t, 4);
        }
        if self.note.as_ref().is_some_and(|(_, t)| *t <= Instant::now()) {
            self.note = None;
        }
        self.update_controls();
        self.update_lock();
        self.send_nudge();
        let s = v.stats;
        self.info = Info {
            host: v.host.clone(),
            screens: v.screens.clone(),
            screen: v.screen,
            seen: v.seen,
            facts: vec![
                ("Shown within", format!("{:.1} ms", s.delay_ms)),
                ("Slowest", format!("{:.0} ms", s.worst_ms)),
                ("Pictures", format!("{:.0} per second", s.fps)),
                ("Data", format!("{:.1} MB/s", s.mb_s)),
                ("Quality", if s.motion > 0.0 { "lighter while moving" } else { "pixel-exact" }.into()),
            ],
        };
        if let Some(s) = v.shape.take() {
            self.shape = Some(s);
            self.shape_changed();
        }
        if let Some(t) = v.clipboard.take().filter(|_| self.prefs.clipboard) {
            self.to_copy = Some(t);
        }
        if self.configured {
            if v.seen && self.picture.as_ref().is_none_or(|p| (p.w, p.h) != (v.frame.w, v.frame.h)) {
                self.generation += 1;
                self.picture = None;
                self.picture = Some(self.make_buffers(v.frame.w, v.frame.h)?);
                self.relayout = true;
            }
            if std::mem::take(&mut self.relayout) {
                self.layout()?;
            }
            if v.seen && (self.redraw || self.moved_crop || !self.damage.is_empty()) {
                self.present(&v.frame);
            }
        }
        if std::mem::take(&mut v.pointer_new) {
            let (on, x, y) = v.pointer;
            if on && self.locked {
                self.follow(x as f64 / v.frame.w as f64, y as f64 / v.frame.h as f64);
            }
            let moved_here = !self.locked && self.enter.is_some() && self.local_move.elapsed() < Duration::from_millis(400);
            self.place_ghost(on && !moved_here && self.live(), x, y);
        }
        // Acknowledged once handed to the compositor: a slow display slows the PC, not the picture.
        if self.damage.is_empty() || !self.configured {
            if let Some(id) = v.ack.take() {
                client.send(to_host::ACK, &id.to_le_bytes());
            }
        }
        drop(v);
        if self.configured {
            for i in 0..self.sheets.len() {
                self.draw_sheet(i)?;
            }
        }
        self.set_cursor();
        if self.focus {
            if let Some(t) = self.to_copy.take() {
                self.offer_text(t);
            }
        }
        Ok(())
    }

    fn enter_stage(&mut self, s: Stage) {
        // The address stays while the search goes on; a PIN never outlives its request.
        if !(matches!(self.stage, Stage::Finding(_) | Stage::Connecting(..)) && matches!(s, Stage::Finding(_) | Stage::Connecting(..))) {
            self.typed.clear();
        }
        self.stage = s;
        self.stage_since = Instant::now();
        self.held = None;
        self.pressed = 0;
        self.pressed_here = None;
        self.controls = false;
        self.ghost_off();
        self.relayout = true;
        self.grab_shortcuts();
        self.tell_about_tabs();
    }

    /// Once ever: nothing should lie over the picture in full screen.
    fn tell_about_tabs(&mut self) {
        if self.live() && self.fullscreen && !self.prefs.keep_tabs && !self.prefs.told {
            self.prefs.told = true;
            self.save_prefs();
            self.say("Rest the pointer at the top edge to get the tabs back", 5);
        }
    }

    /// In full screen the tabs come when the pointer rests at the top edge, so that passing by on
    /// the way to a browser tab of the PC does not bring them up.
    fn update_controls(&mut self) {
        let now = Instant::now();
        let y = self.mouse.1;
        let hidden = self.fullscreen && self.live() && !self.controls;
        let rests = hidden && self.enter.is_some() && !self.locked && self.pressed == 0 && y < 2.0 && !self.prefs.keep_tabs;
        self.edge_since = rests.then(|| self.edge_since.unwrap_or(now));
        if self.edge_since.is_some_and(|t| now - t > Duration::from_millis(350)) {
            (self.controls, self.edge_since, self.away_since) = (true, None, None);
        }
        if self.controls {
            let near = self.options_open || self.enter.is_some() && y < ui::STRIP_HEIGHT as f64 + 32.0;
            self.away_since = (!near).then(|| self.away_since.unwrap_or(now));
            if now > self.controls_until && self.away_since.is_some_and(|t| now - t > Duration::from_millis(600)) {
                self.controls = false;
            }
        }
    }

    // ------------------------------------------------------------ drawing

    /// Sizes the window and puts the picture in it: pixel for pixel when it matches the panel,
    /// else as large as fits.
    fn layout(&mut self) -> Result<()> {
        if self.asked.0 > 0 && self.asked.1 > 0 {
            self.window = self.asked;
        }
        let (ww, wh) = self.window;
        self.attach_once(&self.surface, &self.viewport, 1, 1, &[0xff00_0000 | ui::INK], (ww, wh))?;
        self.xdg.set_window_geometry(0, 0, ww, wh);
        self.place_picture();
        self.redraw = true;
        self.shape_changed();
        self.surface.commit();
        Ok(())
    }

    /// Height of the strip where it has a place of its own, so that it covers nothing.
    fn top(&self) -> i32 {
        if !self.fullscreen || self.prefs.keep_tabs && self.live() { ui::STRIP_HEIGHT as i32 } else { 0 }
    }

    fn place_picture(&mut self) {
        let Some((w, h)) = self.picture.as_ref().map(|p| (p.w, p.h)) else { return };
        let (top, k) = (self.top(), self.scale as f64 / 120.0);
        let (aw, ah) = (self.window.0, (self.window.1 - top).max(1));
        let before = self.crop;
        if self.prefs.fit {
            self.crop = (0, 0, w, h);
            self.shown = if (aw as f64 * k - w as f64).abs() < 1.5 && (ah as f64 * k - h as f64).abs() < 1.5 {
                (0, top, aw, ah)
            } else {
                let f = (aw as f64 / w as f64).min(ah as f64 / h as f64);
                let (sw, sh) = (((w as f64 * f).round() as i32).clamp(1, aw), ((h as f64 * f).round() as i32).clamp(1, ah));
                ((aw - sw) / 2, top + (ah - sh) / 2, sw, sh)
            };
        } else {
            // One pixel of the PC on one pixel here. What does not fit follows the pointer.
            let axis = |room: i32, n: usize, t: f64| -> (usize, usize, i32, i32) {
                let see = ((room as f64 * k).round() as usize).min(n);
                let size = ((see as f64 / k).round() as i32).clamp(1, room);
                (((n - see) as f64 * t.clamp(0.0, 1.0)).round() as usize, see, (room - size) / 2, size)
            };
            let (cx, cw, x, sw) = axis(aw, w, self.look_at.0);
            let (cy, ch, y, sh) = axis(ah, h, self.look_at.1);
            self.crop = (cx, cy, cw, ch);
            self.shown = (x, top + y, sw, sh);
        }
        self.picture_layer.place.set_position(self.shown.0, self.shown.1);
        self.moved_crop |= self.crop != before;
    }

    fn present(&mut self, f: &Frame) {
        let whole = Rect { x: 0, y: 0, w: f.w, h: f.h };
        if self.redraw {
            self.damage = vec![whole];
        }
        let (cx, cy, cw, ch) = self.crop;
        let (view, size) = (&self.picture_layer.view, (self.shown.2, self.shown.3));
        view.set_source(cx as f64, cy as f64, cw as f64, ch as f64);
        view.set_destination(size.0, size.1);
        self.moved_crop = false;
        let damage = merge(&std::mem::take(&mut self.damage));
        if damage.is_empty() {
            return self.picture_layer.surface.commit();
        }
        let Some(p) = self.picture.as_mut() else { return };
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
            return;
        };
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
        for r in &damage {
            s.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
        s.commit();
        self.redraw = false;
    }

    /// What sheet `i` should show now, and where.
    fn wanted(&self, i: usize) -> Option<(Look, Area)> {
        let (w, h) = (self.window.0 as f32, self.window.1 as f32);
        let live = self.live();
        let strip = !self.fullscreen || live && (self.prefs.keep_tabs || self.controls);
        let below = if strip { ui::STRIP_HEIGHT } else { 0.0 };
        match i {
            STRIP if strip => {
                let screens = if live { self.info.screens.clone() } else { vec![] };
                let host = if self.info.host.is_empty() { NAME.into() } else { self.info.host.clone() };
                let s = Strip { host, screens, screen: self.info.screen, full: self.fullscreen, maximized: self.maximized, options: live.then_some(self.options_open) };
                Some((Look::Strip(s), area(0.0, 0.0, w, ui::STRIP_HEIGHT)))
            }
            OPTIONS if live && self.options_open => {
                let p = self.prefs;
                let o = Options {
                    host: self.info.host.clone(),
                    full: self.fullscreen,
                    fit: p.fit,
                    system_keys: p.system_keys,
                    free_mouse: p.free_mouse,
                    keep_tabs: p.keep_tabs,
                    clipboard: p.clipboard,
                    sound: p.sound,
                    facts: self.info.facts.clone(),
                    scroll: self.scroll,
                };
                Some((Look::Options(o), area(w - ui::OPTIONS_WIDTH, below, ui::OPTIONS_WIDTH, h - below)))
            }
            NOTICE => {
                let (n, _) = self.note.as_ref()?;
                let nw = ui::notice_width(&Paint::new(1.0, 1.0, self.scale as f32 / 120.0), n, w - 24.0).ceil().min(w);
                Some((Look::Notice(n.clone()), area(((w - nw) / 2.0).round(), below, nw, ui::NOTICE_HEIGHT)))
            }
            STAGE if !live => {
                let rate = if matches!(self.stage, Stage::Pin(..)) { 10.0 } else { 30.0 };
                let still = !self.stage.moves() && !matches!(self.stage, Stage::Pin(..));
                let tick = if still { 0 } else { (self.stage_since.elapsed().as_secs_f32() * rate) as u32 };
                Some((Look::Stage { stage: self.stage.clone(), typed: self.typed.clone(), tick, over: self.info.seen }, area(0.0, below, w, h - below)))
            }
            _ => None,
        }
    }

    /// The control under the pointer and its sheet.
    fn under_pointer(&self) -> Option<(usize, Action)> {
        let (x, y) = (self.mouse.0 as f32, self.mouse.1 as f32);
        let i = self.sheet_at(x, y)?;
        ui::hit(&self.sheets[i].hits, x, y).map(|a| (i, a))
    }

    fn sheet_at(&self, x: f32, y: f32) -> Option<usize> {
        // Notices are only for reading.
        (0..self.sheets.len()).rev().filter(|&i| i != NOTICE).find(|&i| self.sheets[i].drawn.as_ref().is_some_and(|(.., a, _)| a.has(x, y)))
    }

    fn draw_sheet(&mut self, i: usize) -> Result<()> {
        let Some((look, place)) = self.wanted(i) else {
            if self.sheets[i].drawn.take().is_some() {
                self.sheets[i].hits.clear();
                self.clear(&self.sheets[i].layer);
            }
            return Ok(());
        };
        let hover = self.under_pointer().filter(|(s, _)| *s == i && self.enter.is_some() && self.pressed == 0).map(|(_, a)| a);
        let want = Some((look, hover, place, self.scale));
        if self.sheets[i].drawn == want {
            return Ok(());
        }
        let Some((look, ..)) = &want else { return Ok(()) };
        // The label of a tab hangs below the strip, over the picture.
        let extra = if matches!(look, Look::Strip(_)) && matches!(hover, Some(Action::Screen(_))) { ui::STRIP_LABEL } else { 0.0 };
        let mut p = Paint::new(place.w, place.h + extra, self.scale as f32 / 120.0);
        let mut hits = match look {
            Look::Strip(s) => ui::strip(&mut p, s, hover),
            Look::Options(o) => {
                let (hits, tall) = ui::options(&mut p, o, hover);
                self.options_height = tall;
                hits
            }
            Look::Notice(n) => {
                ui::notice(&mut p, n);
                vec![]
            }
            Look::Stage { stage, typed, over, .. } => ui::stage(&mut p, stage, typed, self.stage_since.elapsed().as_secs_f32(), *over, hover),
        };
        for (a, _) in &mut hits {
            (a.x, a.y) = (a.x + place.x, a.y + place.y);
        }
        let l = &self.sheets[i].layer;
        let moved = self.sheets[i].drawn.as_ref().is_none_or(|(.., a, _)| (a.x, a.y) != (place.x, place.y));
        if moved {
            l.place.set_position(place.x as i32, place.y as i32);
        }
        self.attach_once(&l.surface, &l.view, p.w, p.h, &p.px, (place.w as i32, (place.h + extra) as i32))?;
        l.surface.commit();
        if moved {
            // Places take effect with the window's own commit.
            self.surface.commit();
        }
        (self.sheets[i].drawn, self.sheets[i].hits) = (want, hits);
        Ok(())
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

    // ------------------------------------------------------------ pointer

    /// Viewer units per PC pixel.
    fn ratio(&self) -> f64 {
        self.shown.2 as f64 / self.crop.2.max(1) as f64
    }

    /// Draws the PC's pointer image on a surface; returns its hot spot.
    fn draw_shape(&self, s: &WlSurface, v: &WpViewport) -> Option<(i32, i32)> {
        let (w, h, hx, hy, px) = self.shape.as_ref()?;
        let k = self.ratio();
        let size = (((*w as f64 * k).round() as i32).max(1), ((*h as f64 * k).round() as i32).max(1));
        let premultiplied: Vec<u32> = px
            .iter()
            .map(|&p| {
                let a = p >> 24;
                let c = |s: u32| ((p >> s & 255) * a + 127) / 255 << s;
                a << 24 | c(16) | c(8) | c(0)
            })
            .collect();
        self.attach_once(s, v, *w, *h, &premultiplied, size).ok()?;
        s.commit();
        Some(((*hx as f64 * k).round() as i32, (*hy as f64 * k).round() as i32))
    }

    fn shape_changed(&mut self) {
        if self.ghost_on {
            self.draw_shape(&self.ghost.surface, &self.ghost.view);
        }
        if self.cursor_now == Cursor::Remote {
            self.cursor_now = Cursor::Unset;
        }
    }

    /// Whether the pointer is on the interface rather than on the picture.
    fn over_interface(&self) -> bool {
        !self.live() || !self.locked && self.pressed == 0 && self.sheet_at(self.mouse.0 as f32, self.mouse.1 as f32).is_some()
    }

    fn set_cursor(&mut self) {
        let (Some(serial), Some(p)) = (self.enter, self.pointer.clone()) else { return };
        let want = match () {
            _ if self.over_interface() || self.shape.is_none() || self.edge().is_some() => Cursor::Arrow,
            _ if self.ghost_on || self.locked => Cursor::Hidden,
            _ => Cursor::Remote,
        };
        if want == self.cursor_now {
            return;
        }
        let hot = match want {
            Cursor::Remote => self.draw_shape(&self.cursor, &self.cursor_view),
            Cursor::Arrow => {
                let mut a = Paint::new(16.0, 24.0, self.scale as f32 / 120.0);
                ui::arrow(&mut a);
                let r = self.attach_once(&self.cursor, &self.cursor_view, a.w, a.h, &a.px, (16, 24));
                self.cursor.commit();
                r.ok().map(|_| (1, 1))
            }
            _ => None,
        };
        match hot {
            Some((x, y)) => p.set_cursor(serial, Some(&self.cursor), x, y),
            None => p.set_cursor(serial, None, 0, 0),
        }
        self.cursor_now = want;
    }

    /// Shows the PC's pointer as part of the picture, or hands over to the viewer's own.
    fn place_ghost(&mut self, on: bool, x: i32, y: i32) {
        if !on {
            return self.ghost_off();
        }
        let k = self.ratio();
        // The position is where the image starts, not its hot spot.
        let (gx, gy) = (((x - self.crop.0 as i32) as f64 * k).round() as i32, ((y - self.crop.1 as i32) as f64 * k).round() as i32);
        if gx < 0 || gy < 0 || gx >= self.shown.2 || gy >= self.shown.3 {
            return self.ghost_off();
        }
        self.ghost.place.set_position(self.shown.0 + gx, self.shown.1 + gy);
        if !std::mem::replace(&mut self.ghost_on, true) {
            self.draw_shape(&self.ghost.surface, &self.ghost.view);
        }
        // The position takes effect with the window's next commit.
        self.surface.commit();
    }

    fn ghost_off(&mut self) {
        if std::mem::replace(&mut self.ghost_on, false) {
            self.clear(&self.ghost);
        }
    }

    /// Keeps the part around the pointer in view when the picture is larger than the window.
    fn follow(&mut self, x: f64, y: f64) {
        self.look_at = (x, y);
        if !self.prefs.fit {
            self.place_picture();
            if self.moved_crop {
                self.surface.commit();
            }
        }
    }

    /// Hands the mouse to the PC or takes it back, as the option and the situation ask.
    fn update_lock(&mut self) {
        let want = self.prefs.free_mouse && self.live() && !self.mouse_here && !self.options_open && self.focus && self.enter.is_some() && (self.lock.is_some() || !self.over_interface() && self.edge().is_none());
        if want && self.lock.is_none() {
            let (Some(c), Some(r), Some(p)) = (&self.constraints, &self.relative, &self.pointer) else {
                self.prefs.free_mouse = false;
                return self.say("This desktop does not support the free mouse", 4);
            };
            self.lock = Some((c.lock_pointer(&self.surface, p, None, Lifetime::Persistent, &self.qh, ()), r.get_relative_pointer(p, &self.qh, ())));
            self.lock_asked = Some(Instant::now());
            self.surface.commit();
        } else if want && self.lock_asked.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
            self.lock_asked = None;
            self.say("This desktop does not let the mouse go free", 4);
        } else if !want {
            if let Some((lock, relative)) = self.lock.take() {
                lock.destroy();
                relative.destroy();
                (self.locked, self.lock_asked) = (false, None);
                self.nudge = (0.0, 0.0);
                self.surface.commit();
            }
        }
    }

    fn send_nudge(&mut self) {
        let (x, y) = (self.nudge.0.trunc().clamp(-30000.0, 30000.0), self.nudge.1.trunc().clamp(-30000.0, 30000.0));
        if (x, y) != (0.0, 0.0) {
            self.nudge = (self.nudge.0 - x, self.nudge.1 - y);
            self.client.send(to_host::NUDGE, &[(x as i16).to_le_bytes(), (y as i16).to_le_bytes()].concat());
        }
    }

    fn moved(&mut self, x: f64, y: f64) {
        if self.locked {
            return;
        }
        self.mouse = (x, y);
        if self.over_interface() {
            return;
        }
        if self.picture.is_none() {
            return;
        }
        let top = self.top() as f64;
        self.follow(x / self.window.0 as f64, (y - top) / (self.window.1 as f64 - top).max(1.0));
        let ((left, top, sw, sh), (cx, cy, cw, ch)) = (self.shown, self.crop);
        let f = |v: f64, first: usize, n: usize, s: i32| (first as f64 + (v * n as f64 / s.max(1) as f64).clamp(0.0, n as f64 - 1.0)) as u16;
        self.at = Some((f(x - left as f64, cx, cw, sw), f(y - top as f64, cy, ch, sh)));
        self.local_move = Instant::now();
        self.ghost_off();
    }

    fn pointer_frame(&mut self) {
        self.send_nudge();
        if let Some((x, y)) = self.at.take() {
            self.client.send(to_host::MOVE, &[x.to_le_bytes(), y.to_le_bytes()].concat());
        }
        // Wheels report notches; touchpads report distance, about 15 units a notch.
        let exact = std::mem::take(&mut self.wheel120);
        if exact != (0, 0) {
            self.wheel = (exact.0 as f64, exact.1 as f64);
        }
        if self.over_interface() {
            if self.sheet_at(self.mouse.0 as f32, self.mouse.1 as f32) == Some(OPTIONS) {
                let most = (self.options_height - self.window.1 as f32 + if self.top() > 0 || self.controls { ui::STRIP_HEIGHT } else { 0.0 }).max(0.0);
                self.scroll = (self.scroll + self.wheel.1 as f32 * 0.5).clamp(0.0, most).round();
            }
            self.wheel = (0.0, 0.0);
        }
        let (x, y) = (self.wheel.0.trunc() as i16, self.wheel.1.trunc() as i16);
        if (x, y) != (0, 0) {
            self.wheel = (self.wheel.0.fract(), self.wheel.1.fract());
            self.client.send(to_host::WHEEL, &[x.to_le_bytes(), y.saturating_neg().to_le_bytes()].concat());
        }
    }

    /// The window edge under the pointer, on desktops that leave resizing to the program.
    fn edge(&self) -> Option<ResizeEdge> {
        if self.fullscreen || self.maximized || self.pressed > 0 {
            return None;
        }
        let ((x, y), (w, h)) = (self.mouse, self.window);
        let (l, r, t, b) = (x < 6.0, x > w as f64 - 6.0, y < 4.0, y > h as f64 - 6.0);
        Some(match (l, r, t, b) {
            (true, _, true, _) => ResizeEdge::TopLeft,
            (_, true, true, _) => ResizeEdge::TopRight,
            (true, _, _, true) => ResizeEdge::BottomLeft,
            (_, true, _, true) => ResizeEdge::BottomRight,
            (true, ..) => ResizeEdge::Left,
            (_, true, ..) => ResizeEdge::Right,
            (_, _, true, _) => ResizeEdge::Top,
            (_, _, _, true) => ResizeEdge::Bottom,
            _ => return None,
        })
    }

    fn button(&mut self, serial: u32, b: u8, down: bool) {
        self.serial = serial;
        self.armed = false;
        self.pointer_frame();
        if down && b == 0 {
            if let Some(e) = self.edge() {
                self.toplevel.resize(&self.seat, serial, e);
                return;
            }
        }
        // A button that went down on the picture also comes up there.
        if self.over_interface() || !down && self.pressed == 0 {
            if b != 0 {
                return;
            }
            let on = self.under_pointer().map(|(_, a)| a);
            if down {
                self.pressed_here = on;
                let sheet = self.sheet_at(self.mouse.0 as f32, self.mouse.1 as f32);
                if on.is_none() && !self.fullscreen && matches!(sheet, Some(STRIP | STAGE)) {
                    // The strip is the title bar: drag to move, twice to maximize.
                    if self.last_press.replace(Instant::now()).is_some_and(|t| t.elapsed() < Duration::from_millis(400)) {
                        self.last_press = None;
                        self.act(Action::Maximize);
                    } else {
                        self.toplevel._move(&self.seat, serial);
                    }
                }
            } else if let Some(a) = self.pressed_here.take().filter(|a| on == Some(*a)) {
                self.act(a);
            }
            return;
        }
        if down {
            self.mouse_here = false;
        }
        self.pressed = if down { self.pressed + 1 } else { self.pressed.saturating_sub(1) };
        self.client.send(to_host::BUTTON, &[b, down as u8]);
    }

    fn act(&mut self, a: Action) {
        match a {
            Action::Close => self.closed = true,
            Action::Screen(i) => self.client.choose_screen(i),
            Action::Upload => self.choose_files(),
            Action::Download => {
                self.client.send(to_host::PICK, &[]);
                self.say("Choose the files in the window that opens on the PC", 4);
            }
            Action::Minimize => self.toplevel.set_minimized(),
            Action::Maximize => {
                if self.maximized { self.toplevel.unset_maximized() } else { self.toplevel.set_maximized() }
            }
            Action::Options => {
                self.options_open = !self.options_open;
                self.scroll = 0.0;
            }
            Action::Full => {
                self.prefs.full = !self.fullscreen;
                if self.prefs.full { self.toplevel.set_fullscreen(None) } else { self.toplevel.unset_fullscreen() }
                self.options_open = false;
                self.save_prefs();
            }
            Action::Fit => {
                self.prefs.fit = !self.prefs.fit;
                self.relayout = true;
                self.save_prefs();
            }
            Action::KeepTabs => {
                self.prefs.keep_tabs = !self.prefs.keep_tabs;
                self.relayout = true;
                self.save_prefs();
            }
            Action::Clipboard => {
                self.prefs.clipboard = !self.prefs.clipboard;
                self.to_copy = None;
                self.save_prefs();
            }
            Action::Sound => {
                self.prefs.sound = !self.prefs.sound;
                self.client.audio.store(self.prefs.sound, Relaxed);
                self.client.send(to_host::AUDIO, &[self.prefs.sound as u8]);
                self.say(if self.prefs.sound { "Sound plays here" } else { "Sound is off here" }, 2);
                self.save_prefs();
            }
            Action::SystemKeys => {
                self.prefs.system_keys = !self.prefs.system_keys;
                self.grab_shortcuts();
                self.say(if self.prefs.system_keys { "In full screen, Alt+Tab goes to the PC" } else { "Alt+Tab stays on this computer" }, 2);
                self.save_prefs();
            }
            Action::FreeMouse => {
                self.prefs.free_mouse = !self.prefs.free_mouse;
                self.mouse_here = false;
                self.save_prefs();
            }
            Action::PrintScreen => {
                self.send_key(99, true);
                self.send_key(99, false);
            }
            Action::Go => match &self.stage {
                s if s.asks_address() && !self.typed.is_empty() => self.client.enter_address(std::mem::take(&mut self.typed)),
                Stage::Taken(_) => self.client.paused.store(false, Relaxed),
                _ => {}
            },
        }
    }

    fn save_prefs(&self) {
        if let Err(e) = std::fs::write(prefs_file(), self.prefs.text()) {
            eprintln!("settings: {e}");
        }
    }

    /// Asks with the desktop's own file window.
    fn choose_files(&mut self) {
        let client = self.client.clone();
        std::thread::spawn(move || {
            let tools: [(&str, &[&str]); 2] = [
                ("zenity", &["--file-selection", "--multiple", "--separator=\n", "--title=Send to the PC"]),
                ("kdialog", &["--getopenfilename", "--multiple", "--separate-output", "--title", "Send to the PC", "."]),
            ];
            match tools.iter().find_map(|(t, a)| std::process::Command::new(t).args(*a).output().ok()) {
                Some(o) => client.drop_files(String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.is_empty()).map(Into::into).collect()),
                None => client.note("Drop files on the picture to send them".into()),
            }
        });
    }

    // ------------------------------------------------------------ keyboard

    /// System shortcuts go to the PC only in full screen, where nothing of this desktop is in view.
    fn grab_shortcuts(&mut self) {
        let on = self.fullscreen && self.live() && self.prefs.system_keys;
        if on && self.inhibitor.is_none() {
            self.inhibitor = self.inhibit.as_ref().map(|m| m.inhibit_shortcuts(&self.surface, &self.seat, &self.qh, ()));
        } else if !on {
            if let Some(i) = self.inhibitor.take() {
                i.destroy();
            }
        }
    }

    fn key(&mut self, k: u32, down: bool) {
        // Left and right Ctrl, Alt, Shift.
        let m = [29, 97, 56, 100, 42, 54].iter().position(|&c| c == k);
        if let Some(i) = m {
            self.mods[i] = down;
        }
        let all = (self.mods[0] || self.mods[1]) && (self.mods[2] || self.mods[3]) && (self.mods[4] || self.mods[5]);
        if down && all && matches!(k, 59..=62 | 87 | 88) {
            self.held = None;
            self.client.send(to_host::RELEASE, &[]);
            match k {
                59 if self.live() => {
                    self.act(Action::Options);
                    self.controls_until = Instant::now() + Duration::from_secs(5);
                    self.controls = self.fullscreen;
                }
                60 => {
                    let (now, n) = (self.info.screen, self.info.screens.len());
                    if n > 1 {
                        // Each screen in turn, then all together.
                        let next = if now == ALL { 0 } else { now + 1 };
                        self.act(Action::Screen(if next as usize == n { ALL } else { next }));
                    }
                }
                61 => self.act(Action::Sound),
                62 => self.act(Action::Close),
                87 => self.act(Action::Full),
                88 => self.act(Action::SystemKeys),
                _ => {}
            }
            return;
        }
        // Ctrl+Alt pressed and let go with nothing in between gives the mouse back.
        let both = (self.mods[0] || self.mods[1]) && self.mods[2];
        if down {
            self.armed = both && m.is_some_and(|i| i < 3);
        } else if std::mem::take(&mut self.armed) && m.is_some() && self.locked {
            self.mouse_here = true;
            self.controls = self.fullscreen;
            self.controls_until = Instant::now() + Duration::from_secs(3);
            if !std::mem::replace(&mut self.hinted.1, true) {
                self.say("Click the picture to hand the mouse to the PC again", 3);
            }
        }
        if !self.live() {
            if down {
                self.key_in_stage(k);
            }
            return;
        }
        self.send_key(k, down);
        if down && m.is_none() && self.repeat.0 > 0 {
            self.held = Some((k, Instant::now() + Duration::from_millis(self.repeat.1.max(1) as u64)));
        } else if !down && self.held.is_some_and(|(h, _)| h == k) {
            self.held = None;
        }
    }

    fn key_in_stage(&mut self, k: u32) {
        let max = match self.stage {
            Stage::Pin(..) => 6,
            _ if self.stage.asks_address() => 15,
            _ => 0,
        };
        match k {
            14 => {
                self.typed.pop();
            }
            // Keys meant for the PC may still arrive just after the screen was taken over.
            28 | 96 if self.stage_since.elapsed() > Duration::from_secs(1) => self.act(Action::Go),
            1 if matches!(self.stage, Stage::Finding(_) | Stage::Connecting(..) | Stage::Pin(..) | Stage::Pairing | Stage::Refused(_)) => self.closed = true,
            // Keys that give a dot on common layouts.
            39 | 51 | 52 | 83 if max == 15 && self.typed.len() < max => self.typed.push('.'),
            _ => {
                if let Some(d) = digit(k).filter(|_| self.typed.len() < max) {
                    self.typed.push(d);
                }
            }
        }
        if max == 6 && self.typed.len() == 6 {
            self.client.enter_pin(std::mem::take(&mut self.typed));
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

    // ------------------------------------------------------------ clipboard and dropped files

    /// Puts text copied on the PC on the viewer's clipboard.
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

    fn take_offer(&mut self, id: &WlDataOffer) -> Option<Offer> {
        let i = self.offers.iter().position(|(o, _)| o.id() == id.id())?;
        Some(self.offers.swap_remove(i))
    }

    fn receive(&self, offer: &WlDataOffer, mime: &str, conn: &Connection) -> Option<OwnedFd> {
        let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
        offer.receive(mime.to_string(), w.as_fd());
        let _ = conn.flush();
        Some(r)
    }

    /// Text copied on the viewer goes to the PC.
    fn send_selection(&mut self, conn: &Connection) {
        let Some((offer, mimes)) = &self.selection else { return };
        // Password managers mark what should not leave the machine.
        if !self.prefs.clipboard || self.to_copy.is_some() || mimes.iter().any(|m| m == OWN_MIME || m == "x-kde-passwordManagerHint") {
            return;
        }
        let Some(mime) = TEXT_MIMES.iter().find(|t| mimes.iter().any(|m| m == *t)) else { return };
        let Some(r) = self.receive(offer, mime, conn) else { return };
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

    /// Files dropped on the picture go to the PC's Downloads folder.
    fn receive_files(&mut self, conn: &Connection) {
        let Some((offer, _)) = self.dropping.take() else { return };
        self.note = None;
        let Some(r) = self.receive(&offer, FILES_MIME, conn) else { return offer.destroy() };
        let (client, conn) = (self.client.clone(), conn.clone());
        std::thread::spawn(move || {
            let mut b = String::new();
            let _ = File::from(r).take(1 << 20).read_to_string(&mut b);
            offer.finish();
            offer.destroy();
            let _ = conn.flush();
            client.drop_files(dropped_paths(&b));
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
                a.asked = (width, height);
                if width == 0 && (a.fullscreen != full || a.maximized != maximized) {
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
                    if let Some(p) = a.picture.as_mut().filter(|p| p.generation == g) {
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
            match (c.contains(wl_seat::Capability::Pointer), &a.pointer) {
                (true, None) => a.pointer = Some(s.get_pointer(qh, ())),
                (false, Some(p)) => {
                    if let Some((lock, relative)) = a.lock.take() {
                        lock.destroy();
                        relative.destroy();
                        a.locked = false;
                    }
                    p.release();
                    (a.pointer, a.enter) = (None, None);
                }
                _ => {}
            }
            match (c.contains(wl_seat::Capability::Keyboard), &a.keyboard) {
                (true, None) => a.keyboard = Some(s.get_keyboard(qh, ())),
                (false, Some(k)) => {
                    k.release();
                    (a.keyboard, a.focus, a.held) = (None, false, None);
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
                a.enter = Some(serial);
                a.cursor_now = Cursor::Unset;
                a.moved(surface_x, surface_y);
            }
            Event::Leave { .. } => {
                a.enter = None;
                a.pressed_here = None;
            }
            Event::Motion { surface_x, surface_y, .. } => a.moved(surface_x, surface_y),
            Event::Button { serial, button, state, .. } => {
                if let Some(b) = button.checked_sub(0x110).filter(|b| *b < 5) {
                    a.button(serial, b as u8, state == WEnum::Value(ButtonState::Pressed));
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
        if a.lock.as_ref().is_none_or(|(now, _)| now.id() != l.id()) {
            return;
        }
        match e {
            zwp_locked_pointer_v1::Event::Locked => {
                (a.locked, a.lock_asked) = (true, None);
                a.controls = false;
                a.nudge = (0.0, 0.0);
                if !std::mem::replace(&mut a.hinted.0, true) {
                    a.say("Ctrl+Alt brings the mouse back here", 3);
                }
            }
            zwp_locked_pointer_v1::Event::Unlocked => a.locked = false,
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for App {
    fn event(a: &mut Self, _: &ZwpRelativePointerV1, e: zwp_relative_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = e {
            if a.locked {
                let k = a.ratio().max(0.01);
                a.nudge = (a.nudge.0 + dx / k, a.nudge.1 + dy / k);
            }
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
            wl_data_device::Event::DataOffer { id } => a.offers.push((id, vec![])),
            wl_data_device::Event::Selection { id } => {
                if let Some((old, _)) = a.selection.take() {
                    old.destroy();
                }
                a.selection = id.and_then(|id| a.take_offer(&id));
                a.send_selection(conn);
            }
            wl_data_device::Event::Enter { serial, id: Some(id), .. } => {
                let Some((offer, mimes)) = a.take_offer(&id) else { return };
                if a.live() && mimes.iter().any(|m| m == FILES_MIME) {
                    offer.accept(serial, Some(FILES_MIME.into()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    let host = a.client.view.lock().unwrap().host.clone();
                    a.say(format!("Drop to copy to the Downloads folder of {host}"), 60);
                    a.dropping = Some((offer, mimes));
                } else {
                    offer.accept(serial, None);
                    offer.destroy();
                }
            }
            wl_data_device::Event::Leave => {
                if let Some((offer, _)) = a.dropping.take() {
                    offer.destroy();
                    a.note = None;
                }
            }
            wl_data_device::Event::Drop => a.receive_files(conn),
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
            if let Some((_, m)) = a.offers.iter_mut().find(|(cur, _)| cur.id() == o.id()) {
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

    #[test]
    fn choices_are_kept() {
        let mut p = Prefs::parse("");
        assert!(p.fit && p.system_keys && p.clipboard && !p.full && !p.sound && !p.keep_tabs);
        (p.full, p.clipboard) = (true, false);
        assert_eq!(Prefs::parse(&p.text()), p);
    }

    #[test]
    fn number_keys() {
        let row: String = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11].into_iter().filter_map(digit).collect();
        let pad: String = [79, 80, 81, 75, 76, 77, 71, 72, 73, 82].into_iter().filter_map(digit).collect();
        assert_eq!((row.as_str(), pad.as_str()), ("1234567890", "1234567890"));
    }
}
