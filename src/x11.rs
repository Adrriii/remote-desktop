//! The viewer's window and the app's small windows on X11. Speaks X11 directly, so that it needs no
//! libraries; the display server puts the layers together. The tab strip is the title bar.
use crate::client::Client;
use crate::codec::{Frame, Rect};
use crate::net::{self, both, to_host};
use crate::panel::PIN_TIME;
use crate::ui::{self, Action, Area, Hits, PANEL_SIZE, Paint, Panel};
use crate::viewer::{self, Cursor, Do, Edge, Image, Lock, NAME, Prefs};
use crate::wayland::dropped_paths;
use crate::x::{self, Atoms, Clip, Conn, Shared};
use anyhow::{Context, Result, ensure};
use rustix::event::{EventfdFlags, eventfd};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::render::{self, PictOp, Pictformat, Picture, Transform};
use x11rb::protocol::xinput::{self, DeviceClassData, Fp3232, PointerEventFlags, XIEventMask};
use x11rb::protocol::xproto::*;
use x11rb::protocol::{Event, screensaver, shm, xkb};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

type App = viewer::App<Desk>;

/// An image on the display server.
struct Layer {
    pixmap: Pixmap,
    pic: Picture,
    w: usize,
    h: usize,
}

struct Sheet {
    at: (i32, i32),
    layer: Layer,
}

/// The picture, and the memory it arrives through.
struct Remote {
    layer: Layer,
    shared: Option<Shared>,
}

/// The pointer that all mice move together.
const MOUSE: u16 = 2;

/// How a mouse reports its wheel in fine steps: axis, whether sideways, and the length of a notch.
type Wheels = Vec<(u16, bool, f64)>;

pub struct Desk {
    conn: Conn,
    /// Hears the free mouse. The connection that holds the pointer would get each movement twice.
    raw: Conn,
    root: Window,
    root_visual: Visualid,
    win: Window,
    atoms: Atoms,
    gc: Gcontext,
    gc_see_through: Gcontext,
    solid: Pictformat,
    see_through: Pictformat,
    /// Pixels per logical unit.
    k: f64,
    size: (u16, u16),
    back: Option<Layer>,
    picture: Option<Remote>,
    crop: (usize, usize, usize, usize),
    shown: (i32, i32, i32, i32),
    sheets: [Option<Sheet>; 4],
    ghost: Option<Sheet>,
    ghost_at: (i32, i32),
    dirty: bool,
    exposed: bool,
    cursor: Option<x11rb::protocol::xproto::Cursor>,
    /// Where the pointer was before the free mouse.
    free: Option<(i16, i16)>,
    want_keys: bool,
    has_keys: bool,
    tried_keys: Instant,
    down: HashSet<u32>,
    wheels: HashMap<u16, Wheels>,
    wheel_at: HashMap<(u16, u16), f64>,
    /// Mice that report places instead of distances, as in virtual machines.
    absolute: HashSet<u16>,
    clip: Option<Arc<Clip>>,
    copied: Arc<Mutex<Option<String>>>,
    /// The program that something is dragged from, and whether that is files.
    drag: Option<(Window, bool)>,
    titled: String,
}

viewer::is_window!(Desk);

fn fixed(v: f64) -> i32 {
    (v * 65536.0).round() as i32
}
fn wide(v: Fp3232) -> f64 {
    v.integral as f64 + v.frac as f64 / 4294967296.0
}

/// Colours multiplied by their opacity, as the display server takes them.
fn solid(p: u32) -> u32 {
    let a = p >> 24;
    let c = |s: u32| ((p >> s & 255) * a + 127) / 255 << s;
    a << 24 | c(16) | c(8) | c(0)
}

fn class(name: &str) -> String {
    format!("{NAME}-{name}")
}

/// Sends a request to the window manager.
fn manager(c: &RustConnection, root: Window, win: Window, kind: Atom, data: [u32; 5]) -> Result<()> {
    let e = ClientMessageEvent::new(32, win, kind, data);
    c.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, e)?;
    Ok(())
}

/// Brings the window that is open already to the front.
pub fn raise(name: &str) {
    let go = || -> Result<()> {
        let (c, s) = x::connect()?;
        let a = Atoms::new(&*c)?.reply()?;
        let list = c.get_property(false, s.root, a._NET_CLIENT_LIST, AtomEnum::WINDOW, 0, 4096)?.reply()?;
        for w in list.value32().into_iter().flatten() {
            let r = c.get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)?.reply()?;
            if r.value.split(|b| *b == 0).next() == Some(class(name).as_bytes()) {
                manager(&c, s.root, w, a._NET_ACTIVE_WINDOW, [2, CURRENT_TIME, 0, 0, 0])?;
            }
        }
        c.sync()?;
        Ok(())
    };
    let _ = go();
}

/// Pixels per logical unit, in 1/120, as the desktop is set.
fn scale(c: &RustConnection) -> u32 {
    let dpi = x11rb::resource_manager::new_from_default(c).ok().and_then(|d| d.get_value::<f32>("Xft.dpi", "").ok().flatten()).unwrap_or(96.0);
    ((dpi / 96.0).clamp(1.0, 4.0) * 120.0).round() as u32
}

fn icon() -> Vec<u32> {
    let mut all = vec![];
    for n in [32usize, 64, 128] {
        let mut p = Paint::new(n as f32, n as f32, 1.0);
        ui::mark(&mut p, 0.0, 0.0, n as f32);
        all.extend([n as u32, n as u32]);
        all.extend(p.px.iter().map(|p| {
            let a = p >> 24;
            let c = |s: u32| if a == 0 { 0 } else { ((p >> s & 255) * 255 / a).min(255) << s };
            a << 24 | c(16) | c(8) | c(0)
        }));
    }
    all
}

