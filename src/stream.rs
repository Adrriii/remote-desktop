//! The host engine: admits viewers, streams the picture, passes input on. What a machine can
//! actually do sits behind `Machine`, so the same engine runs on Windows and in the Linux tests.
use crate::client::picture_hash;
use crate::codec::{Frame, TILE, encode_exact, encode_jpeg, is_photo};
use crate::health;
use crate::net::{self, Door, Inbox, Outbox, both, to_host, to_viewer};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::collections::{HashSet, VecDeque};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Screen {
    /// Stays the same when other screens come and go.
    pub id: String,
    /// What the monitor calls itself; may be empty.
    pub name: String,
    pub is_main: bool,
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
}

/// Pointer image: 0xAARRGGBB, not premultiplied.
#[derive(Clone, Default, PartialEq)]
pub struct Shape {
    pub w: usize,
    pub h: usize,
    pub hot_x: i32,
    pub hot_y: i32,
    pub px: Vec<u32>,
}

#[derive(Clone, Default)]
pub struct Pointer {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub shape: Shape,
}

/// The latest state of a captured screen.
pub struct Shot {
    pub cur: Frame,
    /// Tiles whose content changed since the flag was last cleared.
    pub changed: Vec<bool>,
    pub pointer: Pointer,
    pub shape_changed: bool,
    /// False until the first full picture has arrived.
    pub ready: bool,
}

impl Shot {
    pub fn new(w: usize, h: usize) -> Self {
        let cur = Frame::new(w, h);
        Shot { changed: vec![true; cur.tiles()], cur, pointer: Pointer::default(), shape_changed: false, ready: false }
    }
}

#[derive(PartialEq, Debug)]
pub enum Got {
    Nothing,
    Update,
    /// Resolution change, screen removed or secure desktop: open the capture again.
    Lost,
}

pub trait Source {
    fn next(&mut self, wait_ms: u32) -> Result<Got>;
    fn shot(&mut self) -> &mut Shot;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// Pixel on the machine's whole desktop.
    Move(i32, i32),
    /// Distance from wherever the pointer is, onto any screen.
    Nudge(i32, i32),
    /// 0 left, 1 right, 2 middle, 3 back, 4 forward.
    Button(u8, bool),
    /// 1/120 notches, right and up positive.
    Wheel(i32, i32),
    /// Linux key code.
    Key(u16, bool),
}

pub trait Machine: Send + Sync + 'static {
    /// Every screen that is switched on, in any order.
    fn screens(&self) -> Result<Vec<Screen>>;
    /// Position and size of every screen; asked every second to notice changes, so it must be quick.
    fn layout(&self) -> Vec<[i32; 4]>;
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>>;
    /// Lets the person choose files to send to the viewer.
    fn pick_files(&self);
    fn input(&self, i: Input);
    /// Ctrl+Alt+Del, which some systems keep from ordinary programs.
    fn attention(&self) {
        for down in [true, false] {
            for k in [29, 56, 111] {
                self.input(Input::Key(k, down));
            }
        }
    }
    /// Whether somebody is signed in here to receive files.
    fn takes_files(&self) -> bool {
        true
    }
    fn set_clipboard(&self, text: &str);
    /// Sends clipboard changes for as long as the session lives.
    fn watch_clipboard(&self, s: &Session);
    /// Sends sound while the session wants it.
    fn sound(&self, s: &Session);
    fn log(&self, text: &str);
    /// Who is connected now, for the tray icon.
    fn connected(&self, name: Option<&str>);
    fn received(&self, file: &std::path::Path);
}

struct Acks {
    waiting: VecDeque<(u32, usize, Instant)>,
    /// Only over the internet, see `Far`.
    far: Option<Far>,
    /// Bytes per second the link has shown it can carry.
    rate: f64,
    /// Capture to shown on the viewer, in milliseconds.
    delay: Vec<f64>,
}

/// Over the internet a frame takes a while to arrive and be confirmed even when there is room for
/// more. So several are on their way at once: as much as the link carries in the time that takes.
struct Far {
    /// Shortest time from sending to confirmation in this and the last stretch of time.
    base: [f64; 2],
    since: Instant,
    /// Until then one frame at a time, to see how long the way takes when nothing waits on it.
    alone: Instant,
    /// Bytes confirmed so far, and when the last were.
    done: usize,
    at: Instant,
    /// `done` and `at` when each waiting frame was sent, and whether the link was kept busy then.
    marks: VecDeque<(u32, usize, Instant, bool)>,
}

impl Far {
    fn new() -> Self {
        Far { base: [f64::MAX; 2], since: Instant::now(), alone: Instant::now(), done: 0, at: Instant::now(), marks: VecDeque::new() }
    }
    fn round_trip(&self) -> f64 {
        let b = self.base[0].min(self.base[1]);
        if b == f64::MAX { 0.1 } else { b }
    }
}

