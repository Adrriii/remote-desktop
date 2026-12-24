//! A Linux computer on X11, opened from another device. X11 lets programs of the person who is signed
//! in see the screens and use the mouse and keyboard, so nobody has to allow it there.
use crate::codec::{Rect, TILE};
use crate::linux;
use crate::net::{both, log};
use crate::stream::{Got, Input, Machine, Screen, Session, Shape, Shot, Source};
use crate::x::{self, Atoms, Clip, Conn, Shared};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, Rectangle, ScreenSaver};
use x11rb::protocol::{Event, damage, dpms, randr, screensaver, shm, xfixes, xproto, xtest};
use x11rb::{CURRENT_TIME, NONE};

/// Least time between two looks at a screen that keeps changing.
const PACE: Duration = Duration::from_millis(7);
/// Some graphics drivers do not report every change, so it also looks without being told.
const ANYWAY: Duration = Duration::from_millis(250);

pub struct Pc {
    conn: Conn,
    screen: xproto::Screen,
    atoms: Atoms,
    keys: Mutex<HashSet<u16>>,
    /// Parts of wheel notches.
    wheel: Mutex<(i32, i32)>,
    clip: Option<Arc<Clip>>,
    copied: Arc<Mutex<String>>,
    awake: AtomicBool,
}

impl Pc {
    pub fn new() -> Result<Self> {
        let (conn, screen) = x::connect()?;
        ensure!(x::is_true_color(&conn, &screen), "This display's colour depth is not supported yet; it needs 24 bits.");
        xtest::get_version(&*conn, 2, 2)?.reply().context("The display server lacks XTEST.")?;
        randr::query_version(&*conn, 1, 5)?.reply()?;
        xfixes::query_version(&*conn, 5, 0)?.reply()?;
        damage::query_version(&*conn, 1, 1)?.reply()?;
        let atoms = Atoms::new(&*conn)?.reply()?;
        let clip = Clip::start().inspect_err(|e| log(&format!("clipboard: {e:#}"))).ok();
        // When the person signs out, this goes too: the next session starts its own.
        let (end, _) = x::connect()?;
        std::thread::spawn(move || {
            while end.wait_for_event().is_ok() {}
            log("the session is over");
            std::process::exit(0);
        });
        Ok(Pc { conn, screen, atoms, keys: Mutex::default(), wheel: Mutex::default(), clip, copied: Arc::default(), awake: AtomicBool::new(false) })
    }

    fn fake(&self, kind: u8, detail: u8, (x, y): (i32, i32)) {
        let c = &*self.conn;
        let r = xtest::fake_input(c, kind, detail, CURRENT_TIME, self.screen.root, x as i16, y as i16, 0).and_then(|_| c.flush());
        if let Err(e) = r {
            log(&format!("input: {e}"));
        }
    }

    fn click(&self, button: u8, down: bool) {
        self.fake(if down { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT }, button, (0, 0));
    }

    fn monitors(&self) -> Result<Vec<randr::MonitorInfo>> {
        Ok(randr::get_monitors(&*self.conn, self.screen.root, true)?.reply()?.monitors.into_iter().filter(|m| m.width > 0 && m.height > 0).collect())
    }

    /// What the monitor calls itself, or else its connector.
    fn name(&self, m: &randr::MonitorInfo) -> (String, String) {
        let connector = self.conn.get_atom_name(m.name).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).into_owned()).unwrap_or_default();
        let edid = m.outputs.first().and_then(|o| randr::get_output_property(&*self.conn, *o, self.atoms.EDID, AtomEnum::ANY, 0, 128, false, false).ok()?.reply().ok()).map(|r| r.data).unwrap_or_default();
        (product(&edid).unwrap_or_else(|| connector.clone()), connector)
    }

    /// Keeps the screens on while somebody is connected, and switches them on for the start.
    fn stay_awake(&self, on: bool) {
        if self.awake.swap(on, Relaxed) == on {
            return;
        }
        let c = &*self.conn;
        let _ = screensaver::suspend(c, on as u32);
        if on {
            let _ = c.force_screen_saver(ScreenSaver::RESET);
            // Refused where screens are never switched off, which is fine too.
            if dpms::info(c).ok().and_then(|r| r.reply().ok()).is_some_and(|i| i.state) {
                let _ = dpms::force_level(c, dpms::DPMSMode::ON);
            }
        }
        let _ = c.flush();
    }
}