/// What every window of the app tells the window manager.
fn introduce(c: &RustConnection, a: &Atoms, win: Window, name: &str, title: &str, (w, h): (u32, u32), fixed_size: bool) -> Result<()> {
    let set = PropMode::REPLACE;
    c.change_property8(set, win, AtomEnum::WM_CLASS, AtomEnum::STRING, format!("{name}\0{NAME}\0").as_bytes())?;
    c.change_property8(set, win, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes())?;
    c.change_property8(set, win, a._NET_WM_NAME, a.UTF8_STRING, title.as_bytes())?;
    c.change_property32(set, win, a._NET_WM_PID, AtomEnum::CARDINAL, &[std::process::id()])?;
    c.change_property32(set, win, a._NET_WM_ICON, AtomEnum::CARDINAL, &icon())?;
    c.change_property32(set, win, a.WM_PROTOCOLS, AtomEnum::ATOM, &[a.WM_DELETE_WINDOW, a._NET_WM_PING])?;
    // No frame: the window has its own title bar.
    c.change_property32(set, win, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0])?;
    // Smallest size, and largest where it cannot be changed.
    let mut hints = [0u32; 18];
    (hints[0], hints[5], hints[6]) = (1 << 4 | if fixed_size { 1 << 5 } else { 0 }, w, h);
    (hints[7], hints[8]) = (w, h);
    c.change_property32(set, win, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints)?;
    // Wants the keyboard.
    c.change_property32(set, win, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, &[1, 1, 0, 0, 0, 0, 0, 0, 0])?;
    Ok(())
}

/// Answers "are you still there?" and says whether the window should close.
fn asked_to_close(c: &RustConnection, a: &Atoms, root: Window, e: &ClientMessageEvent) -> Result<bool> {
    if e.type_ != a.WM_PROTOCOLS {
        return Ok(false);
    }
    let d = e.data.as_data32();
    if d[0] == a._NET_WM_PING {
        manager(c, root, root, a.WM_PROTOCOLS, d)?;
    }
    Ok(d[0] == a.WM_DELETE_WINDOW)
}

/// Repeats of held keys come without releases, as the app repeats by itself. Says how fast.
fn key_repeat(c: &RustConnection) -> Result<(i32, i32)> {
    let keyboard = u16::from(xkb::ID::USE_CORE_KBD);
    xkb::use_extension(c, 1, 0)?.reply()?;
    let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
    let none = xkb::BoolCtrl::from(0u8);
    xkb::per_client_flags(c, keyboard, flag, flag, none, none, none)?.reply()?;
    let r = xkb::get_controls(c, keyboard)?.reply()?;
    Ok((1000 / (r.repeat_interval as i32).max(1), r.repeat_delay as i32))
}

pub fn show(target: Option<net::Id>, address: Option<String>, name: &str) -> Result<()> {
    let bell = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
    let ringer = |b: &Arc<OwnedFd>| {
        let b = b.clone();
        move || {
            let _ = rustix::io::write(&*b, &1u64.to_ne_bytes());
        }
    };
    let client = Client::new(target, Box::new(ringer(&bell)));
    let prefs = Prefs::load();

    let (conn, screen) = x::connect()?;
    ensure!(x::is_true_color(&conn, &screen), "This display's colour depth is not supported yet; it needs 24 bits.");
    let (c, root) = (&*conn, screen.root);
    let atoms = Atoms::new(c)?.reply()?;
    let formats = render::query_pict_formats(c)?.reply().context("The display server lacks RENDER.")?;
    let solid = formats.screens.iter().flat_map(|s| &s.depths).flat_map(|d| &d.visuals).find(|v| v.visual == screen.root_visual).context("no picture format")?.format;
    let is_argb = |f: &&render::Pictforminfo| f.depth == 32 && f.direct.alpha_mask == 255 && (f.direct.alpha_shift, f.direct.red_shift, f.direct.blue_shift) == (24, 16, 0);
    let see_through = formats.formats.iter().find(is_argb).context("no picture format")?.id;
    xinput::xi_query_version(c, 2, 2)?.reply().context("The display server lacks XInput.")?;

    let scale = scale(c);
    let k = scale as f64 / 120.0;
    let size = ((1280.0 * k) as u16, (800.0 * k) as u16);
    let win = c.generate_id()?;
    let look = CreateWindowAux::new().background_pixel(ui::INK).bit_gravity(Gravity::NORTH_WEST).event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE | EventMask::EXPOSURE);
    c.create_window(screen.root_depth, win, root, 0, 0, size.0, size.1, 0, WindowClass::INPUT_OUTPUT, screen.root_visual, &look)?;
    introduce(c, &atoms, win, &class(name), NAME, ((560.0 * k) as u32, (420.0 * k) as u32), false)?;
    let mut state = vec![atoms._NET_WM_STATE_MAXIMIZED_VERT, atoms._NET_WM_STATE_MAXIMIZED_HORZ];
    if prefs.full {
        state.push(atoms._NET_WM_STATE_FULLSCREEN);
    }
    c.change_property32(PropMode::REPLACE, win, atoms._NET_WM_STATE, AtomEnum::ATOM, &state)?;
    c.change_property32(PropMode::REPLACE, win, atoms.XdndAware, AtomEnum::ATOM, &[5])?;
    let mice = XIEventMask::MOTION | XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE | XIEventMask::ENTER | XIEventMask::LEAVE;
    // 1 stands for whichever device moves the pointer.
    xinput::xi_select_events(c, win, &[xinput::EventMask { deviceid: 1, mask: vec![mice] }])?;
    let changes = xinput::EventMask { deviceid: 0, mask: vec![XIEventMask::HIERARCHY] };
    xinput::xi_select_events(c, root, &[changes])?;
    let (gc, gc_see_through, sample) = (c.generate_id()?, c.generate_id()?, c.generate_id()?);
    c.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))?;
    c.create_pixmap(32, sample, root, 1, 1)?;
    c.create_gc(gc_see_through, sample, &CreateGCAux::new().graphics_exposures(0))?;
    c.free_pixmap(sample)?;

    let (raw, _) = x::connect()?;
    xinput::xi_query_version(&*raw, 2, 2)?.reply()?;
    let copied: Arc<Mutex<Option<String>>> = Arc::default();
    let clip = Clip::start().inspect_err(|e| eprintln!("clipboard: {e:#}")).ok();
    if let Some(clip) = &clip {
        let (copied, ring) = (copied.clone(), ringer(&bell));
        clip.when_copied(move |t| {
            *copied.lock().unwrap() = Some(t);
            ring();
        });
    }
    let desk = Desk {
        root,
        root_visual: screen.root_visual,
        win,
        atoms,
        gc,
        gc_see_through,
        solid,
        see_through,
        k,
        size,
        back: None,
        picture: None,
        crop: (0, 0, 1, 1),
        shown: (0, 0, 1, 1),
        sheets: [const { None }; 4],
        ghost: None,
        ghost_at: (0, 0),
        dirty: true,
        exposed: false,
        cursor: None,
        free: None,
        want_keys: false,
        has_keys: false,
        tried_keys: Instant::now(),
        down: HashSet::new(),
        wheels: HashMap::new(),
        wheel_at: HashMap::new(),
        absolute: HashSet::new(),
        clip,
        copied,
        drag: None,
        titled: String::new(),
        conn: conn.clone(),
        raw: raw.clone(),
    };
    let mut app = App::new(client.clone(), desk, prefs);
    app.scale = scale;
    app.repeat = key_repeat(c).unwrap_or((25, 500));
    app.desk.learn_wheels()?;
    // Someone is looking at it, even if nothing here is touched.
    let _awake = crate::portal::stay_awake();
    let _ = screensaver::suspend(c, 1);
    c.map_window(win)?;
    // The click was in the browser, so some desktops would leave this window behind it.
    manager(c, root, win, app.desk.atoms._NET_ACTIVE_WINDOW, [2, CURRENT_TIME, 0, 0, 0])?;
    c.flush()?;
    std::thread::spawn(move || client.run(address));

    while !app.closed {
        app.events()?;
        app.look_around();
        app.update()?;
        app.desk.conn.flush()?;
        // Answers that were waited for may have brought events along.
        if app.events()? {
            continue;
        }
        let heard = x::wait(&conn, &[bell.as_fd(), raw.stream().as_fd()], app.next_wakeup())?;
        if heard[1] {
            let _ = rustix::io::read(&*bell, &mut [0u8; 8]);
        }
        app.repeat_key();
    }
    app.client.send(to_host::RELEASE, &[]);
    app.desk.unlock(None);
    conn.destroy_window(win)?;
    conn.sync()?;
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
}