impl Acks {
    fn on_the_way(&self) -> usize {
        self.waiting.iter().map(|w| w.1).sum()
    }
    /// Whether the link has no room for another frame right now.
    fn full(&self) -> bool {
        match &self.far {
            // Never more than two frames on their way: newer content replaces what is still waiting
            // here, so a slow moment costs frames, not delay.
            None => self.waiting.len() >= 2,
            Some(f) if Instant::now() < f.alone => !self.waiting.is_empty(),
            Some(f) => self.waiting.len() >= 2 && (self.on_the_way() as f64 > self.rate * (f.round_trip() + 0.02) || self.waiting.len() >= 40),
        }
    }
    fn sent(&mut self, frame: u32, size: usize, now: Instant) {
        let busy = self.on_the_way() + size;
        self.waiting.push_back((frame, size, now));
        if let Some(f) = &mut self.far {
            if busy == size {
                f.at = now;
            }
            f.marks.push_back((frame, f.done, f.at, busy as f64 > self.rate * f.round_trip() * 0.8));
        }
    }
    fn confirmed(&mut self, frame: u32, size: usize, took: f64, now: Instant) {
        let Some(f) = &mut self.far else { return };
        if now - f.since > Duration::from_secs(20) {
            f.alone = now + Duration::from_secs_f64((f.round_trip() * 3.0).min(0.5));
            (f.base, f.since) = ([took, f.base[0]], now);
        }
        f.base[0] = f.base[0].min(took);
        f.done += size;
        while f.marks.front().is_some_and(|m| m.0 != frame) {
            f.marks.pop_front();
        }
        if let Some((_, done, at, busy)) = f.marks.pop_front() {
            // What arrived while this frame was on its way tells how much fits.
            let seen = (f.done - done) as f64 / (now - at).as_secs_f64().max(f.round_trip()).max(0.001);
            if seen > self.rate {
                self.rate = self.rate * 0.5 + seen * 0.5;
            } else if busy {
                // Far too much at the start costs seconds, so that is corrected at once.
                let new = if took > f.round_trip() * 2.0 + 0.1 { 0.4 } else { 0.1 };
                self.rate = self.rate * (1.0 - new) + seen * new;
            }
            if busy && took > f.round_trip() + 0.05 {
                // It piles up somewhere on the way: send less than arrives until that is gone.
                self.rate = self.rate.min((self.rate * 0.95).max(seen * 0.8));
            } else {
                // Asks for a little more now and then, or it would never notice that there is room.
                self.rate *= 1.004;
            }
            self.rate = self.rate.clamp(4e4, 100e6);
        }
        f.at = now;
    }
}

pub struct Session {
    pub name: String,
    pub id: net::Id,
    stop: AtomicBool,
    pub out: Arc<Outbox>,
    sock: net::Link,
    acks: Mutex<Acks>,
    want: AtomicUsize,
    refresh: AtomicBool,
    since: Instant,
    pub audio: AtomicBool,
    /// Position and size of the shown screen on the machine's desktop.
    area: Mutex<(i32, i32, i32, i32)>,
    wifi: Arc<crate::wifi::Watch>,
}

impl Session {
    pub fn end(&self) {
        self.stop.store(true, Relaxed);
        self.out.close();
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
    /// Sent away from this computer: the viewer stays disconnected until asked back.
    pub fn dismiss(&self) {
        self.out.urgent(to_viewer::TAKEN, vec![]);
        std::thread::sleep(Duration::from_millis(100));
        self.end();
    }
    pub fn live(&self) -> bool {
        !self.stop.load(Relaxed)
    }
}

/// All screens in one picture, laid out as on the machine's desktop.
pub const ALL: u8 = 255;
static CURRENT: Mutex<Option<Arc<Session>>> = Mutex::new(None);
/// Assumed link speed until measured, in bytes per second.
pub static START_RATE: AtomicUsize = AtomicUsize::new(60_000_000);
const START_RATE_FAR: f64 = 1.5e6;

pub fn current() -> Option<Arc<Session>> {
    CURRENT.lock().unwrap().clone().filter(|s| s.live())
}

pub fn serve(listener: TcpListener, door: Door, machine: Arc<dyn Machine>) -> Result<()> {
    let door = Arc::new(door);
    let busy = Arc::new(AtomicUsize::new(0));
    for s in listener.incoming() {
        let Ok(s) = s else { continue };
        if !s.peer_addr().is_ok_and(|a| net::is_local(a.ip())) || busy.load(Relaxed) >= 16 {
            continue;
        }
        let (door, busy, machine) = (door.clone(), busy.clone(), machine.clone());
        busy.fetch_add(1, Relaxed);
        std::thread::spawn(move || {
            let from = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            let m = &machine;
            match door.admit(s) {
                Ok(Some((net::VIEW, peer, tx, rx, s))) => {
                    m.log(&format!("{} connected from {from}", peer.name));
                    let r = view(&peer, tx, rx, s, m);
                    m.log(&format!("{} left{}", peer.name, r.err().map(|e| format!(": {e:#}")).unwrap_or_default()));
                    let now = current();
                    m.connected(now.as_ref().map(|s| s.name.as_str()));
                }
                Ok(Some((_, _, tx, rx, s))) => {
                    if let Err(e) = files(tx, rx, s, &**m) {
                        m.log(&format!("files from {from}: {e:#}"));
                    }
                }
                Ok(None) => {}
                Err(e) => m.log(&format!("connection from {from}: {e:#}")),
            }
            busy.fetch_sub(1, Relaxed);
        });
    }
    Ok(())
}

fn files(mut tx: net::Tx, mut rx: net::Rx, s: net::Link, m: &dyn Machine) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut inbox = Inbox::default();
    loop {
        let Ok((kind, b)) = rx.recv() else { return Ok(()) };
        if !m.takes_files() {
            return tx.send(both::FILE_END, b"Nobody is signed in there to receive files.");
        }
        match inbox.take(kind, &b) {
            Ok(None) => {}
            Ok(Some(p)) => {
                m.received(&p);
                tx.send(both::FILE_END, &[])?;
            }
            Err(e) => {
                tx.send(both::FILE_END, e.to_string().as_bytes())?;
                return Err(e);
            }
        }
    }
}

