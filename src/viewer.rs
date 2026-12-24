//! The window that shows another computer and passes on input: everything that is the same on both
//! systems. The window itself is a `Window`: on Wayland, on X11 or on Windows.
//!
//! Bottom to top: background (gets all input), picture, the other computer's pointer, then the
//! sheets of the interface.
use crate::client::{Client, notify};
use crate::codec::{Frame, Rect};
use crate::net::{self, to_host};
use crate::stream::ALL;
use crate::ui::{self, Action, Area, Hits, Options, Paint, Stage, Strip, area};
#[cfg(target_os = "linux")]
use crate::linux as desk;
#[cfg(windows)]
use crate::win as desk;
use anyhow::Result;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

pub const NAME: &str = "remote-desktop";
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

#[derive(Default)]
struct Sheet {
    /// What is on it now: content, hovered control, place and scale.
    drawn: Option<(Look, Option<Action>, Area, u32)>,
    /// In window coordinates.
    hits: Hits,
}

/// Choices kept between runs.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Prefs {
    pub full: bool,
    pub fit: bool,
    pub system_keys: bool,
    /// The free mouse is off. Unlike the rest it is named for what is not usual.
    pub mouse_stays: bool,
    pub keep_tabs: bool,
    pub clipboard: bool,
    pub sound: bool,
    /// Has been told how to get the tabs in full screen, how to get the mouse back, and how to hand it over.
    pub told: bool,
    pub told_free: bool,
    pub told_back: bool,
}