impl App {
    fn events(&mut self) -> Result<bool> {
        let mut any = false;
        while let Some(e) = self.desk.conn.poll_for_event()? {
            self.event(e)?;
            any = true;
        }
        while let Some(e) = self.desk.raw.poll_for_event()? {
            self.event(e)?;
            any = true;
        }
        Ok(any)
    }

    fn event(&mut self, e: Event) -> Result<()> {
        let at = |x: i32, y: i32, k: f64| (x as f64 / 65536.0 / k, y as f64 / 65536.0 / k);
        match e {
            Event::ConfigureNotify(e) if e.window == self.desk.win => {
                if !self.configured || self.desk.size != (e.width, e.height) {
                    self.desk.size = (e.width, e.height);
                    self.window = ((e.width as f64 / self.desk.k).round() as i32, (e.height as f64 / self.desk.k).round() as i32);
                    (self.configured, self.relayout) = (true, true);
                }
            }
            Event::MapNotify(_) => (self.configured, self.relayout) = (true, true),
            Event::Expose(_) => self.desk.exposed = true,
            Event::PropertyNotify(e) if e.atom == self.desk.atoms._NET_WM_STATE => self.state_changed()?,
            Event::ClientMessage(e) => {
                self.closed |= asked_to_close(&self.desk.conn, &self.desk.atoms, self.desk.root, &e)?;
                self.dragged(&e)?;
            }
            Event::SelectionNotify(e) if e.selection == self.desk.atoms.XdndSelection => self.dropped(e.property != NONE)?,
            Event::Error(e) => eprintln!("X11: {e:?}"),

            Event::FocusIn(e) if !matches!(e.mode, NotifyMode::GRAB | NotifyMode::UNGRAB) && e.detail != NotifyDetail::POINTER => self.focus = true,
            Event::FocusOut(e) if !matches!(e.mode, NotifyMode::GRAB | NotifyMode::UNGRAB) && e.detail != NotifyDetail::POINTER && e.detail != NotifyDetail::INFERIOR => {
                self.focus = false;
                self.held = None;
                self.mods = [false; 6];
                self.desk.down.clear();
                self.client.send(to_host::RELEASE, &[]);
            }
            Event::KeyPress(e) => self.press((e.detail as u32).saturating_sub(8), true),
            Event::KeyRelease(e) => self.press((e.detail as u32).saturating_sub(8), false),

            Event::XinputHierarchy(_) => self.desk.learn_wheels()?,
            Event::XinputEnter(e) => {
                self.inside = true;
                self.cursor_now = Cursor::Unset;
                // Wheels were turned elsewhere meanwhile.
                self.desk.learn_wheels()?;
                let (x, y) = at(e.event_x, e.event_y, self.desk.k);
                self.moved(x, y);
                self.pointer_frame();
            }
            Event::XinputLeave(e) if e.mode != xinput::NotifyMode::GRAB => {
                self.inside = false;
                self.pressed_here = None;
            }
            Event::XinputMotion(e) => {
                if let Some(w) = self.desk.wheels.get(&e.sourceid) {
                    let values = axes(&e.valuator_mask, &e.axisvalues);
                    for &(axis, sideways, notch) in w {
                        let Some(&(_, now)) = values.iter().find(|v| v.0 == axis) else { continue };
                        if let Some(before) = self.desk.wheel_at.insert((e.sourceid, axis), now) {
                            let by = (now - before) / notch * 120.0;
                            if sideways { self.wheel.0 += by } else { self.wheel.1 += by }
                        }
                    }
                }
                let (x, y) = at(e.event_x, e.event_y, self.desk.k);
                if self.locked {
                    let (w, h) = (self.window.0 as f64, self.window.1 as f64);
                    if (x - w / 2.0).abs() > w / 4.0 || (y - h / 2.0).abs() > h / 4.0 {
                        self.desk.centre()?;
                    }
                } else if (x, y) != self.mouse {
                    self.moved(x, y);
                }
                self.pointer_frame();
            }
            Event::XinputRawMotion(e) if self.locked => {
                if !self.desk.absolute.contains(&e.sourceid) {
                    let v = axes(&e.valuator_mask, &e.axisvalues);
                    let on = |n: u16| v.iter().find(|v| v.0 == n).map_or(0.0, |v| v.1) / self.desk.k;
                    self.moved_by(on(0), on(1));
                }
                self.pointer_frame();
            }
            Event::XinputButtonPress(e) => self.mouse_button(e.detail, true, e.flags.contains(PointerEventFlags::POINTER_EMULATED)),
            Event::XinputButtonRelease(e) => self.mouse_button(e.detail, false, false),
            _ => {}
        }
        Ok(())
    }