fn view(peer: &net::Peer, mut tx: net::Tx, mut rx: net::Rx, sock: net::Link, m: &Arc<dyn Machine>) -> Result<()> {
    sock.set_read_timeout(Some(Duration::from_millis(2500)))?;
    let far = sock.peer_addr().is_ok_and(crate::far::is_far);
    let rate = if far { START_RATE_FAR } else { START_RATE.load(Relaxed) as f64 };
    let s = Arc::new(Session {
        name: peer.name.clone(),
        id: peer.id,
        stop: AtomicBool::new(false),
        out: Arc::default(),
        wifi: crate::wifi::Watch::new(sock.peer_addr().ok()),
        sock,
        acks: Mutex::new(Acks { waiting: VecDeque::new(), far: far.then(Far::new), rate, delay: vec![] }),
        want: AtomicUsize::new(0),
        refresh: AtomicBool::new(false),
        since: Instant::now(),
        audio: AtomicBool::new(false),
        area: Mutex::new((0, 0, 1, 1)),
    });
    // The newest viewer wins, so a viewer that lost its link gets straight back in.
    let old = CURRENT.lock().unwrap().replace(s.clone());
    if let Some(old) = old.filter(|o| o.live()) {
        if old.id != s.id {
            // Told why, so the two do not keep taking the screen from each other.
            old.out.urgent(to_viewer::TAKEN, s.name.clone().into_bytes());
            std::thread::sleep(Duration::from_millis(100));
        }
        old.end();
    }
    m.connected(Some(&s.name));
    s.out.urgent(both::VERSION, crate::update::VERSION.into());
    s.out.urgent(to_viewer::ADDRESSES, crate::wake::my_places().into_bytes());
    let spawn = |f: fn(&Session, &dyn Machine)| {
        let (s, m) = (s.clone(), m.clone());
        std::thread::spawn(move || f(&s, &*m))
    };
    health::write(&format!("{} connected, {}, version {}", s.name, if far { "over the internet" } else { "in the same network" }, crate::update::VERSION));
    let mut threads = vec![spawn(video), spawn(watch_over), spawn(|s, m| m.sound(s)), spawn(outgoing_files), spawn(|s, m| m.watch_clipboard(s))];
    {
        let s = s.clone();
        threads.push(std::thread::spawn(move || {
            let _ = s.out.run(&mut tx);
            s.end();
        }));
    }
    let r = input(&s, &mut rx, &**m);
    let unseen = s.acks.lock().unwrap().waiting.front().map_or(0, |w| w.2.elapsed().as_millis());
    let why = r.as_ref().err().map_or("ended here".into(), |e| format!("{e:#}"));
    health::write(&format!("{} gone: {why}; oldest unseen picture {unseen} ms; {}{}", s.name, s.out.health.summary(), s.wifi.summary()));
    s.end();
    for t in threads {
        let _ = t.join();
    }
    r
}