impl Prefs {
    fn all(&mut self) -> [(&'static str, &mut bool); 10] {
        [("full screen", &mut self.full), ("scale to fit", &mut self.fit), ("system keys", &mut self.system_keys), ("mouse stays here", &mut self.mouse_stays), ("keep tabs", &mut self.keep_tabs), ("clipboard", &mut self.clipboard), ("sound", &mut self.sound), ("told", &mut self.told), ("told about the mouse", &mut self.told_free), ("told about handing over", &mut self.told_back)]
    }
    pub fn load() -> Self {
        Self::parse(&std::fs::read_to_string(prefs_file()).unwrap_or_default())
    }
    fn parse(text: &str) -> Self {
        let mut p = Prefs { full: false, fit: true, system_keys: true, mouse_stays: false, keep_tabs: false, clipboard: true, sound: false, told: false, told_free: false, told_back: false };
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
pub enum Cursor {
    Unset,
    Hidden,
    Arrow,
    Remote,
}

/// Another computer's pointer, sized for this window: `px` is premultiplied.
#[derive(Clone)]
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
    pub size: (i32, i32),
    pub hot: (i32, i32),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// What the window itself can be told to do.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Do {
    Minimize,
    Maximize(bool),
    Full(bool),
    Move,
    Resize(Edge),
}

/// How a desktop answers when the mouse should go free.
pub enum Lock {
    Unsupported,
    /// Not right now; it is asked again.
    Later,
    Asked,
    Done,
}

/// What each kind of desktop does in its own way. Sizes and places are in logical units.
pub trait Window {
    /// Things were moved; shows them together.
    fn commit(&mut self);
    /// Everything for now has been said.
    fn finish(&mut self) -> Result<()>;
    fn size(&mut self, window: (i32, i32), scale: u32) -> Result<()>;
    fn picture(&mut self, w: usize, h: usize) -> Result<()>;
    fn place_picture(&mut self, shown: (i32, i32, i32, i32));
    fn present(&mut self, f: &Frame, damage: &[Rect], crop: (usize, usize, usize, usize), shown: (i32, i32, i32, i32)) -> bool;
    fn draw_sheet(&mut self, i: usize, place: Area, moved: bool, p: Paint) -> Result<()>;
    fn clear_sheet(&mut self, i: usize);
    fn draw_ghost(&mut self, i: Image);
    fn move_ghost(&mut self, x: i32, y: i32);
    fn hide_ghost(&mut self);
    fn set_cursor(&mut self, want: Cursor, image: Option<Image>, scale: u32);
    fn lock(&mut self) -> Lock;
    /// Lets go of the mouse, which then is at this place in the window or else where it was before.
    fn unlock(&mut self, at: Option<(f64, f64)>);
    fn window(&mut self, what: Do);
    fn grab_keys(&mut self, on: bool);
    fn copy(&mut self, text: String);
}

/// Makes a type with these methods a `Window`.
macro_rules! is_window {
    ($t:ty) => {
        crate::viewer::is_window!($t, commit() finish()->anyhow::Result<()> size(a: (i32, i32), b: u32)->anyhow::Result<()> picture(a: usize, b: usize)->anyhow::Result<()>
            place_picture(a: (i32, i32, i32, i32)) present(a: &crate::codec::Frame, b: &[crate::codec::Rect], c: (usize, usize, usize, usize), d: (i32, i32, i32, i32))->bool
            draw_sheet(a: usize, b: crate::ui::Area, c: bool, d: crate::ui::Paint)->anyhow::Result<()> clear_sheet(a: usize) draw_ghost(a: crate::viewer::Image) move_ghost(a: i32, b: i32) hide_ghost()
            set_cursor(a: crate::viewer::Cursor, b: Option<crate::viewer::Image>, c: u32) lock()->crate::viewer::Lock unlock(a: Option<(f64, f64)>) window(a: crate::viewer::Do) grab_keys(a: bool) copy(a: String));
    };
    ($t:ty, $($name:ident($($arg:ident: $kind:ty),*) $(-> $out:ty)?)*) => {
        impl crate::viewer::Window for $t {
            $(fn $name(&mut self, $($arg: $kind),*) $(-> $out)? { <$t>::$name(self, $($arg),*) })*
        }
    };
}
pub(crate) use is_window;

pub struct App<D> {
    pub client: Arc<Client>,
    pub desk: D,
    /// The free mouse is asked for: movements go to the other computer, the pointer here stays put.
    pub lock_on: bool,
    /// The desktop has confirmed it. Until then, and whenever it takes it back, positions count.
    pub locked: bool,
    /// When it was asked for, until the desktop has answered or the user was told that it did not.
    lock_asked: Option<Instant>,
    /// It was switched on by hand just now, so a desktop that cannot do it should say so.
    asked_free: bool,
    /// When movements last went to the other computer.
    nudged: Instant,
    /// Pushing against the edge of the other desktop: since when, how far, and the last time.
    push: Option<(Instant, f64, Instant)>,
    /// The mouse was let go at an edge and is not taken again right away.
    let_go: Option<Instant>,
    /// The other computer's pointer on the picture, in its pixels, when it is on it.
    there: Option<(i32, i32)>,
    /// Ctrl+Alt gave the mouse back; a click on the picture hands it over again.
    mouse_here: bool,
    /// Ctrl+Alt is down and nothing else was pressed since.
    armed: bool,
    /// Movement not sent yet, in the other computer's pixels.
    nudge: (f64, f64),
    /// Where a picture larger than the window is looked at, 0 to 1.
    look_at: (f64, f64),

    /// Size of the picture that the window is ready for.
    picture: Option<(usize, usize)>,
    /// Changed areas not yet handed to the window.
    pub damage: Vec<Rect>,
    pub redraw: bool,

    pub configured: bool,
    /// Window size, scale or picture size changed.
    pub relayout: bool,
    pub closed: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub window: (i32, i32),
    /// Pixels per logical unit, in 1/120.
    pub scale: u32,
    /// Where the picture is in the window, in logical units.
    shown: (i32, i32, i32, i32),
    /// The part of the picture that is visible, in its own pixels.
    crop: (usize, usize, usize, usize),
    /// The crop moved, so the picture must be placed again.
    moved_crop: bool,

    sheets: [Sheet; 4],
    info: Info,
    pub prefs: Prefs,
    options_open: bool,
    scroll: f32,
    options_height: f32,
    stage: Stage,
    stage_since: Instant,
    typed: String,
    /// The tabs are out over a full-screen picture.
    pub controls: bool,
    controls_until: Instant,
    /// Since when the pointer rests at the top edge, or is away from the tabs.
    edge_since: Option<Instant>,
    away_since: Option<Instant>,
    last_press: Option<Instant>,
    note: Option<(String, Instant)>,

    pub cursor_now: Cursor,
    /// The other computer's pointer is drawn, as its own mouse is moving on this screen.
    ghost_on: bool,
    shape: Option<(usize, usize, i32, i32, Vec<u32>)>,
    /// The pointer is over this window.
    pub inside: bool,
    pub mouse: (f64, f64),
    local_move: Instant,
    at: Option<(u16, u16)>,
    /// Buttons held down on the other computer.
    pressed: u8,
    pub pressed_here: Option<Action>,
    pub wheel: (f64, f64),
    pub wheel120: (i32, i32),

    pub focus: bool,
    pub mods: [bool; 6],
    /// Per second, and milliseconds before the first.
    pub repeat: (i32, i32),
    pub held: Option<(u32, Instant)>,

    pub to_copy: Option<String>,
    /// Text that both computers have already.
    pub last_clip: Arc<std::sync::Mutex<String>>,
}

/// Opens the computer `target`, or the one used last. `address` skips the search.
pub fn run(target: Option<net::Id>, address: Option<String>) -> Result<()> {
    std::fs::create_dir_all(net::data_dir())?;
    // The web page talks to the agent. It starts with the desktop; this covers the first run.
    let _ = crate::start_background();
    // A second click on the same device must not start a second viewer.
    let id = target.or_else(|| net::devices().first().map(|p| p.id)).unwrap_or_default();
    let name = if address.is_some() { "address".into() } else { net::hex(&id[..4]) };
    let lock = File::create(net::data_dir().join(format!("viewer-{name}.lock")))?;
    if lock.try_lock().is_err() {
        desk::raise(&name);
        return Ok(());
    }
    desk::show(target, address, &name).inspect_err(|e| notify(&format!("Could not open. {e:#}")))
}

/// Neighbouring tiles become one area, so the compositor gets a short list.
pub fn merge(rects: &[Rect]) -> Vec<Rect> {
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

/// Resizes smoothly, and separates the colours from the opacity again as Windows wants them.
pub fn scaled(i: &Image, w: usize, h: usize) -> Vec<u32> {
    let at = |x: usize, y: usize, s: u32| (i.px[y.min(i.h - 1) * i.w + x.min(i.w - 1)] >> s & 255) as f32;
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let place = |v: usize, to: usize, from: usize| ((v as f32 + 0.5) * from as f32 / to as f32 - 0.5).max(0.0);
            let (fx, fy) = (place(x, w, i.w), place(y, h, i.h));
            let (x0, y0, tx, ty) = (fx as usize, fy as usize, fx.fract(), fy.fract());
            let c = |s: u32| (at(x0, y0, s) * (1.0 - tx) + at(x0 + 1, y0, s) * tx) * (1.0 - ty) + (at(x0, y0 + 1, s) * (1.0 - tx) + at(x0 + 1, y0 + 1, s) * tx) * ty;
            let a = c(24);
            let part = |s: u32| if a < 0.5 { 0 } else { ((c(s) * 255.0 / a).round() as u32).min(255) << s };
            out.push((a.round() as u32) << 24 | part(16) | part(8) | part(0));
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

impl<D: Window> App<D> {
    pub fn new(client: Arc<Client>, desk: D, prefs: Prefs) -> Self {
        client.audio.store(prefs.sound, Relaxed);
        let now = Instant::now();
        App {
            client,
            desk,
            lock_on: false,
            locked: false,
            lock_asked: None,
            asked_free: false,
            nudged: now,
            push: None,
            let_go: None,
            there: None,
            mouse_here: false,
            armed: false,
            nudge: (0.0, 0.0),
            look_at: (0.0, 0.0),
            picture: None,
            damage: vec![],
            redraw: true,
            configured: false,
            relayout: true,
            closed: false,
            fullscreen: false,
            maximized: false,
            window: (1280, 800),
            scale: 120,
            shown: (0, 0, 1, 1),
            crop: (0, 0, 1, 1),
            moved_crop: false,
            sheets: Default::default(),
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
            cursor_now: Cursor::Unset,
            ghost_on: false,
            shape: None,
            inside: false,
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
            to_copy: None,
            last_clip: Arc::default(),
        }
    }

    pub fn live(&self) -> bool {
        self.stage == Stage::Live
    }

    /// Whether a copied text should go to the other computer, and marks it as sent.
    pub fn is_news(last: &std::sync::Mutex<String>, text: &str) -> bool {
        let mut last = last.lock().unwrap();
        let new = !text.is_empty() && *last != text;
        if new {
            *last = text.into();
        }
        new
    }

    pub fn next_wakeup(&self) -> Duration {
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

    pub fn say(&mut self, text: impl Into<String>, secs: u64) {
        self.note = Some((text.into(), Instant::now() + Duration::from_secs(secs)));
    }

    pub fn unsay(&mut self) {
        self.note = None;
    }

    /// Brings window, pointer and clipboard in line with what arrived from the other computer.
    pub fn update(&mut self) -> Result<()> {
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
            if v.seen && self.picture != Some((v.frame.w, v.frame.h)) {
                self.desk.picture(v.frame.w, v.frame.h)?;
                self.picture = Some((v.frame.w, v.frame.h));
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
            // The position is where the image starts.
            let hot = self.shape.as_ref().map_or((0, 0), |s| (s.2, s.3));
            self.there = on.then_some((x + hot.0, y + hot.1));
            if on && self.locked {
                self.follow(x as f64 / v.frame.w as f64, y as f64 / v.frame.h as f64);
            }
            let moved_here = !self.locked && self.inside && self.local_move.elapsed() < Duration::from_millis(400);
            self.place_ghost(on && !moved_here && self.live(), x, y);
        }
        let ack = if self.damage.is_empty() || !self.configured { v.ack.take() } else { None };
        drop(v);
        if self.configured {
            for i in 0..self.sheets.len() {
                self.draw_sheet(i)?;
            }
        }
        self.set_cursor();
        self.desk.finish()?;
        // Acknowledged once handed over: a slow display here slows the other computer, not the picture.
        if let Some(id) = ack {
            client.send(to_host::ACK, &id.to_le_bytes());
        }
        if self.focus {
            if let Some(t) = self.to_copy.take() {
                *self.last_clip.lock().unwrap() = t.clone();
                self.desk.copy(t);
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
    pub fn tell_about_tabs(&mut self) {
        if self.live() && self.fullscreen && !self.prefs.keep_tabs && !self.prefs.told {
            self.prefs.told = true;
            self.save_prefs();
            self.say("Rest the pointer at the top edge to get the tabs back", 5);
        }
    }

    /// In full screen the tabs come when the pointer rests at the top edge, so that passing by on
    /// the way to a browser tab of the other computer does not bring them up.
    fn update_controls(&mut self) {
        let now = Instant::now();
        let y = self.mouse.1;
        let hidden = self.fullscreen && self.live() && !self.controls;
        // The free mouse rests there when the other pointer does, moved from here and not over there.
        let at_edge = if self.locked { self.there.is_some_and(|t| t.1 <= 1) && (self.edge_since.is_some() || self.nudged.elapsed() < Duration::from_millis(400)) } else { y < 2.0 };
        let rests = hidden && self.inside && self.pressed == 0 && at_edge && !self.prefs.keep_tabs;
        self.edge_since = rests.then(|| self.edge_since.unwrap_or(now));
        if self.edge_since.is_some_and(|t| now - t > Duration::from_millis(350)) {
            if self.locked {
                self.let_go_at(self.here().map(|(x, _)| (x, 10.0)));
            }
            (self.controls, self.edge_since, self.away_since) = (true, None, None);
        }
        if self.controls {
            let near = self.options_open || self.inside && y < ui::STRIP_HEIGHT as f64 + 32.0;
            self.away_since = (!near).then(|| self.away_since.unwrap_or(now));
            if now > self.controls_until && self.away_since.is_some_and(|t| now - t > Duration::from_millis(600)) {
                self.controls = false;
            }
        }
    }

    // ------------------------------------------------------------ drawing

    /// Sizes the window and puts the picture in it: pixel for pixel when it matches the panel,
    /// else as large as fits.
    pub fn layout(&mut self) -> Result<()> {
        self.desk.size(self.window, self.scale)?;
        self.place_picture();
        self.redraw = true;
        self.shape_changed();
        self.desk.commit();
        Ok(())
    }

    /// Height of the strip where it has a place of its own, so that it covers nothing.
    fn top(&self) -> i32 {
        if !self.fullscreen || self.prefs.keep_tabs && self.live() { ui::STRIP_HEIGHT as i32 } else { 0 }
    }

    fn place_picture(&mut self) {
        let Some((w, h)) = self.picture else { return };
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
            // One pixel of the other computer on one pixel here. What does not fit follows the pointer.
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
        self.desk.place_picture(self.shown);
        self.moved_crop |= self.crop != before;
    }

    fn present(&mut self, f: &crate::codec::Frame) {
        if self.redraw {
            self.damage = vec![Rect { x: 0, y: 0, w: f.w, h: f.h }];
        }
        self.moved_crop = false;
        self.damage = merge(&std::mem::take(&mut self.damage));
        if self.desk.present(f, &self.damage, self.crop, self.shown) {
            self.damage.clear();
            self.redraw = false;
        }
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
                    free_mouse: !p.mouse_stays,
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
                self.desk.clear_sheet(i);
            }
            return Ok(());
        };
        let hover = self.under_pointer().filter(|(s, _)| *s == i && self.inside && self.pressed == 0).map(|(_, a)| a);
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
        let moved = self.sheets[i].drawn.as_ref().is_none_or(|(.., a, _)| (a.x, a.y) != (place.x, place.y));
        self.desk.draw_sheet(i, area(place.x, place.y, place.w, place.h + extra), moved, p)?;
        (self.sheets[i].drawn, self.sheets[i].hits) = (want, hits);
        Ok(())
    }

    // ------------------------------------------------------------ pointer

    /// Viewer units per PC pixel.
    fn ratio(&self) -> f64 {
        self.shown.2 as f64 / self.crop.2.max(1) as f64
    }

    /// The other computer's pointer as it should look here.
    fn image(&self) -> Option<Image> {
        let (w, h, hx, hy, px) = self.shape.as_ref()?;
        let k = self.ratio();
        let px = px
            .iter()
            .map(|&p| {
                let a = p >> 24;
                let c = |s: u32| ((p >> s & 255) * a + 127) / 255 << s;
                a << 24 | c(16) | c(8) | c(0)
            })
            .collect();
        let size = (((*w as f64 * k).round() as i32).max(1), ((*h as f64 * k).round() as i32).max(1));
        Some(Image { w: *w, h: *h, px, size, hot: ((*hx as f64 * k).round() as i32, (*hy as f64 * k).round() as i32) })
    }

    fn shape_changed(&mut self) {
        if self.ghost_on {
            if let Some(i) = self.image() {
                self.desk.draw_ghost(i);
            }
        }
        if self.cursor_now == Cursor::Remote {
            self.cursor_now = Cursor::Unset;
        }
    }

    /// Whether the pointer is on the interface rather than on the picture.
    pub fn over_interface(&self) -> bool {
        !self.live() || !self.locked && self.pressed == 0 && self.sheet_at(self.mouse.0 as f32, self.mouse.1 as f32).is_some()
    }

    fn set_cursor(&mut self) {
        if !self.inside {
            return;
        }
        let want = match () {
            _ if self.over_interface() || self.shape.is_none() || self.edge().is_some() => Cursor::Arrow,
            _ if self.ghost_on || self.locked => Cursor::Hidden,
            _ => Cursor::Remote,
        };
        if want == self.cursor_now {
            return;
        }
        let image = if want == Cursor::Remote { self.image() } else { None };
        self.desk.set_cursor(want, image, self.scale);
        self.cursor_now = want;
    }

    /// Shows the other computer's pointer as part of the picture, or hands over to the viewer's own.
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
        self.desk.move_ghost(self.shown.0 + gx, self.shown.1 + gy);
        if !std::mem::replace(&mut self.ghost_on, true) {
            if let Some(i) = self.image() {
                self.desk.draw_ghost(i);
            }
        }
        self.desk.commit();
    }

    fn ghost_off(&mut self) {
        if std::mem::replace(&mut self.ghost_on, false) {
            self.desk.hide_ghost();
        }
    }

    /// Keeps the part around the pointer in view when the picture is larger than the window.
    fn follow(&mut self, x: f64, y: f64) {
        self.look_at = (x, y);
        if !self.prefs.fit {
            self.place_picture();
            if self.moved_crop {
                self.desk.commit();
            }
        }
    }

    /// Hands the mouse to the other computer or takes it back, as the option and the situation ask.
    fn update_lock(&mut self) {
        let want = !self.prefs.mouse_stays && self.live() && !self.mouse_here && self.let_go.is_none_or(|t| t.elapsed() > Duration::from_millis(400)) && !self.options_open && self.focus && self.inside && (self.lock_on || !self.over_interface() && self.edge().is_none());
        if want && !self.lock_on {
            match self.desk.lock() {
                Lock::Unsupported => {
                    self.prefs.mouse_stays = true;
                    if self.asked_free {
                        self.say("This desktop does not support the free mouse", 4);
                    }
                }
                Lock::Later => {}
                Lock::Asked => (self.lock_on, self.lock_asked) = (true, Some(Instant::now())),
                Lock::Done => {
                    self.lock_on = true;
                    self.set_free();
                }
            }
        } else if want && self.lock_asked.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
            self.lock_asked = None;
            if self.asked_free {
                self.say("This desktop does not let the mouse go free", 4);
            }
        } else if !want && self.lock_on {
            self.end_lock();
        }
    }

    pub fn end_lock(&mut self) {
        self.unlock_at(if self.locked { self.here() } else { None });
    }

    /// The mouse is this desktop's again, and goes on from where the other pointer was.
    fn unlock_at(&mut self, at: Option<(f64, f64)>) {
        if std::mem::take(&mut self.lock_on) {
            self.desk.unlock(at);
            if let Some(at) = at {
                self.mouse = at;
            }
        }
        (self.locked, self.lock_asked, self.nudge, self.push) = (false, None, (0.0, 0.0), None);
    }

    fn let_go_at(&mut self, at: Option<(f64, f64)>) {
        self.unlock_at(at);
        self.let_go = Some(Instant::now());
    }

    /// Where the other computer's pointer is in this window.
    fn here(&self) -> Option<(f64, f64)> {
        let ((x, y), k) = (self.there?, self.ratio());
        let on = |v: i32, first: usize, start: i32, len: i32| start as f64 + ((v as f64 - first as f64) * k).clamp(0.0, len as f64 - 1.0);
        Some((on(x, self.crop.0, self.shown.0, self.shown.2), on(y, self.crop.1, self.shown.1, self.shown.3)))
    }

    /// In a window, pushing on where the other desktop ends leaves the picture, for the taskbar or
    /// another monitor. Full screen keeps the mouse, and its top edge has the tabs.
    fn push_out(&mut self, dx: f64, dy: f64) {
        let now = Instant::now();
        let (Some((x, y)), Some((w, h))) = (self.there, self.picture) else {
            self.push = None;
            return;
        };
        let (w, h) = (w as i32, h as i32);
        let out = if y <= 0 && dy < 0.0 {
            Some((-dy, (0.0, -8.0)))
        } else if x <= 0 && dx < 0.0 {
            Some((-dx, (-f64::INFINITY, 0.0)))
        } else if x >= w - 1 && dx > 0.0 {
            Some((dx, (f64::INFINITY, 0.0)))
        } else if y >= h - 1 && dy > 0.0 {
            Some((dy, (0.0, f64::INFINITY)))
        } else {
            None
        };
        let Some((by, to)) = out.filter(|_| self.pressed == 0 && (!self.fullscreen || self.prefs.keep_tabs && y <= 0)) else {
            self.push = None;
            return;
        };
        let (since, far, _) = self.push.filter(|p| now - p.2 < Duration::from_millis(250)).unwrap_or((now, 0.0, now));
        self.push = Some((since, far + by, now));
        if far + by > 60.0 && now - since > Duration::from_millis(200) {
            let at = self.here().map(|(x, y)| ((x + to.0).clamp(2.0, self.window.0 as f64 - 3.0), (y + to.1).clamp(2.0, self.window.1 as f64 - 3.0)));
            self.let_go_at(at);
        }
    }

    /// The desktop lets go of the pointer: from here on its movements count, not its place.
    pub fn set_free(&mut self) {
        (self.locked, self.lock_asked) = (true, None);
        self.controls = false;
        self.nudge = (0.0, 0.0);
        if !std::mem::replace(&mut self.prefs.told_free, true) {
            self.save_prefs();
            self.say("Ctrl+Alt brings the mouse back here", 3);
        }
    }

    /// The free mouse moved, in logical units.
    pub fn moved_by(&mut self, dx: f64, dy: f64) {
        if self.locked {
            let k = self.ratio().max(0.01);
            self.nudge = (self.nudge.0 + dx / k, self.nudge.1 + dy / k);
            self.nudged = Instant::now();
            self.push_out(dx, dy);
        }
    }

    fn send_nudge(&mut self) {
        let (x, y) = (self.nudge.0.trunc().clamp(-30000.0, 30000.0), self.nudge.1.trunc().clamp(-30000.0, 30000.0));
        if (x, y) != (0.0, 0.0) {
            self.nudge = (self.nudge.0 - x, self.nudge.1 - y);
            self.client.send(to_host::NUDGE, &[(x as i16).to_le_bytes(), (y as i16).to_le_bytes()].concat());
        }
    }

    pub fn moved(&mut self, x: f64, y: f64) {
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

    pub fn pointer_frame(&mut self) {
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
    fn edge(&self) -> Option<Edge> {
        self.edge_at(self.mouse.0, self.mouse.1)
    }

    pub fn edge_at(&self, x: f64, y: f64) -> Option<Edge> {
        if self.fullscreen || self.maximized || self.pressed > 0 {
            return None;
        }
        let (w, h) = self.window;
        let (l, r, t, b) = (x < 6.0, x > w as f64 - 6.0, y < 4.0, y > h as f64 - 6.0);
        Some(match (l, r, t, b) {
            (true, _, true, _) => Edge::TopLeft,
            (_, true, true, _) => Edge::TopRight,
            (true, _, _, true) => Edge::BottomLeft,
            (_, true, _, true) => Edge::BottomRight,
            (true, ..) => Edge::Left,
            (_, true, ..) => Edge::Right,
            (_, _, true, _) => Edge::Top,
            (_, _, _, true) => Edge::Bottom,
            _ => return None,
        })
    }

    pub fn button(&mut self, b: u8, down: bool) {
        self.armed = false;
        self.pointer_frame();
        if down && b == 0 {
            if let Some(e) = self.edge() {
                self.desk.window(Do::Resize(e));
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
                        self.desk.window(Do::Move);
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
                self.say("Choose the files in the window that opens on the other computer", 4);
            }
            Action::Minimize => self.desk.window(Do::Minimize),
            Action::Maximize => self.desk.window(Do::Maximize(!self.maximized)),
            Action::Options => {
                self.options_open = !self.options_open;
                self.scroll = 0.0;
            }
            Action::Full => {
                self.prefs.full = !self.fullscreen;
                self.desk.window(Do::Full(self.prefs.full));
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
                self.say(if self.prefs.system_keys { "In full screen, Alt+Tab goes to the other computer" } else { "Alt+Tab stays on this computer" }, 2);
                self.save_prefs();
            }
            Action::FreeMouse => {
                self.prefs.mouse_stays = !self.prefs.mouse_stays;
                self.asked_free = true;
                self.mouse_here = false;
                self.save_prefs();
            }
            Action::Attention => {
                self.held = None;
                self.client.send(to_host::ATTENTION, &[]);
                self.options_open = false;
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
        std::thread::spawn(move || match desk::choose_files("Send files to the other computer") {
            Some(f) => client.drop_files(f.into_iter().map(Into::into).collect()),
            None => client.note("Drop files on the picture to send them".into()),
        });
    }

    // ------------------------------------------------------------ keyboard

    /// System shortcuts go to the other computer only in full screen, where nothing of this desktop is in view.
    pub fn grab_shortcuts(&mut self) {
        self.desk.grab_keys(self.fullscreen && self.live() && self.prefs.system_keys);
    }

    pub fn key(&mut self, k: u32, down: bool) {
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
            if !std::mem::replace(&mut self.prefs.told_back, true) {
                self.save_prefs();
                self.say("Click the picture to hand the mouse over again", 3);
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
            // Keys meant for the other computer may still arrive just after the screen was taken over.
            28 | 96 if self.stage_since.elapsed() > Duration::from_secs(1) => self.act(Action::Go),
            1 if matches!(self.stage, Stage::Finding(_) | Stage::Connecting(..) | Stage::Waking(_) | Stage::Pin(..) | Stage::Pairing | Stage::LetIn | Stage::Refused(_)) => self.closed = true,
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

    pub fn repeat_key(&mut self) {
        if let Some((k, at)) = self.held {
            let now = Instant::now();
            if now >= at {
                self.send_key(k, true);
                self.held = Some((k, now + Duration::from_micros(1_000_000 / self.repeat.0.max(1) as u64)));
            }
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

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