    fn mouse_button(&mut self, b: u32, down: bool, emulated: bool) {
        match b {
            1 => self.button(0, down),
            2 => self.button(2, down),
            3 => self.button(1, down),
            8 | 9 => self.button(b as u8 - 5, down),
            // Notches, unless the same movement came in finer steps already.
            4..=7 if down && !emulated => {
                match b {
                    4 => self.wheel120.1 -= 120,
                    5 => self.wheel120.1 += 120,
                    6 => self.wheel120.0 -= 120,
                    _ => self.wheel120.0 += 120,
                }
                self.pointer_frame();
            }
            _ => {}
        }
    }

    /// Repeats are left out; the app repeats by itself.
    fn press(&mut self, k: u32, down: bool) {
        if if down { self.desk.down.insert(k) } else { self.desk.down.remove(&k) } {
            self.key(k, down);
        }
    }

    fn state_changed(&mut self) -> Result<()> {
        let (d, a) = (&self.desk, &self.desk.atoms);
        let now: Vec<Atom> = d.conn.get_property(false, d.win, a._NET_WM_STATE, AtomEnum::ATOM, 0, 64)?.reply()?.value32().into_iter().flatten().collect();
        let maximized = now.contains(&a._NET_WM_STATE_MAXIMIZED_VERT) && now.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ);
        let full = now.contains(&a._NET_WM_STATE_FULLSCREEN);
        self.maximized = maximized;
        if std::mem::replace(&mut self.fullscreen, full) != full {
            self.controls = false;
            self.relayout = true;
            self.grab_shortcuts();
            self.tell_about_tabs();
        }
        Ok(())
    }

    /// Takes over what changed besides events.
    fn look_around(&mut self) {
        let host = self.client.view.lock().unwrap().host.clone();
        if host != self.desk.titled {
            let t = if host.is_empty() { NAME.into() } else { format!("{host} - {NAME}") };
            let _ = self.desk.conn.change_property8(PropMode::REPLACE, self.desk.win, self.desk.atoms._NET_WM_NAME, self.desk.atoms.UTF8_STRING, t.as_bytes());
            self.desk.titled = host;
        }
        if self.live() && self.focus && self.to_copy.is_none() {
            let new = self.desk.copied.lock().unwrap().take();
            if let Some(t) = new.filter(|t| self.prefs.clipboard && App::is_news(&self.last_clip, t)) {
                self.client.send(both::CLIPBOARD, t.as_bytes());
            }
        }
        // The keyboard may be in use for a moment, as while a shortcut of this desktop is held.
        let want = self.desk.want_keys && self.focus;
        if want != self.desk.has_keys && (!want || self.desk.tried_keys.elapsed() > Duration::from_millis(100)) {
            self.desk.tried_keys = Instant::now();
            self.desk.has_keys = self.desk.take_keys(want).unwrap_or(false);
        }
    }

    // ------------------------------------------------------------ dropped files

    fn dragged(&mut self, e: &ClientMessageEvent) -> Result<()> {
        let (a, d) = (&self.desk.atoms, e.data.as_data32());
        if e.type_ == a.XdndEnter {
            let few = [d[2], d[3], d[4]];
            let kinds: Vec<Atom> = if d[1] & 1 == 0 { few.to_vec() } else { self.desk.conn.get_property(false, d[0], a.XdndTypeList, AtomEnum::ATOM, 0, 256)?.reply()?.value32().into_iter().flatten().collect() };
            let ok = self.live() && kinds.contains(&a.FILES);
            self.desk.drag = Some((d[0], ok));
            if ok {
                let host = self.client.view.lock().unwrap().host.clone();
                self.say(format!("Drop to copy to the Downloads folder of {host}"), 60);
            }
        } else if e.type_ == a.XdndPosition {
            let ok = self.desk.drag.is_some_and(|(from, ok)| from == d[0] && ok);
            self.desk.answer(d[0], a.XdndStatus, [self.desk.win, ok as u32, 0, 0, if ok { a.XdndActionCopy } else { NONE }])?;
        } else if e.type_ == a.XdndLeave {
            self.desk.drag = None;
            self.unsay();
        } else if e.type_ == a.XdndDrop {
            if self.desk.drag.is_some_and(|(_, ok)| ok) {
                self.desk.conn.convert_selection(self.desk.win, a.XdndSelection, a.FILES, a.RD_DROP, d[2])?;
            } else {
                self.desk.answer(d[0], a.XdndFinished, [self.desk.win, 0, NONE, 0, 0])?;
            }
        }
        Ok(())
    }

    fn dropped(&mut self, given: bool) -> Result<()> {
        self.unsay();
        let Some((from, _)) = self.desk.drag.take() else { return Ok(()) };
        let (d, a) = (&self.desk, &self.desk.atoms);
        if given {
            let r = d.conn.get_property(true, d.win, a.RD_DROP, AtomEnum::ANY, 0, 1 << 18)?.reply()?;
            self.client.drop_files(dropped_paths(&String::from_utf8_lossy(&r.value)));
        }
        d.answer(from, a.XdndFinished, [d.win, given as u32, if given { a.XdndActionCopy } else { NONE }, 0, 0])
    }
}