/// Times the network once a second, and notes what was slow.
fn watch_over(s: &Session, _: &dyn Machine) {
    let mut told = Instant::now();
    while s.live() {
        s.out.urgent(both::ECHO, (s.since.elapsed().as_millis() as u64).to_le_bytes().to_vec());
        for _ in 0..10 {
            if s.live() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        for t in s.wifi.notes() {
            health::write(&t);
        }
        if let Some(t) = s.out.health.felt() {
            health::write(&(t + &s.wifi.summary()));
        }
        if told.elapsed() > health::EVERY {
            told = Instant::now();
            health::write(&(s.out.health.summary() + &s.wifi.summary()));
        }
    }
}

// ---------------------------------------------------------------- picture

fn video(s: &Session, m: &dyn Machine) {
    m.log("picture started");
    let mut told = String::new();
    let mut before = Vec::new();
    while s.live() {
        if let Err(e) = stream(s, m, &mut before) {
            let e = format!("{e:#}");
            if told != e {
                m.log(&format!("picture: {e}"));
                s.out.urgent(to_viewer::STATUS, e.clone().into_bytes());
                told = e;
            }
            std::thread::sleep(Duration::from_millis(300));
        } else {
            told.clear();
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// The main screen first, then the others from left to right.
fn arrange(mut all: Vec<Screen>) -> Vec<Screen> {
    all.sort_by_key(|s| (!s.is_main, s.x, s.y));
    all.truncate(32);
    all
}

/// Monitor names, told apart when two are the same model.
fn names(all: &[Screen]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for (i, s) in all.iter().enumerate() {
        let name: String = s.name.chars().filter(|c| !c.is_control()).take(30).collect();
        let name = if name.trim().is_empty() { format!("Display {}", i + 1) } else { name.trim().to_owned() };
        let same = all[..i].iter().filter(|o| o.name == s.name).count();
        v.push(if same > 0 && !s.name.trim().is_empty() { format!("{name} ({})", same + 1) } else { name });
    }
    v
}

/// What to show now that the screens were `before` and are `now`: the same one if it is still
/// there, else the main one.
fn settle(want: usize, before: &[Screen], now: &[Screen]) -> usize {
    if want == ALL as usize && now.len() > 1 {
        return want;
    }
    match before.get(want) {
        Some(b) => now.iter().position(|s| s.id == b.id).unwrap_or(0),
        None if want < now.len() => want,
        None => 0,
    }
}

/// Several screens as one picture. Gaps between screens of different sizes stay black.
struct Together {
    parts: Vec<(Box<dyn Source>, usize, usize)>,
    shot: Shot,
    /// The screen the pointer was last seen on.
    holder: usize,
}

impl Together {
    fn open(all: &[Screen], m: &dyn Machine) -> Result<Self> {
        let (left, top) = (all.iter().map(|s| s.x).min().unwrap_or(0), all.iter().map(|s| s.y).min().unwrap_or(0));
        let (mut parts, mut w, mut h) = (Vec::new(), 1, 1);
        for s in all {
            let (x, y) = ((s.x - left) as usize, (s.y - top) as usize);
            parts.push((m.open(s)?, x, y));
            (w, h) = (w.max(x + s.w), h.max(y + s.h));
        }
        ensure!(w <= net::MAX_SIDE && h <= net::MAX_SIDE && w * h <= net::MAX_PIXELS, "All screens together are too large to show. Choose one of them.");
        Ok(Together { parts, shot: Shot::new(w, h), holder: 0 })
    }
}

impl Source for Together {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        let (mut got, wait) = (Got::Nothing, (wait_ms / self.parts.len() as u32).max(1));
        for (i, (part, left, top)) in self.parts.iter_mut().enumerate() {
            match part.next(wait)? {
                Got::Lost => return Ok(Got::Lost),
                Got::Nothing => continue,
                Got::Update => got = Got::Update,
            }
            let p = part.shot();
            for t in (0..p.changed.len()).filter(|&t| p.changed[t] && p.ready) {
                let r = p.cur.tile_rect(t);
                let (x, y) = (r.x + *left, r.y + *top);
                for row in 0..r.h {
                    let from = (r.y + row) * p.cur.w + r.x;
                    let to = (y + row) * self.shot.cur.w + x;
                    self.shot.cur.px[to..to + r.w].copy_from_slice(&p.cur.px[from..from + r.w]);
                }
                let cols = self.shot.cur.cols();
                for ty in y / TILE..(y + r.h).div_ceil(TILE) {
                    self.shot.changed[ty * cols + x / TILE..ty * cols + (x + r.w).div_ceil(TILE)].fill(true);
                }
            }
            if p.ready {
                p.changed.fill(false);
            }
            if p.pointer.visible {
                self.holder = i;
                (self.shot.pointer.x, self.shot.pointer.y) = (p.pointer.x + *left as i32, p.pointer.y + *top as i32);
            }
            if i == self.holder {
                self.shot.pointer.visible = p.pointer.visible;
                if p.pointer.shape != self.shot.pointer.shape && p.pointer.shape.w > 0 {
                    self.shot.pointer.shape = p.pointer.shape.clone();
                    self.shot.shape_changed = true;
                }
            }
        }
        self.shot.ready = self.parts.iter_mut().all(|(p, ..)| p.shot().ready);
        Ok(got)
    }
}

/// A whole picture as it would be sent, for measuring.
#[cfg(all(feature = "dev", windows))]
pub fn pack_all(f: &Frame) -> usize {
    (0..f.tiles()).collect::<Vec<_>>().par_chunks(8).map(|g| encode_exact(f, g, false).len()).sum()
}

/// Streams what is asked for until that, or the screens themselves, change.
fn stream(s: &Session, m: &dyn Machine, before: &mut Vec<Screen>) -> Result<()> {
    let layout = m.layout();
    let all = arrange(m.screens()?);
    ensure!(!all.is_empty(), "That computer has no screen switched on right now.");
    let asked = s.want.load(Relaxed);
    let want = settle(asked, before, &all);
    // Unless something else was asked for in the meantime.
    let _ = s.want.compare_exchange(asked, want, Relaxed, Relaxed);
    *before = all.clone();
    let protected = "That computer is showing a protected screen, such as an administrator prompt or the lock screen.\nTo open these too, click Turn on under \u{201c}This device\u{201d} on its own page, once.";
    let opened = if want == ALL as usize { Together::open(&all, m).map(|t| Box::new(t) as Box<dyn Source>) } else { m.open(&all[want]) };
    // Elsewhere there are other reasons, which they say themselves.
    let mut source = if cfg!(windows) { opened.context(protected)? } else { opened? };
    let (w, h) = (source.shot().cur.w, source.shot().cur.h);
    let (x, y) = if want == ALL as usize { (all.iter().map(|s| s.x).min().unwrap_or(0), all.iter().map(|s| s.y).min().unwrap_or(0)) } else { (all[want].x, all[want].y) };
    *s.area.lock().unwrap() = (x, y, w as i32, h as i32);
    let mut hello = Vec::new();
    hello.extend_from_slice(&(w as u16).to_le_bytes());
    hello.extend_from_slice(&(h as u16).to_le_bytes());
    hello.push(want as u8);
    let names: Vec<String> = names(&all).iter().zip(&all).map(|(n, s)| format!("{n}\t{} × {}", s.w, s.h)).collect();
    hello.extend_from_slice(names.join("\n").as_bytes());
    {
        let mut a = s.acks.lock().unwrap();
        a.waiting.clear();
        if let Some(f) = &mut a.far {
            f.marks.clear();
        }
    }
    s.out.video(to_viewer::HELLO, hello);

    let tiles = source.shot().cur.tiles();
    let cols = source.shot().cur.cols();
    let mut soft = vec![false; tiles]; // shown as JPEG, exact version still to come
    let mut sent_at = vec![Instant::now(); tiles];
    let over_internet = s.acks.lock().unwrap().far.is_some();
    let (mut frame, mut quality) = (0u32, if over_internet { 60u8 } else { 90 });
    let mut pointer = (false, i32::MIN, 0);
    let (mut unchecked, mut checked_at, mut looked_at) = (true, Instant::now(), Instant::now());
    let (mut stats_at, mut frames, mut bytes, mut soft_frames) = (Instant::now(), 0u32, 0usize, 0u32);

    while s.live() && s.want.load(Relaxed) == want {
        let refining = soft.contains(&true);
        let pending = source.shot().changed.contains(&true);
        let (wait, asked) = (if pending || refining { 1 } else { 8 }, Instant::now());
        if source.next(wait)? == Got::Lost {
            return Ok(());
        }
        let now = Instant::now();
        s.out.health.took("fetch", (now - asked).saturating_sub(Duration::from_millis(wait as u64)));
        if now - looked_at > Duration::from_secs(1) {
            looked_at = now;
            if m.layout() != layout {
                return Ok(());
            }
        }
        let shot = source.shot();
        if !shot.ready {
            continue;
        }
        if s.refresh.swap(false, Relaxed) {
            shot.changed.fill(true);
        }
        if std::mem::take(&mut shot.shape_changed) && shot.pointer.shape.w > 0 {
            let p = &shot.pointer.shape;
            let mut b = Vec::with_capacity(8 + p.px.len() * 4);
            for v in [p.w as i32, p.h as i32, p.hot_x, p.hot_y] {
                b.extend_from_slice(&(v as u16).to_le_bytes());
            }
            b.extend(p.px.iter().flat_map(|p| p.to_le_bytes()));
            s.out.urgent(to_viewer::SHAPE, b);
        }
        let p = (shot.pointer.visible, shot.pointer.x, shot.pointer.y);
        if p != pointer {
            pointer = p;
            s.out.urgent(to_viewer::POINTER, [&[p.0 as u8][..], &p.1.to_le_bytes(), &p.2.to_le_bytes()].concat());
        }

        let (waiting, rate, full, far) = {
            let a = s.acks.lock().unwrap();
            (a.waiting.len(), a.rate, a.full(), a.far.is_some())
        };
        if now - stats_at > Duration::from_secs(1) {
            let d = std::mem::take(&mut s.acks.lock().unwrap().delay);
            let secs = (now - stats_at).as_secs_f64();
            let (avg, max) = (d.iter().sum::<f64>() / d.len().max(1) as f64, d.iter().cloned().fold(0.0, f64::max));
            // frames/s, MB/s, average and worst delay in ms, link MB/s
            let t = format!("{:.0} {:.1} {avg:.1} {max:.0} {:.0} {soft_frames}", frames as f64 / secs, bytes as f64 / 1e6 / secs, rate / 1e6);
            s.out.urgent(to_viewer::STATS, t.into_bytes());
            (stats_at, frames, bytes, soft_frames) = (now, 0, 0, 0);
        }
        if full {
            continue;
        }
        let changed: Vec<usize> = (0..tiles).filter(|&i| shot.changed[i]).collect();
        // What the link carries in about one 60 Hz frame, or one of 30 Hz over the internet.
        let budget = (rate * if far { 0.03 } else { 0.014 }) as usize;
        let mut groups: Vec<Vec<u8>>;
        if !changed.is_empty() {
            let f = &shot.cur;
            let kinds: Vec<bool> = changed.par_iter().with_min_len(8).map(|&i| is_photo(f, i)).collect();
            let pick = |photo: bool| -> Vec<usize> { changed.iter().zip(&kinds).filter(|(_, k)| **k == photo).map(|(i, _)| *i).collect() };
            let (flat, photos) = (pick(false), pick(true));
            groups = flat.par_chunks(8).map(|g| encode_exact(f, g, far)).collect();
            let exact: Vec<Vec<u8>> = photos.par_chunks(8).map(|g| encode_exact(f, g, far)).collect();
            let total: usize = groups.iter().chain(&exact).map(Vec::len).sum();
            for &i in &changed {
                soft[i] = false;
                sent_at[i] = now;
            }
            if total <= budget || photos.is_empty() {
                groups.extend(exact);
            } else {
                let mut runs: Vec<(usize, usize)> = Vec::new();
                for &i in &photos {
                    soft[i] = true;
                    match runs.last_mut() {
                        Some((a, n)) if *a + *n == i && i % cols != 0 && *n < 32 => *n += 1,
                        _ => runs.push((i, 1)),
                    }
                }
                groups.extend(runs.par_iter().map(|&(a, n)| encode_jpeg(f, a, n, quality)).collect::<Result<Vec<_>>>()?);
                soft_frames += 1;
                let size: usize = groups.iter().map(Vec::len).sum();
                quality = if far && size > budget * 5 / 4 {
                    quality.saturating_sub(if size > budget * 2 { 15 } else { 5 }).max(25)
                } else if !far && size > budget * 2 {
                    quality.saturating_sub(5).max(50)
                } else {
                    (quality + 1).min(90)
                };
            }
            shot.changed.fill(false);
            unchecked = true;
        } else if refining && (waiting == 0 || far) {
            // Areas that stopped moving get their exact pixels, a frame's worth at a time.
            let still: Vec<usize> = (0..tiles).filter(|&i| soft[i] && now - sent_at[i] > Duration::from_millis(80)).take((budget / 9000).max(4)).collect();
            if still.is_empty() {
                continue;
            }
            groups = still.par_chunks(8).map(|g| encode_exact(&shot.cur, g, far)).collect();
            for i in still {
                soft[i] = false;
            }
        } else {
            if unchecked && !refining && waiting == 0 && now - checked_at > Duration::from_secs(1) {
                (unchecked, checked_at) = (false, now);
                s.out.video(to_viewer::CHECK, picture_hash(&shot.cur).to_le_bytes().to_vec());
            }
            continue;
        }
        s.out.health.took("pack", now.elapsed());
        let size = groups.iter().map(Vec::len).sum();
        frame = frame.wrapping_add(1);
        s.acks.lock().unwrap().sent(frame, size, now);
        for g in groups {
            s.out.video(to_viewer::TILES, g);
        }
        s.out.video(to_viewer::FRAME, frame.to_le_bytes().to_vec());
        frames += 1;
        bytes += size;
    }
    Ok(())
}

fn acknowledge(s: &Session, id: u32) {
    let mut a = s.acks.lock().unwrap();
    // Frames from before a screen change are no longer in the list.
    let Some(at) = a.waiting.iter().position(|w| w.0 == id) else { return };
    let (_, size, sent) = a.waiting[at];
    // A viewer that was busy confirms only the newest of several.
    let all: usize = a.waiting.drain(..=at).map(|w| w.1).sum();
    let took = sent.elapsed().as_secs_f64().max(0.0005);
    a.delay.push(took * 1000.0);
    s.out.health.took("seen", sent.elapsed());
    if a.far.is_some() {
        a.confirmed(id, all, took, Instant::now());
        return;
    }
    // Small frames say little about capacity.
    if size > 100_000 {
        a.rate = (a.rate * 0.7 + size as f64 / took * 0.3).clamp(2e6, 500e6);
    } else if took < 0.010 {
        a.rate = (a.rate * 1.01).min(60e6f64.max(a.rate));
    }
}

// ---------------------------------------------------------------- from the viewer

fn input(s: &Session, rx: &mut net::Rx, m: &dyn Machine) -> Result<()> {
    let mut held: HashSet<(bool, u16)> = HashSet::new();
    let mut inbox = Inbox::default();
    // Lines of notes it may still send, so that it cannot fill the disk: two a second, or many at once.
    let (mut lines, mut told) = (30.0f32, Instant::now());
    let r = loop {
        let (kind, b) = match rx.recv() {
            Ok(x) => x,
            Err(e) => break if s.live() { Err(e) } else { Ok(()) },
        };
        let n = |i: usize| b.get(i..i + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
        match (kind, b.len()) {
            (to_host::ACK, 4) => acknowledge(s, u32::from_le_bytes(b[..].try_into()?)),
            (to_host::REFRESH, _) => s.refresh.store(true, Relaxed),
            (to_host::SCREEN, 1) => s.want.store(b[0] as usize, Relaxed),
            (to_host::AUDIO, 1) => s.audio.store(b[0] != 0, Relaxed),
            (to_host::MOVE, 4) => {
                let (x, y, w, h) = *s.area.lock().unwrap();
                m.input(Input::Move(x + (n(0) as i32).min(w - 1), y + (n(2) as i32).min(h - 1)));
            }
            (to_host::NUDGE, 4) => m.input(Input::Nudge(n(0) as i16 as i32, n(2) as i16 as i32)),
            (to_host::BUTTON, 2) if b[0] < 5 => {
                let down = b[1] != 0;
                // Only what went down here comes up here. Held keys go down again to repeat.
                if hold(&mut held, (true, b[0] as u16), down) {
                    m.input(Input::Button(b[0], down));
                }
            }
            (to_host::WHEEL, 4) => m.input(Input::Wheel(n(0) as i16 as i32, n(2) as i16 as i32)),
            (to_host::KEY, 3) => {
                let down = b[2] != 0;
                if hold(&mut held, (false, n(0)), down) {
                    m.input(Input::Key(n(0), down));
                }
            }
            (to_host::RELEASE, _) => release(&mut held, m),
            (to_host::ATTENTION, _) => {
                release(&mut held, m);
                m.attention();
            }
            (to_host::PICK, _) => m.pick_files(),
            (both::ECHO, 8) => {
                let sent = Duration::from_millis(u64::from_le_bytes(b[..].try_into()?));
                s.out.health.took("network", s.since.elapsed().saturating_sub(sent));
            }
            (both::HEALTH, _) => {
                lines = (lines + told.elapsed().as_secs_f32() * 2.0).min(30.0);
                told = Instant::now();
                if lines < 1.0 {
                    continue;
                }
                lines -= 1.0;
                health::write(&format!("  {}: {}", s.name, health::clean(&b)));
            }
            (both::VERSION, _) => crate::update::heard_of(&String::from_utf8_lossy(&b)),
            (both::CLIPBOARD, _) => m.set_clipboard(&String::from_utf8_lossy(&b)),
            (both::FILE_BEGIN, _) if !m.takes_files() => s.out.urgent(to_viewer::NOTE, "Nobody is signed in there to receive files.".into()),
            (both::FILE_DATA | both::FILE_END, _) if !m.takes_files() => {}
            (both::FILE_BEGIN | both::FILE_DATA | both::FILE_END, _) => match inbox.take(kind, &b) {
                Ok(Some(p)) => {
                    m.received(&p);
                    s.out.urgent(to_viewer::NOTE, format!("Sent {}", p.file_name().unwrap_or_default().to_string_lossy()).into_bytes());
                }
                Ok(None) => {}
                Err(e) => {
                    m.log(&format!("file: {e:#}"));
                    if kind != both::FILE_DATA {
                        s.out.urgent(to_viewer::NOTE, format!("Could not send the file: {e}").into_bytes());
                    }
                }
            },
            _ => {}
        }
    };
    release(&mut held, m);
    r
}

/// Keeps track of what is down. False for a release of something that never went down.
fn hold(held: &mut HashSet<(bool, u16)>, what: (bool, u16), down: bool) -> bool {
    if down {
        held.insert(what);
        true
    } else {
        held.remove(&what)
    }
}

/// Nothing stays pressed on the other computer when the viewer leaves or loses the link.
fn release(held: &mut HashSet<(bool, u16)>, m: &dyn Machine) {
    for (is_button, c) in held.drain() {
        m.input(if is_button { Input::Button(c as u8, false) } else { Input::Key(c, false) });
    }
}

// ---------------------------------------------------------------- files to the viewer

/// Leaves a list of files for the running host, which sends them to the connected viewer.
pub fn queue_files(paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "Choose at least one file.");
    let dir = net::data_dir().join("outbox");
    std::fs::create_dir_all(&dir)?;
    let mut list = String::new();
    for p in paths {
        let p = std::fs::canonicalize(p).with_context(|| format!("Cannot find {p}"))?;
        ensure!(p.is_file(), "{} is a folder. Send single files, or a zip.", p.display());
        list += &format!("{}\n", p.display());
    }
    let tmp = dir.join(format!("{:016x}.tmp", rand::random::<u64>()));
    std::fs::write(&tmp, list)?;
    std::fs::rename(&tmp, tmp.with_extension("list"))?;
    Ok(())
}

fn outgoing_files(s: &Session, m: &dyn Machine) {
    let dir = net::data_dir().join("outbox");
    while s.live() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if e.path().extension().is_none_or(|x| x != "list") {
                continue;
            }
            let list = std::fs::read_to_string(e.path()).unwrap_or_default();
            let _ = std::fs::remove_file(e.path());
            for p in list.lines() {
                let r = net::send_file(p.as_ref(), &mut |k, b| {
                    ensure!(s.out.file(k, b), "the other device disconnected");
                    Ok(())
                });
                m.log(&match r {
                    Ok(()) => format!("sent {p}"),
                    Err(e) => format!("could not send {p}: {e:#}"),
                });
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: &str, is_main: bool, x: i32, w: usize, h: usize) -> Screen {
        Screen { id: id.into(), name: String::new(), is_main, x, y: 0, w, h }
    }

    #[test]
    fn starts_on_the_main_screen_and_follows_changes() {
        let (l, m, r) = (screen("l", false, -800, 800, 600), screen("m", true, 0, 1000, 700), screen("r", false, 1000, 640, 480));
        let two = arrange(vec![r.clone(), m.clone()]);
        let three = arrange(vec![l.clone(), m.clone(), r.clone()]);
        assert_eq!(three.iter().map(|s| s.id.as_str()).collect::<String>(), "mlr");
        assert_eq!(settle(0, &[], &three), 0);
        // Still the right-hand screen after one appears on the left, and the main one once it is gone.
        assert_eq!(settle(1, &two, &three), 2);
        assert_eq!(settle(2, &three, &[m.clone(), l.clone()]), 0);
        assert_eq!(settle(ALL as usize, &three, &two), ALL as usize);
        assert_eq!(settle(ALL as usize, &two, &[m]), 0);
        assert_eq!(settle(9, &[], &two), 0);
    }

    #[test]
    fn screens_are_told_apart() {
        let mut v = vec![screen("a", true, 0, 1, 1), screen("b", false, 1, 1, 1), screen("c", false, 2, 1, 1)];
        (v[0].name, v[2].name) = ("U2720Q".into(), "U2720Q".into());
        assert_eq!(names(&v), ["U2720Q", "Display 2", "U2720Q (2)"]);
    }

    struct Still(Shot);
    impl Source for Still {
        fn shot(&mut self) -> &mut Shot {
            &mut self.0
        }
        fn next(&mut self, _: u32) -> Result<Got> {
            self.0.ready = true;
            Ok(Got::Update)
        }
    }

    #[test]
    fn all_screens_keep_their_places() {
        let part = |w, h, seed: u32| {
            let mut s = Shot::new(w, h);
            s.cur.px.iter_mut().enumerate().for_each(|(i, p)| *p = seed + i as u32);
            s
        };
        let (a, b) = (part(100, 90, 1_000_000), part(70, 130, 2_000_000));
        let (pa, pb) = (a.cur.px.clone(), b.cur.px.clone());
        let mut b = b;
        (b.pointer.visible, b.pointer.x, b.pointer.y) = (true, 5, 6);
        let mut t = Together { parts: vec![(Box::new(Still(a)), 70, 0), (Box::new(Still(b)), 0, 20)], shot: Shot::new(170, 150), holder: 0 };
        t.shot.changed.fill(false);
        assert_eq!(t.next(1).unwrap(), Got::Update);
        assert!(t.shot.ready);
        // The last tile is a gap that no screen covers.
        assert_eq!(t.shot.changed, [true, true, true, true, true, true, true, true, false]);
        assert_eq!((t.shot.pointer.visible, t.shot.pointer.x, t.shot.pointer.y), (true, 5, 26));
        for y in 0..150 {
            for x in 0..170 {
                let want = match (x, y) {
                    (70.., 0..90) => pa[y * 100 + x - 70],
                    (0..70, 20..) => pb[(y - 20) * 70 + x],
                    _ => 0,
                };
                assert_eq!(t.shot.cur.px[y * 170 + x], want, "{x},{y}");
            }
        }
        // One changed tile touches only the tiles it covers.
        t.shot.changed.fill(false);
        t.parts[1].0.shot().changed[0] = true;
        t.next(1).unwrap();
        assert_eq!(t.shot.changed, [true, false, false, true, false, false, false, false, false]);
    }
}