/// The product name in a monitor's description of itself.
pub fn product(edid: &[u8]) -> Option<String> {
    let d = edid.get(54..126)?.chunks_exact(18).find(|d| d[..4] == [0, 0, 0, 0xfc])?;
    let s: String = d[5..].iter().take_while(|&&b| b != b'\n').map(|&b| b as char).collect();
    Some(s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl Machine for Pc {
    fn screens(&self) -> Result<Vec<Screen>> {
        let all = self.monitors()?;
        let main = all.iter().position(|m| m.primary).unwrap_or(0);
        Ok(all.iter().enumerate().map(|(i, m)| {
            let (name, id) = self.name(m);
            Screen { id, name, is_main: i == main, x: m.x as i32, y: m.y as i32, w: m.width as usize, h: m.height as usize }
        }).collect())
    }
    fn layout(&self) -> Vec<[i32; 4]> {
        self.monitors().unwrap_or_default().iter().map(|m| [m.x as i32, m.y as i32, m.width as i32, m.height as i32]).collect()
    }
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>> {
        Ok(Box::new(Grab::new(s)?))
    }
    fn pick_files(&self) {
        linux::pick_files();
    }
    fn input(&self, i: Input) {
        match i {
            Input::Move(x, y) => self.fake(xproto::MOTION_NOTIFY_EVENT, 0, (x, y)),
            Input::Nudge(x, y) => self.fake(xproto::MOTION_NOTIFY_EVENT, 1, (x, y)),
            Input::Button(b, down) => self.click([1, 3, 2, 8, 9][b.min(4) as usize], down),
            Input::Wheel(x, y) => {
                let mut left = self.wheel.lock().unwrap();
                let (all_x, all_y) = (left.0 + x, left.1 + y);
                *left = (all_x % 120, all_y % 120);
                for (notches, more, less) in [(all_y / 120, 4, 5), (all_x / 120, 7, 6)] {
                    for _ in 0..notches.abs() {
                        let b = if notches > 0 { more } else { less };
                        self.click(b, true);
                        self.click(b, false);
                    }
                }
            }
            // The display server repeats held keys by itself.
            Input::Key(k, down) => {
                let mut held = self.keys.lock().unwrap();
                if k <= 247 && if down { held.insert(k) } else { held.remove(&k) } {
                    self.fake(if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT }, k as u8 + 8, (0, 0));
                }
            }
        }
    }
    fn set_clipboard(&self, text: &str) {
        *self.copied.lock().unwrap() = text.into();
        if let Some(Err(e)) = self.clip.as_ref().map(|c| c.copy(text)) {
            log(&format!("clipboard: {e:#}"));
        }
    }
    fn watch_clipboard(&self, s: &Session) {
        if let Some(c) = &self.clip {
            watch_clip(c, &self.copied, s);
        }
    }
    fn sound(&self, s: &Session) {
        linux::sound_while(s);
    }
    fn log(&self, text: &str) {
        log(text);
    }
    fn connected(&self, name: Option<&str>) {
        self.stay_awake(name.is_some());
    }
    fn received(&self, file: &std::path::Path) {
        linux::received(file);
    }
}

/// Sends what is copied for as long as the session lives.
pub fn watch_clip(c: &Clip, copied: &Arc<Mutex<String>>, s: &Session) {
    let (out, last, since) = (s.out.clone(), copied.clone(), Instant::now());
    c.when_copied(move |t| {
        let mut last = last.lock().unwrap();
        if *last != t {
            // What was copied before the viewer connected stays where it is.
            if since.elapsed() > Duration::from_millis(700) {
                out.urgent(both::CLIPBOARD, t.clone().into_bytes());
            }
            *last = t;
        }
    });
    while s.live() {
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------- the picture

/// Looks at one screen, with a connection of its own so that input never waits for a picture.
struct Grab {
    conn: Conn,
    root: xproto::Window,
    at: (i32, i32),
    /// The screen as it was when this began; anything else means starting again.
    monitor: [i32; 4],
    pixels: Shared,
    damage: damage::Damage,
    region: xfixes::Region,
    shot: Shot,
    hurt: bool,
    moved_shape: bool,
    hot: (i32, i32),
    looked: Instant,
}

impl Grab {
    fn new(s: &Screen) -> Result<Self> {
        let (conn, screen) = x::connect()?;
        let c = &*conn;
        damage::query_version(c, 1, 1)?.reply()?;
        xfixes::query_version(c, 5, 0)?.reply()?;
        randr::query_version(c, 1, 5)?.reply()?;
        let pixels = Shared::new(&conn, s.w * s.h).context("The display server does not share memory with programs.")?;
        let (d, region) = (c.generate_id()?, c.generate_id()?);
        damage::create(c, d, screen.root, damage::ReportLevel::NON_EMPTY)?.check()?;
        xfixes::create_region(c, region, &[])?;
        xfixes::select_cursor_input(c, screen.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
        randr::select_input(c, screen.root, randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE)?;
        c.flush()?;
        let monitor = [s.x, s.y, s.w as i32, s.h as i32];
        Ok(Grab { root: screen.root, at: (s.x, s.y), monitor, pixels, damage: d, region, shot: Shot::new(s.w, s.h), hurt: true, moved_shape: true, hot: (0, 0), looked: Instant::now(), conn })
    }

    /// The smallest area that holds everything reported, or None when that is all on other screens.
    fn reported(&self) -> Result<Option<Rect>> {
        let c = &*self.conn;
        damage::subtract(c, self.damage, NONE, self.region)?;
        let r = xfixes::fetch_region(c, self.region)?.reply()?;
        let (w, h) = (self.shot.cur.w as i32, self.shot.cur.h as i32);
        let on = |r: &Rectangle| {
            let (x0, y0) = ((r.x as i32 - self.at.0).max(0), (r.y as i32 - self.at.1).max(0));
            let (x1, y1) = ((r.x as i32 + r.width as i32 - self.at.0).min(w), (r.y as i32 + r.height as i32 - self.at.1).min(h));
            (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
        };
        let all = r.rectangles.iter().filter_map(on).reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)));
        Ok(all.map(|(x0, y0, x1, y1)| Rect { x: x0 as usize, y: y0 as usize, w: (x1 - x0) as usize, h: (y1 - y0) as usize }))
    }

    /// Fetches an area and marks the tiles in it that differ. True when any does.
    fn look(&mut self, r: Rect) -> Result<bool> {
        let (w, h) = (self.shot.cur.w, self.shot.cur.h);
        // Whole tiles, so that each is compared at once.
        let (x0, y0) = (r.x / TILE * TILE, r.y / TILE * TILE);
        let (x1, y1) = ((r.x + r.w).next_multiple_of(TILE).min(w), (r.y + r.h).next_multiple_of(TILE).min(h));
        let (rw, rh) = (x1 - x0, y1 - y0);
        shm::get_image(&*self.conn, self.root, (self.at.0 + x0 as i32) as i16, (self.at.1 + y0 as i32) as i16, rw as u16, rh as u16, !0, ImageFormat::Z_PIXMAP.into(), self.pixels.id, 0)?.reply()?;
        let cols = self.shot.cur.cols();
        let from = &self.pixels.pixels()[..rw * rh];
        let rows = self.shot.cur.px[y0 * w..y1 * w].par_chunks_mut(w * TILE).zip(self.shot.changed[y0 / TILE * cols..].par_chunks_mut(cols));
        let any = rows.zip(from.par_chunks(rw * TILE)).map(|((px, changed), from)| {
            let mut any = false;
            for (to, from) in px.chunks_mut(w).zip(from.chunks(rw)) {
                for ((to, from), changed) in to[x0..x1].chunks_mut(TILE).zip(from.chunks(TILE)).zip(&mut changed[x0 / TILE..]) {
                    let mut diff = 0;
                    for (d, s) in to.iter_mut().zip(from) {
                        let s = s & 0xff_ffff;
                        diff |= *d ^ s;
                        *d = s;
                    }
                    *changed |= diff != 0;
                    any |= diff != 0;
                }
            }
            any
        }).reduce(|| false, |a, b| a | b);
        self.shot.ready = true;
        Ok(any)
    }

    /// Where the pointer is, and what it looks like. True when either is new.
    fn point(&mut self) -> Result<bool> {
        let mut news = false;
        if std::mem::take(&mut self.moved_shape) {
            let i = xfixes::get_cursor_image(&*self.conn)?.reply()?;
            self.hot = (i.xhot as i32, i.yhot as i32);
            let shape = Shape { w: i.width as usize, h: i.height as usize, hot_x: self.hot.0, hot_y: self.hot.1, px: i.cursor_image.iter().map(|p| straight(*p)).collect() };
            if shape != self.shot.pointer.shape && shape.w * shape.h == shape.px.len() {
                (self.shot.pointer.shape, self.shot.shape_changed, news) = (shape, true, true);
            }
        }
        let p = self.conn.query_pointer(self.root)?.reply()?;
        let (x, y) = (p.root_x as i32 - self.at.0, p.root_y as i32 - self.at.1);
        let on = p.same_screen && x >= 0 && y >= 0 && x < self.shot.cur.w as i32 && y < self.shot.cur.h as i32;
        let now = (on, x - self.hot.0, y - self.hot.1);
        let o = &mut self.shot.pointer;
        news |= (o.visible, o.x, o.y) != now && (on || o.visible);
        (o.visible, o.x, o.y) = now;
        Ok(news)
    }
}

/// X11 pointers come multiplied by their opacity.
pub fn straight(p: u32) -> u32 {
    let a = p >> 24;
    if a == 0 {
        return 0;
    }
    let c = |s: u32| (((p >> s & 255) * 255 + a / 2) / a).min(255) << s;
    a << 24 | c(16) | c(8) | c(0)
}

impl Source for Grab {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        let end = Instant::now() + Duration::from_millis(wait_ms as u64);
        loop {
            while let Some(e) = self.conn.poll_for_event()? {
                match e {
                    Event::DamageNotify(_) => self.hurt = true,
                    Event::XfixesCursorNotify(_) => self.moved_shape = true,
                    Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                        let m = randr::get_monitors(&*self.conn, self.root, true)?.reply()?.monitors;
                        if !m.iter().any(|m| [m.x as i32, m.y as i32, m.width as i32, m.height as i32] == self.monitor) {
                            return Ok(Got::Lost);
                        }
                    }
                    _ => {}
                }
            }
            let mut news = self.point()?;
            let since = self.looked.elapsed();
            let whole = Rect { x: 0, y: 0, w: self.shot.cur.w, h: self.shot.cur.h };
            if !self.shot.ready || since > ANYWAY {
                if self.hurt {
                    self.reported()?;
                }
                (self.hurt, self.looked) = (false, Instant::now());
                let first = !self.shot.ready;
                news |= self.look(whole)? || first;
            } else if self.hurt && since > PACE {
                (self.hurt, self.looked) = (false, Instant::now());
                if let Some(r) = self.reported()? {
                    news |= self.look(r)?;
                }
            }
            if news {
                return Ok(Got::Update);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Got::Nothing);
            }
            self.conn.flush()?;
            // The pointer's place has to be asked for.
            x::wait(&self.conn, &[], left.min(Duration::from_millis(4)))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitors_tell_their_name() {
        let mut e = vec![0u8; 128];
        e[72..77].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        e[77..90].copy_from_slice(b"DELL U2720Q\n ");
        assert_eq!(product(&e).as_deref(), Some("DELL U2720Q"));
        assert_eq!(product(&[0; 128]), None);
        assert_eq!(product(&[]), None);
    }

    #[test]
    fn pointer_colours_are_separated() {
        assert_eq!((straight(0), straight(0xff12_3456), straight(0x8040_0080)), (0, 0xff12_3456, 0x8080_00ff));
    }
}