/// The values an event carries, with their axis.
fn axes(mask: &[u32], values: &[Fp3232]) -> Vec<(u16, f64)> {
    let set = (0..mask.len() * 32).filter(|i| mask[i / 32] >> (i % 32) & 1 != 0);
    set.zip(values).map(|(i, v)| (i as u16, wide(*v))).collect()
}

impl Desk {
    fn answer(&self, to: Window, kind: Atom, data: [u32; 5]) -> Result<()> {
        self.conn.send_event(false, to, EventMask::NO_EVENT, ClientMessageEvent::new(32, to, kind, data))?;
        Ok(())
    }

    /// Which devices have fine wheels, and where those stand now.
    fn learn_wheels(&mut self) -> Result<()> {
        self.wheels.clear();
        self.wheel_at.clear();
        self.absolute.clear();
        // 0 asks for every device.
        for d in xinput::xi_query_device(&*self.conn, 0u16)?.reply()?.infos {
            let mut wheels = vec![];
            for c in &d.classes {
                match &c.data {
                    DeviceClassData::Scroll(s) if wide(s.increment) != 0.0 => wheels.push((s.number, s.scroll_type == xinput::ScrollType::HORIZONTAL, wide(s.increment))),
                    DeviceClassData::Valuator(v) => {
                        self.wheel_at.insert((d.deviceid, v.number), wide(v.value));
                        if v.number == 0 && v.mode == xinput::ValuatorMode::ABSOLUTE {
                            self.absolute.insert(d.deviceid);
                        }
                    }
                    _ => {}
                }
            }
            if !wheels.is_empty() {
                self.wheels.insert(d.deviceid, wheels);
            }
        }
        Ok(())
    }

    fn take_keys(&self, on: bool) -> Result<bool> {
        if !on {
            self.conn.ungrab_keyboard(CURRENT_TIME)?;
            return Ok(false);
        }
        let r = self.conn.grab_keyboard(true, self.win, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?.reply()?;
        Ok(r.status == GrabStatus::SUCCESS)
    }

    // ------------------------------------------------------------ drawing

    fn layer(&self, w: usize, h: usize, alpha: bool) -> Result<Layer> {
        let c = &*self.conn;
        let (pixmap, pic) = (c.generate_id()?, c.generate_id()?);
        c.create_pixmap(if alpha { 32 } else { 24 }, pixmap, self.win, w.max(1) as u16, h.max(1) as u16)?;
        // Smoothed edges take the nearest pixel instead of nothing.
        let look = render::CreatePictureAux::new().repeat(if alpha { render::Repeat::NONE } else { render::Repeat::PAD });
        render::create_picture(c, pic, pixmap, if alpha { self.see_through } else { self.solid }, &look)?;
        Ok(Layer { pixmap, pic, w, h })
    }
    fn free(&self, l: Layer) {
        let _ = render::free_picture(&*self.conn, l.pic);
        let _ = self.conn.free_pixmap(l.pixmap);
    }
    fn drawn(&self, w: usize, h: usize, px: &[u32]) -> Result<Layer> {
        let l = self.layer(w, h, true)?;
        x::put(&self.conn, l.pixmap, self.gc_see_through, 32, (w, h), px)?;
        Ok(l)
    }

    pub fn commit(&mut self) {
        self.dirty = true;
    }

    pub fn size(&mut self, _: (i32, i32), scale: u32) -> Result<()> {
        self.k = scale as f64 / 120.0;
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        if self.back.as_ref().is_none_or(|b| (b.w, b.h) != (w, h)) {
            if let Some(b) = self.back.take() {
                self.free(b);
            }
            self.back = Some(self.layer(w, h, false)?);
        }
        self.dirty = true;
        Ok(())
    }

    pub fn picture(&mut self, w: usize, h: usize) -> Result<()> {
        if let Some(p) = self.picture.take() {
            self.free(p.layer);
        }
        // Without shared memory, as on a display far away, it goes the long way.
        self.picture = Some(Remote { layer: self.layer(w, h, false)?, shared: Shared::new(&self.conn, w * h).ok() });
        Ok(())
    }

    pub fn place_picture(&mut self, shown: (i32, i32, i32, i32)) {
        self.shown = shown;
        self.dirty = true;
    }

    pub fn present(&mut self, f: &Frame, damage: &[Rect], crop: (usize, usize, usize, usize), shown: (i32, i32, i32, i32)) -> bool {
        (self.crop, self.shown, self.dirty) = (crop, shown, true);
        if let Err(e) = self.upload(f, damage) {
            eprintln!("picture: {e:#}");
        }
        true
    }

    fn upload(&mut self, f: &Frame, damage: &[Rect]) -> Result<()> {
        let (c, gc) = (self.conn.clone(), self.gc);
        let Some(p) = &mut self.picture else { return Ok(()) };
        if damage.is_empty() || (p.layer.w, p.layer.h) != (f.w, f.h) {
            return Ok(());
        }
        let Some(s) = &mut p.shared else {
            for r in damage {
                let px: Vec<u32> = (r.y..r.y + r.h).flat_map(|y| f.px[y * f.w + r.x..][..r.w].iter().copied()).collect();
                let rows = (200_000 / (r.w * 4)).max(1);
                for (i, part) in px.chunks(rows * r.w).enumerate() {
                    let bytes: Vec<u8> = part.iter().flat_map(|p| p.to_le_bytes()).collect();
                    c.put_image(ImageFormat::Z_PIXMAP, p.layer.pixmap, gc, r.w as u16, (part.len() / r.w) as u16, r.x as i16, (r.y + i * rows) as i16, 0, 24, &bytes)?;
                }
            }
            return Ok(());
        };
        let px = s.pixels();
        for r in damage {
            for y in r.y..r.y + r.h {
                let a = y * f.w + r.x;
                px[a..a + r.w].copy_from_slice(&f.px[a..a + r.w]);
            }
        }
        for r in damage {
            shm::put_image(&*c, p.layer.pixmap, gc, f.w as u16, f.h as u16, r.x as u16, r.y as u16, r.w as u16, r.h as u16, r.x as i16, r.y as i16, 24, ImageFormat::Z_PIXMAP.into(), false, s.id, 0)?;
        }
        // The memory is free again once the display server has read it.
        c.get_input_focus()?.reply()?;
        Ok(())
    }

    fn at(&self, v: f32) -> i32 {
        (v as f64 * self.k).round() as i32
    }

    pub fn draw_sheet(&mut self, i: usize, place: Area, _: bool, p: Paint) -> Result<()> {
        self.clear_sheet(i);
        self.sheets[i] = Some(Sheet { at: (self.at(place.x), self.at(place.y)), layer: self.drawn(p.w, p.h, &p.px)? });
        Ok(())
    }
    pub fn clear_sheet(&mut self, i: usize) {
        if let Some(s) = self.sheets[i].take() {
            self.free(s.layer);
        }
        self.dirty = true;
    }

    fn in_pixels(&self, (w, h): (i32, i32)) -> (i32, i32) {
        ((w as f64 * self.k).round().max(1.0) as i32, (h as f64 * self.k).round().max(1.0) as i32)
    }

    pub fn draw_ghost(&mut self, i: Image) {
        self.hide_ghost();
        let size = self.in_pixels(i.size);
        self.ghost = self.drawn(i.w, i.h, &i.px).ok().map(|layer| Sheet { at: size, layer });
    }
    pub fn move_ghost(&mut self, x: i32, y: i32) {
        self.ghost_at = (x, y);
        self.dirty = true;
    }
    pub fn hide_ghost(&mut self) {
        if let Some(g) = self.ghost.take() {
            self.free(g.layer);
        }
        self.dirty = true;
    }

    /// Where the picture goes, in pixels. Exactly its own size when it is meant to be that.
    fn picture_rect(&self) -> (i32, i32, i32, i32) {
        let ((x, y, w, h), k) = (self.shown, self.k);
        let near = |to: i32, own: usize| if (to as f64 * k - own as f64).abs() < 1.5 { own as i32 } else { (to as f64 * k).round() as i32 };
        ((x as f64 * k).round() as i32, (y as f64 * k).round() as i32, near(w, self.crop.2).max(1), near(h, self.crop.3).max(1))
    }

    /// Draws the window if anything on it has changed.
    pub fn finish(&mut self) -> Result<()> {
        let Some(b) = self.back.as_ref().map(|b| (b.pixmap, b.pic, b.w as u16, b.h as u16)) else { return Ok(()) };
        let dirty = std::mem::take(&mut self.dirty);
        if dirty {
            self.compose(b.1, b.2, b.3)?;
        }
        if dirty | std::mem::take(&mut self.exposed) {
            self.conn.copy_area(b.0, self.win, self.gc, 0, 0, 0, 0, b.2, b.3)?;
            self.conn.flush()?;
        }
        Ok(())
    }

    fn compose(&self, to: Picture, width: u16, height: u16) -> Result<()> {
        let c = &*self.conn;
        let wide = |s: u32| (ui::INK >> s & 255) as u16 * 257;
        let ink = render::Color { red: wide(16), green: wide(8), blue: wide(0), alpha: 0xffff };
        render::fill_rectangles(c, PictOp::SRC, to, ink, &[Rectangle { x: 0, y: 0, width, height }])?;
        let (x, y, w, h) = self.picture_rect();
        if let Some(p) = &self.picture {
            let (cx, cy, cw, ch) = self.crop;
            let exact = (w, h) == (cw as i32, ch as i32);
            // From places in the window to places in the picture.
            stretch(c, p.layer.pic, (cw as f64 / w as f64, ch as f64 / h as f64), (cx as f64, cy as f64), !exact)?;
            render::composite(c, PictOp::SRC, p.layer.pic, NONE, to, 0, 0, 0, 0, x as i16, y as i16, w as u16, h as u16)?;
        }
        if let Some(g) = &self.ghost {
            let (gx, gy) = ((self.ghost_at.0 as f64 * self.k).round() as i32, (self.ghost_at.1 as f64 * self.k).round() as i32);
            stretch(c, g.layer.pic, (g.layer.w as f64 / g.at.0 as f64, g.layer.h as f64 / g.at.1 as f64), (0.0, 0.0), g.at != (g.layer.w as i32, g.layer.h as i32))?;
            // Never beyond the picture.
            let (gw, gh) = (g.at.0.min(x + w - gx), g.at.1.min(y + h - gy));
            if gw > 0 && gh > 0 {
                render::composite(c, PictOp::OVER, g.layer.pic, NONE, to, 0, 0, 0, 0, gx as i16, gy as i16, gw as u16, gh as u16)?;
            }
        }
        for s in self.sheets.iter().flatten() {
            render::composite(c, PictOp::OVER, s.layer.pic, NONE, to, 0, 0, 0, 0, s.at.0 as i16, s.at.1 as i16, s.layer.w as u16, s.layer.h as u16)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ pointer, keys, clipboard

    pub fn set_cursor(&mut self, want: Cursor, image: Option<Image>, scale: u32) {
        let make = || -> Result<x11rb::protocol::xproto::Cursor> {
            let c = &*self.conn;
            let (w, h, hot, px) = match (want, image) {
                (Cursor::Remote, Some(i)) => {
                    let (w, h) = self.in_pixels(i.size);
                    let (w, h) = (w.min(256) as usize, h.min(256) as usize);
                    let hot = |v: i32, most: usize| ((v as f64 * self.k).round().max(0.0) as u16).min(most as u16 - 1);
                    (w, h, (hot(i.hot.0, w), hot(i.hot.1, h)), viewer::scaled(&i, w, h).into_iter().map(solid).collect())
                }
                (Cursor::Arrow, _) => {
                    let mut a = Paint::new(16.0, 24.0, scale as f32 / 120.0);
                    ui::arrow(&mut a);
                    (a.w, a.h, (self.k.round() as u16, self.k.round() as u16), a.px)
                }
                _ => (1, 1, (0, 0), vec![0]),
            };
            let l = self.drawn(w, h, &px)?;
            let id = c.generate_id()?;
            render::create_cursor(c, id, l.pic, hot.0, hot.1)?;
            self.free(l);
            c.change_window_attributes(self.win, &ChangeWindowAttributesAux::new().cursor(id))?;
            Ok(id)
        };
        match make() {
            Ok(id) => {
                if let Some(old) = self.cursor.replace(id) {
                    let _ = self.conn.free_cursor(old);
                }
            }
            Err(e) => eprintln!("pointer: {e:#}"),
        }
    }

    /// While the mouse is free its place does not matter, but it stays over this window.
    fn centre(&self) -> Result<()> {
        self.conn.warp_pointer(NONE, self.win, 0, 0, 0, 0, (self.size.0 / 2) as i16, (self.size.1 / 2) as i16)?;
        Ok(())
    }

    fn raw_motion(&self, on: bool) -> Result<()> {
        let mask = if on { XIEventMask::RAW_MOTION } else { XIEventMask::from(0u32) };
        xinput::xi_select_events(&*self.raw, self.root, &[xinput::EventMask { deviceid: 1, mask: vec![mask] }])?;
        self.raw.flush()?;
        Ok(())
    }

    pub fn lock(&mut self) -> Lock {
        let go = || -> Result<Option<(i16, i16)>> {
            let c = &*self.conn;
            let was = c.query_pointer(self.root)?.reply()?;
            let mask = u32::from(XIEventMask::MOTION | XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE);
            let r = xinput::xi_grab_device(c, self.win, CURRENT_TIME, NONE, MOUSE, GrabMode::ASYNC, GrabMode::ASYNC, xinput::GrabOwner::OWNER, &[mask])?.reply()?;
            if r.status != GrabStatus::SUCCESS {
                return Ok(None);
            }
            self.centre()?;
            self.raw_motion(true)?;
            Ok(Some((was.root_x, was.root_y)))
        };
        match go() {
            Ok(Some(was)) => {
                self.free = Some(was);
                Lock::Done
            }
            // Another program holds the pointer, as while a menu is open. It asks again.
            _ => Lock::Later,
        }
    }
    pub fn unlock(&mut self, at: Option<(f64, f64)>) {
        if let Some((x, y)) = self.free.take() {
            let _ = self.raw_motion(false);
            let _ = xinput::xi_ungrab_device(&*self.conn, CURRENT_TIME, MOUSE);
            let _ = match at {
                Some((x, y)) => self.conn.warp_pointer(NONE, self.win, 0, 0, 0, 0, (x * self.k) as i16, (y * self.k) as i16),
                None => self.conn.warp_pointer(NONE, self.root, 0, 0, 0, 0, x, y),
            };
        }
    }

    pub fn window(&mut self, what: Do) {
        let go = || -> Result<()> {
            let (c, a) = (&*self.conn, &self.atoms);
            let tell = |kind: Atom, data: [u32; 5]| manager(c, self.root, self.win, kind, data);
            // The window manager needs the pointer that a pressed button gives to this window.
            let drag = |how: u32| -> Result<()> {
                xinput::xi_ungrab_device(c, CURRENT_TIME, MOUSE)?;
                let p = c.query_pointer(self.root)?.reply()?;
                tell(a._NET_WM_MOVERESIZE, [p.root_x as u32, p.root_y as u32, how, 1, 1])
            };
            match what {
                Do::Minimize => tell(a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]),
                Do::Maximize(on) => tell(a._NET_WM_STATE, [on as u32, a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ, 1, 0]),
                Do::Full(on) => tell(a._NET_WM_STATE, [on as u32, a._NET_WM_STATE_FULLSCREEN, 0, 1, 0]),
                Do::Move => drag(8),
                Do::Resize(e) => drag(match e {
                    Edge::TopLeft => 0,
                    Edge::Top => 1,
                    Edge::TopRight => 2,
                    Edge::Right => 3,
                    Edge::BottomRight => 4,
                    Edge::Bottom => 5,
                    Edge::BottomLeft => 6,
                    Edge::Left => 7,
                }),
            }
        };
        if let Err(e) = go() {
            eprintln!("window: {e:#}");
        }
    }

    pub fn grab_keys(&mut self, on: bool) {
        self.want_keys = on;
    }

    pub fn copy(&mut self, text: String) {
        *self.copied.lock().unwrap() = None;
        if let Some(Err(e)) = self.clip.as_ref().map(|c| c.copy(&text)) {
            eprintln!("clipboard: {e:#}");
        }
    }
}

/// Sets how an image is read when it is drawn: `by` of its pixels for each one drawn, from `at`.
fn stretch(c: &RustConnection, pic: Picture, by: (f64, f64), at: (f64, f64), smooth: bool) -> Result<()> {
    let t = Transform { matrix11: fixed(by.0), matrix13: fixed(at.0), matrix22: fixed(by.1), matrix23: fixed(at.1), matrix33: fixed(1.0), ..Default::default() };
    render::set_picture_transform(c, pic, t)?;
    render::set_picture_filter(c, pic, if smooth { b"bilinear" } else { b"nearest" }, &[])?;
    Ok(())
}

// ---------------------------------------------------------------- small windows

/// The same as `panel::open` does on Wayland.
pub fn open_panel(panel: Panel, act: Box<dyn Fn(Action) + Send>, bell: Arc<OwnedFd>) -> Result<()> {
    let (conn, screen) = x::connect()?;
    ensure!(x::is_true_color(&conn, &screen), "colour depth");
    std::thread::spawn(move || {
        if let Err(e) = show_panel(&conn, &screen, panel, act, &bell) {
            net::log(&format!("window: {e:#}"));
        }
    });
    Ok(())
}

fn show_panel(c: &RustConnection, screen: &Screen, mut panel: Panel, act: Box<dyn Fn(Action) + Send>, bell: &OwnedFd) -> Result<()> {
    let a = Atoms::new(c)?.reply()?;
    let k = scale(c) as f32 / 120.0;
    let (w, h) = ((PANEL_SIZE.0 * k).round() as u16, (PANEL_SIZE.1 * k).round() as u16);
    let win = c.generate_id()?;
    let look = CreateWindowAux::new().background_pixel(ui::INK).event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION | EventMask::LEAVE_WINDOW | EventMask::EXPOSURE);
    // In the middle of the main screen; where the desktop places windows itself, it does.
    let main = x11rb::protocol::randr::get_monitors(c, screen.root, true).ok().and_then(|m| m.reply().ok()).and_then(|m| m.monitors.iter().find(|m| m.primary).or(m.monitors.first()).map(|m| (m.x, m.y, m.width, m.height)));
    let (mx, my, mw, mh) = main.unwrap_or((0, 0, screen.width_in_pixels, screen.height_in_pixels));
    let (x, y) = (mx + (mw as i32 - w as i32).max(0) as i16 / 2, my + (mh as i32 - h as i32).max(0) as i16 / 2);
    c.create_window(screen.root_depth, win, screen.root, x, y, w, h, 0, WindowClass::INPUT_OUTPUT, screen.root_visual, &look)?;
    introduce(c, &a, win, NAME, &ui::title(&panel), (w as u32, h as u32), true)?;
    c.change_property32(PropMode::REPLACE, win, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[a._NET_WM_WINDOW_TYPE_DIALOG])?;
    c.change_property32(PropMode::REPLACE, win, a._NET_WM_STATE, AtomEnum::ATOM, &[a._NET_WM_STATE_ABOVE])?;
    let gc = c.generate_id()?;
    c.create_gc(gc, win, &CreateGCAux::new())?;
    c.map_window(win)?;
    manager(c, screen.root, win, a._NET_ACTIVE_WINDOW, [2, CURRENT_TIME, 0, 0, 0])?;

    let started = Instant::now();
    let (mut hits, mut hover, mut redraw): (Hits, Option<Action>, bool) = (vec![], None, true);
    'open: while started.elapsed() < PIN_TIME {
        while let Some(e) = c.poll_for_event()? {
            let on = |x: i16, y: i16| ui::hit(&hits, x as f32 / k, y as f32 / k);
            let pressed = match e {
                Event::Expose(_) => {
                    redraw = true;
                    None
                }
                Event::MotionNotify(e) => {
                    let h = on(e.event_x, e.event_y);
                    redraw |= h != hover;
                    hover = h;
                    None
                }
                Event::LeaveNotify(_) => {
                    redraw |= hover.take().is_some();
                    None
                }
                Event::ButtonPress(e) if e.detail == 1 && on(e.event_x, e.event_y).is_none() => {
                    c.ungrab_pointer(CURRENT_TIME)?;
                    manager(c, screen.root, win, a._NET_WM_MOVERESIZE, [e.root_x as u32, e.root_y as u32, 8, 1, 1])?;
                    None
                }
                Event::ButtonRelease(e) if e.detail == 1 => on(e.event_x, e.event_y),
                // Escape.
                Event::KeyPress(e) if e.detail == 9 => Some(Action::Close),
                Event::ClientMessage(e) => asked_to_close(c, &a, screen.root, &e)?.then_some(Action::Close),
                _ => None,
            };
            if let Some(p) = pressed {
                act(p);
                break 'open;
            }
        }
        if std::mem::take(&mut redraw) {
            if let Panel::Pin(.., left) = &mut panel {
                *left = 1.0 - started.elapsed().as_secs_f32() / PIN_TIME.as_secs_f32();
            }
            let mut p = Paint::new(PANEL_SIZE.0, PANEL_SIZE.1, k);
            hits = ui::panel(&mut p, &panel, started.elapsed().as_secs_f32(), hover);
            p.outline(ui::area(0.5, 0.5, PANEL_SIZE.0 - 1.0, PANEL_SIZE.1 - 1.0), 0.0, 1.0, ui::LINE);
            x::put(c, win, gc, screen.root_depth, (p.w, p.h), &p.px)?;
        }
        c.flush()?;
        let heard = x::wait(c, &[bell.as_fd()], Duration::from_millis(200))?;
        if heard[1] {
            break;
        }
        // The bar that shows the time left.
        redraw |= !heard[0];
    }
    c.destroy_window(win)?;
    c.sync()?;
    Ok(())
}
