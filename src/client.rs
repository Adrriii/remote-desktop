//! Viewer logic without any window: finds the other computer, pairs, stays connected, decodes the picture.
use crate::{account, agent, far};
use crate::codec::{Canvas, Frame, Rect, decode};
use crate::net::{self, Dialed, Inbox, Outbox, both, to_host, to_viewer};
use crate::stream::ALL;
use crate::ui::Stage;
use crate::wifi::Watch;
use anyhow::{Context, Result, anyhow, ensure};
use rayon::prelude::*;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Stats {
    pub fps: f32,
    pub mb_s: f32,
    pub delay_ms: f32,
    pub worst_ms: f32,
    pub link_mb_s: f32,
    pub motion: f32,
}

pub struct View {
    pub stage: Stage,
    /// A real picture has been shown, so states can be drawn over it.
    pub seen: bool,
    pub host: String,
    /// Name and size of each screen.
    pub screens: Vec<(String, String)>,
    pub screen: u8,
    /// Screen chosen here by name, asked for again after a reconnect.
    pub chosen: Option<String>,
    pub frame: Frame,
    /// Areas changed since the window last took them.
    pub damage: Vec<Rect>,
    /// Frame to acknowledge once shown.
    pub ack: Option<u32>,
    pub stats: Stats,
    pub note: Option<String>,
    pub pointer: (bool, i32, i32),
    pub pointer_new: bool,
    /// width, height, hot x, hot y, pixels
    pub shape: Option<(usize, usize, i32, i32, Vec<u32>)>,
    pub clipboard: Option<String>,
    /// Picture checks done, and how many failed.
    pub checks: (u32, u32),
}

impl View {
    fn index_of_chosen(&self) -> Option<u8> {
        let c = self.chosen.as_ref()?;
        if c.is_empty() { Some(ALL) } else { self.screens.iter().position(|s| s.0 == *c).map(|i| i as u8) }
    }
}

pub struct Client {
    pub view: Mutex<View>,
    pub out: Mutex<Arc<Outbox>>,
    pub audio: AtomicBool,
    pub wake: Box<dyn Fn() + Send + Sync>,
    /// Another device has the screen; stay away until asked back.
    pub paused: AtomicBool,
    /// The one PC to connect to, when a particular one was asked for.
    target: Option<net::Id>,
    /// Address typed by the person, tried before searching.
    address: Mutex<Option<String>>,
    /// Started for one address, so no other PC is opened in its place.
    only_address: AtomicBool,
    began: Instant,
    /// How the last connection ended, to tell the other computer once there is one again.
    ended: Mutex<Option<(String, Instant)>>,
    pin: Mutex<Option<String>>,
    pin_cv: Condvar,
    /// The connection that takes over from one that went silent.
    spare: Mutex<Option<Up>>,
    wifi: Mutex<Option<Arc<Watch>>>,
}

type Up = (net::Peer, net::Tx, net::Rx, net::Link);

/// Something comes at least every half second, so after this it looks for another way in.
const QUIET: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy)]
enum End {
    NotYet,
    /// Without being asked to.
    Lost(Instant),
    Wanted,
}

pub fn picture_hash(f: &Frame) -> u64 {
    // Parts are hashed in parallel, then combined in order.
    const START: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x100_0000_01b3;
    let parts: Vec<u64> = f.px.par_chunks(1 << 16).map(|c| c.iter().fold(START, |h, &p| (h ^ p as u64).wrapping_mul(PRIME))).collect();
    parts.iter().fold(START, |h, &p| (h ^ p).wrapping_mul(PRIME).rotate_left(17))
}

impl Client {
    pub fn new(target: Option<net::Id>, wake: Box<dyn Fn() + Send + Sync>) -> Arc<Self> {
        let known = net::devices().into_iter().find(|p| target.is_none_or(|t| t == p.id));
        Arc::new(Client {
            view: Mutex::new(View {
                stage: known.map_or(Stage::Finding(false), |p| Stage::Connecting(p.name, false)),
                seen: false,
                host: String::new(),
                screens: vec![],
                screen: 0,
                chosen: None,
                frame: Frame::new(1, 1),
                damage: vec![],
                ack: None,
                stats: Stats::default(),
                note: None,
                pointer: (false, 0, 0),
                pointer_new: false,
                shape: None,
                clipboard: None,
                checks: (0, 0),
            }),
            out: Mutex::default(),
            audio: AtomicBool::new(false),
            wake,
            paused: AtomicBool::new(false),
            target,
            address: Mutex::new(None),
            only_address: AtomicBool::new(false),
            began: Instant::now(),
            ended: Mutex::default(),
            pin: Mutex::new(None),
            pin_cv: Condvar::new(),
            spare: Mutex::default(),
            wifi: Mutex::default(),
        })
    }

    pub fn send(&self, kind: u8, body: &[u8]) {
        self.out.lock().unwrap().urgent(kind, body.to_vec());
    }

    /// Shows a screen of the other computer, or `ALL`.
    pub fn choose_screen(&self, i: u8) {
        let mut v = self.view.lock().unwrap();
        // Empty stands for all of them.
        v.chosen = if i == ALL { Some(String::new()) } else { v.screens.get(i as usize).map(|s| s.0.clone()) };
        drop(v);
        self.send(to_host::SCREEN, &[i]);
    }

    pub fn enter_pin(&self, pin: String) {
        *self.pin.lock().unwrap() = Some(pin);
        self.pin_cv.notify_all();
    }

    pub fn enter_address(&self, a: String) {
        *self.address.lock().unwrap() = Some(a);
        self.show_waiting(false);
    }

    fn show(&self, s: Stage) {
        let mut v = self.view.lock().unwrap();
        if v.stage != s {
            v.stage = s;
            drop(v);
            (self.wake)();
        }
    }

    pub fn note(&self, text: String) {
        self.view.lock().unwrap().note = Some(text);
        (self.wake)();
    }

    fn peers(&self) -> Vec<net::Peer> {
        let mut p = net::devices();
        p.retain(|p| self.target.is_none_or(|t| t == p.id));
        p
    }

    /// Searching, or reconnecting when a picture was already up.
    fn show_waiting(&self, slow: bool) {
        let known = self.peers().into_iter().next().map(|p| p.name);
        let s = {
            let v = self.view.lock().unwrap();
            match known {
                _ if v.seen => Stage::Lost(v.host.clone()),
                Some(name) if slow && self.can_wake() => Stage::Waking(name),
                Some(name) => Stage::Connecting(name, slow),
                None => Stage::Finding(slow),
            }
        };
        self.show(s);
    }

    /// Whether it may still wake up. Starting up from sleep takes some computers a minute.
    fn can_wake(&self) -> bool {
        self.began.elapsed() < Duration::from_secs(75) && self.peers().first().is_some_and(|p| crate::wake::is_known(&p.id))
    }

    /// Runs forever. `address` skips the search.
    pub fn run(self: &Arc<Self>, address: Option<String>) {
        if let Some(a) = &address {
            self.only_address.store(true, Relaxed);
            self.show(Stage::Connecting(a.clone(), false));
        }
        *self.address.lock().unwrap() = address;
        let mut wrong: Option<String> = None;
        let mut searching = Instant::now();
        let mut called: Option<Instant> = None;
        loop {
            while self.paused.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            match self.once(&mut wrong) {
                Ok(true) => {
                    searching = Instant::now();
                    continue;
                }
                Ok(false) => {}
                Err(e) => eprintln!("{e:#}"),
            }
            if !self.paused.load(Relaxed) {
                // It may be asleep. Not after that, as somebody may just have sent it to sleep.
                if searching.elapsed() < Duration::from_secs(90) && called.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                    called = Some(Instant::now());
                    if let Some(p) = self.peers().into_iter().next().filter(|_| !self.only_address.load(Relaxed)) {
                        std::thread::spawn(move || crate::wake::ask(&p.id));
                    }
                }
                self.show_waiting(searching.elapsed() > Duration::from_secs(6));
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }

    /// One attempt. True when something was reached, false when no PC was found.
    fn once(self: &Arc<Self>, wrong: &mut Option<String>) -> Result<bool> {
        let spare = self.spare.lock().unwrap().take();
        if let Some((peer, tx, rx, s)) = spare {
            self.session(tx, rx, s, &peer, false)?;
            return Ok(true);
        }
        let typed = self.address.lock().unwrap().clone();
        let mut unknown = None;
        let mut unsure = None;
        let near = candidates(&self.peers(), typed.as_deref()).into_iter().map(|(p, a)| (p, a, None)).collect();
        // If it is not here, over the internet. What answers here may also be another computer that
        // happens to have the same address on this network.
        for tries in [Some(near), None] {
            let tries: Vec<_> = match tries {
                Some(near) => near,
                None if typed.is_none() && unknown.is_none() => self.far_away(),
                None => vec![],
            };
            for (peer, addr, way) in tries {
                match net::connect(addr, net::VIEW, &peer.key) {
                    Ok(Dialed::Up(tx, rx, s)) => {
                        match way {
                            None => remember(&peer, addr)?,
                            Some(true) => self.note("The networks in between allow no direct connection, so this one goes through the server and may be slower.".into()),
                            Some(false) => {}
                        }
                        self.view.lock().unwrap().host = peer.name.clone();
                        self.session(tx, rx, s, &peer, way.is_some())?;
                        return Ok(true);
                    }
                    // Both are on the account's list, but that computer has not heard of it yet.
                    Ok(Dialed::NotPaired) if typed.is_none() && account::is_member(&peer.id) => {
                        unsure = Some(peer.name);
                    }
                    Ok(Dialed::NotPaired) => {
                        unknown = Some(addr);
                        break;
                    }
                    Err(e) => eprintln!("{addr}: {e:#}"),
                }
            }
        }
        if let Some(name) = unsure {
            self.show(Stage::Refused(format!("{name} does not know yet that this computer is in your account. It has to be online for that. Trying again in a moment.")));
            std::thread::sleep(Duration::from_secs(1));
            return Ok(true);
        }
        // A PC that forgot this computer pairs again; without any pairing the first PC found does.
        let addr = match (unknown, &typed) {
            (Some(a), _) => a,
            // It was open a moment ago, so it is only away.
            (None, Some(_)) if self.view.lock().unwrap().seen => return Ok(false),
            (None, Some(t)) => match resolve(t) {
                Ok(a) if TcpStream::connect_timeout(&a, Duration::from_millis(1500)).is_ok() => a,
                _ if self.only_address.load(Relaxed) => {
                    self.show(Stage::Refused(format!("Nothing answers at {t}. Trying again in a moment.")));
                    std::thread::sleep(Duration::from_secs(3));
                    return Ok(true);
                }
                _ => {
                    // The search goes on with what discovery can see.
                    *self.address.lock().unwrap() = None;
                    self.note(format!("Nothing answered at {t}"));
                    return Ok(false);
                }
            },
            (None, None) if self.peers().is_empty() => match net::discover(Duration::from_millis(700)).unwrap_or_default().iter().find(|(id, ..)| self.target.is_none_or(|t| t == *id)) {
                Some((.., a)) => *a,
                None => return Ok(false),
            },
            _ => return Ok(false),
        };
        self.pair(addr, wrong)?;
        Ok(true)
    }

    /// The way to the computer to open if it is on another network, and whether that goes through
    /// the server.
    fn far_away(&self) -> Vec<(net::Peer, SocketAddr, Option<bool>)> {
        let Some(p) = self.peers().into_iter().next().filter(|p| account::is_member(&p.id)) else { return vec![] };
        match agent::way(&p.id) {
            Ok((port, relayed)) => vec![(p, SocketAddr::from(([127, 0, 0, 1], port)), Some(relayed))],
            Err(e) => {
                eprintln!("{}: {e:#}", p.name);
                std::thread::sleep(Duration::from_secs(1));
                vec![]
            }
        }
    }

    fn pair(&self, addr: SocketAddr, wrong: &mut Option<String>) -> Result<()> {
        let (s, name) = match net::ask_pairing(addr) {
            Ok(Some(s)) => s,
            r => {
                self.show(match r {
                    Err(e) => {
                        eprintln!("{addr}: {e:#}");
                        Stage::Refused("That computer does not answer right now. Trying again in a moment.".into())
                    }
                    _ => Stage::LetIn,
                });
                std::thread::sleep(Duration::from_secs(3));
                return Ok(());
            }
        };
        *self.pin.lock().unwrap() = None;
        self.show(Stage::Pin(name, wrong.take()));
        let pin = {
            let g = self.pin.lock().unwrap();
            let (mut g, _) = self.pin_cv.wait_timeout_while(g, Duration::from_secs(110), |p| p.is_none()).unwrap();
            g.take()
        };
        let Some(pin) = pin else {
            *wrong = Some("That PIN has expired. The other computer shows a new one.".into());
            return Ok(());
        };
        self.show(Stage::Pairing);
        if let Err(e) = net::finish_pairing(s, &pin) {
            eprintln!("pairing: {e:#}");
            *wrong = Some("That PIN was not right. Check it and try again.".into());
        }
        Ok(())
    }

    /// Watches over a connection on the same network. When it goes silent, new ones are tried right away
    /// and several times a second: what was lost in a gap is only sent again after ever longer waits, so
    /// a new one often gets through first. The old one stays until a new one does.
    ///
    /// Wi-Fi that changes to another access point is back long before that silence is noticed, so then it
    /// does not wait for it.
    fn stand_by(&self, peer: &net::Peer, old: &net::Link, heard: &Mutex<Instant>, end: &Mutex<End>, out: &Outbox, wifi: &Watch) {
        let Ok(to) = old.peer_addr() else { return };
        let rejoined = || wifi.back().is_some_and(|at| at > *heard.lock().unwrap()) && !out.has_files();
        let quiet = || heard.lock().unwrap().elapsed() >= QUIET || rejoined();
        let (tx, rx) = mpsc::channel();
        let mut tried: Option<Instant> = None;
        loop {
            let lost = match *end.lock().unwrap() {
                End::Wanted => return,
                End::Lost(at) if at.elapsed() > Duration::from_secs(4) => return,
                End::Lost(_) => true,
                End::NotYet => false,
            };
            if !quiet() {
                if lost {
                    // It answered until the end, so this is not about the network.
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
                while rx.try_recv().is_ok() {}
                continue;
            }
            if tried.is_none_or(|t| t.elapsed() > Duration::from_millis(if rejoined() { 100 } else { 250 })) {
                tried = Some(Instant::now());
                let tx = tx.clone();
                std::thread::spawn(move || TcpStream::connect_timeout(&to, Duration::from_millis(1000)).map(|s| tx.send(s)));
            }
            let Ok(s) = rx.recv_timeout(Duration::from_millis(50)) else { continue };
            // There is a way again. The old one may have found it too, and then nothing has to start over.
            std::thread::sleep(Duration::from_millis(80));
            if !quiet() && !lost {
                continue;
            }
            if let Ok(Dialed::Up(tx, rx, s)) = net::enter(s, net::VIEW, &peer.key) {
                *self.spare.lock().unwrap() = Some((peer.clone(), tx, rx, s));
                let _ = old.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    }

    fn session(self: &Arc<Self>, mut tx: net::Tx, mut rx: net::Rx, sock: net::Link, peer: &net::Peer, far: bool) -> Result<()> {
        // The host pings every 500 ms, so silence means the link is gone.
        sock.set_read_timeout(Some(Duration::from_millis(2500)))?;
        let out = Arc::new(Outbox::default());
        *self.out.lock().unwrap() = out.clone();
        if self.audio.load(Relaxed) {
            out.urgent(to_host::AUDIO, vec![1]);
        }
        let writer = {
            let (out, sock) = (out.clone(), sock.clone());
            std::thread::spawn(move || {
                let _ = out.run(&mut tx);
                let _ = sock.shutdown(std::net::Shutdown::Both);
            })
        };
        let end = Arc::new(Mutex::new(End::NotYet));
        let heard = rx.heard.clone();
        let wifi = {
            let mut w = self.wifi.lock().unwrap();
            let new = Watch::renewed(w.take(), sock.peer_addr().ok());
            *w = Some(new.clone());
            new
        };
        let watch = (!far).then(|| {
            let (me, peer, sock, heard, end) = (self.clone(), peer.clone(), sock.clone(), heard.clone(), end.clone());
            let (out, wifi) = (out.clone(), wifi.clone());
            std::thread::spawn(move || me.stand_by(&peer, &sock, &heard, &end, &out, &wifi))
        });
        let last = self.ended.lock().unwrap().take();
        let last = last.map_or("first connection".into(), |(why, at)| format!("back after {} ms, had ended with: {why}", at.elapsed().as_millis()));
        out.urgent(both::HEALTH, format!("version {}, running for {} s, {last}", crate::update::VERSION, self.began.elapsed().as_secs()).into_bytes());
        let r = self.receive(&mut rx, &out, peer, &wifi);
        let at = Instant::now();
        let silent = heard.lock().unwrap().elapsed();
        out.health.took("silence", silent.saturating_sub(Duration::from_millis(500)));
        if r.is_err() {
            wifi.tell_again();
        }
        *end.lock().unwrap() = if r.is_ok() || self.paused.load(Relaxed) { End::Wanted } else { End::Lost(at) };
        out.close();
        let _ = sock.shutdown(std::net::Shutdown::Both);
        if let Some(w) = watch {
            if !w.is_finished() && silent > QUIET {
                self.show_waiting(false);
            }
            let _ = w.join();
        }
        let _ = writer.join();
        let taken = self.spare.lock().unwrap().is_some();
        let why = r.as_ref().err().map_or("closed".into(), |e| if taken { format!("silence for {} ms, and a new one took over", silent.as_millis()) } else { format!("{e:#}") });
        *self.ended.lock().unwrap() = Some((format!("{why}; {}{}", out.health.summary(), wifi.summary()), at));
        if taken { Ok(()) } else { r }
    }

    fn receive(&self, rx: &mut net::Rx, out: &Outbox, peer: &net::Peer, wifi: &Watch) -> Result<()> {
        let mut groups: Vec<Vec<u8>> = Vec::new();
        let mut inbox = Inbox::default();
        let mut sound: Option<mpsc::SyncSender<Vec<u8>>> = None;
        let mut first = true;
        let (mut looked, mut told) = (Instant::now(), Instant::now());
        // Since when the window has a picture that it did not take yet.
        let mut offered: Option<Instant> = None;
        loop {
            let asked = Instant::now();
            let r = rx.recv();
            // Something comes at least every half second, so only what is beyond that counts.
            out.health.took("silence", asked.elapsed().saturating_sub(Duration::from_millis(500)));
            let (kind, b) = r?;
            if looked.elapsed() > Duration::from_secs(1) {
                looked = Instant::now();
                for t in wifi.notes() {
                    out.urgent(both::HEALTH, t.into_bytes());
                }
                if let Some(t) = out.health.felt() {
                    out.urgent(both::HEALTH, (t + &wifi.summary()).into_bytes());
                } else if told.elapsed() > crate::health::EVERY {
                    told = Instant::now();
                    out.urgent(both::HEALTH, (out.health.summary() + &wifi.summary()).into_bytes());
                }
            }
            match kind {
                to_viewer::HELLO => {
                    ensure!(b.len() >= 5, "bad hello");
                    let (w, h) = (u16::from_le_bytes([b[0], b[1]]) as usize, u16::from_le_bytes([b[2], b[3]]) as usize);
                    ensure!((1..=net::MAX_SIDE).contains(&w) && (1..=net::MAX_SIDE).contains(&h) && w * h <= net::MAX_PIXELS, "bad screen size");
                    groups.clear();
                    let mut v = self.view.lock().unwrap();
                    if (v.frame.w, v.frame.h) != (w, h) {
                        v.frame = Frame::new(w, h);
                    }
                    v.damage = vec![Rect { x: 0, y: 0, w, h }];
                    v.screen = b[4];
                    v.screens = String::from_utf8_lossy(&b[5..])
                        .lines()
                        .take(32)
                        .map(|l| l.split_once('\t').unwrap_or((l, "")))
                        .map(|(n, s)| (n.chars().take(40).collect(), s.chars().take(20).collect()))
                        .collect();
                    // A new connection starts on the main screen; go back to where we were.
                    if let Some(i) = std::mem::take(&mut first).then(|| v.index_of_chosen()).flatten().filter(|i| *i != v.screen) {
                        out.urgent(to_host::SCREEN, vec![i]);
                    }
                }
                to_viewer::STATUS => self.show(Stage::Message(String::from_utf8_lossy(&b).into())),
                to_viewer::TAKEN => {
                    self.paused.store(true, Relaxed);
                    self.show(Stage::Taken(String::from_utf8_lossy(&b).into()));
                    return Ok(());
                }
                to_viewer::TILES => groups.push(b),
                to_viewer::FRAME => {
                    let id = u32::from_le_bytes(b[..].try_into().context("bad frame end")?);
                    let began = Instant::now();
                    let mut v = self.view.lock().unwrap();
                    match offered.filter(|_| v.ack.is_some()) {
                        Some(t) => out.health.took("window", t.elapsed()),
                        None => offered = Some(began),
                    }
                    let c = Canvas::new(&mut v.frame);
                    let rects: Result<Vec<_>> = groups.par_iter().map(|g| decode(g, c)).collect();
                    v.damage.extend(rects?.into_iter().flatten());
                    v.ack = Some(id);
                    v.stage = Stage::Live;
                    v.seen = true;
                    drop(v);
                    groups.clear();
                    out.health.took("unpack", began.elapsed());
                    (self.wake)();
                }
                to_viewer::CHECK => {
                    let want = u64::from_le_bytes(b[..].try_into().context("bad check")?);
                    let mut v = self.view.lock().unwrap();
                    v.checks.0 += 1;
                    if picture_hash(&v.frame) != want {
                        v.checks.1 += 1;
                        eprintln!("picture differs from the original; asking for a fresh one");
                        out.urgent(to_host::REFRESH, vec![]);
                    }
                }
                to_viewer::POINTER => {
                    ensure!(b.len() == 9, "bad pointer");
                    let mut v = self.view.lock().unwrap();
                    v.pointer = (b[0] != 0, i32::from_le_bytes(b[1..5].try_into()?), i32::from_le_bytes(b[5..9].try_into()?));
                    v.pointer_new = true;
                    drop(v);
                    (self.wake)();
                }
                to_viewer::SHAPE => {
                    ensure!(b.len() >= 8, "bad pointer shape");
                    let n = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
                    let (w, h) = (n(0), n(2));
                    ensure!((1..=512).contains(&w) && (1..=512).contains(&h) && b.len() == 8 + w * h * 4, "bad pointer shape");
                    let px = b[8..].chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
                    self.view.lock().unwrap().shape = Some((w, h, n(4) as i32, n(6) as i32, px));
                    (self.wake)();
                }
                to_viewer::STATS => {
                    let t = String::from_utf8_lossy(&b);
                    let n: Vec<f32> = t.split(' ').filter_map(|n| n.parse().ok()).collect();
                    if let [fps, mb_s, delay_ms, worst_ms, link_mb_s, motion] = n[..] {
                        self.view.lock().unwrap().stats = Stats { fps, mb_s, delay_ms, worst_ms, link_mb_s, motion };
                        (self.wake)();
                    }
                }
                to_viewer::AUDIO => {
                    let tx = sound.get_or_insert_with(speaker);
                    // A full queue means playback is behind: dropping keeps sound in step.
                    if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(b) {
                        sound = None;
                    }
                }
                both::ECHO => out.urgent(both::ECHO, b),
                to_viewer::NOTE => self.note(String::from_utf8_lossy(&b).into()),
                to_viewer::ADDRESSES => {
                    let new = String::from_utf8_lossy(&b).into_owned();
                    let valid = new.split(',').filter(|a| a.parse::<SocketAddr>().is_ok_and(|a| net::is_local(a.ip())));
                    learn(peer, valid)?;
                    crate::wake::learn(&peer.id, new.split(','));
                }
                both::VERSION => {
                    out.urgent(both::VERSION, crate::update::VERSION.into());
                    // The app in the background does the updating.
                    if crate::update::is_newer(&String::from_utf8_lossy(&b), crate::update::VERSION) {
                        std::thread::spawn(|| crate::agent::ask("POST /update"));
                    }
                }
                both::CLIPBOARD => {
                    self.view.lock().unwrap().clipboard = Some(String::from_utf8_lossy(&b).into());
                    (self.wake)();
                }
                both::FILE_BEGIN | both::FILE_DATA | both::FILE_END => match inbox.take(kind, &b) {
                    Ok(Some(p)) => {
                        println!("received {}", p.display());
                        self.note(format!("{} is in your Downloads", p.file_name().unwrap_or_default().to_string_lossy()));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("file: {e:#}");
                        if kind == both::FILE_END {
                            self.note(format!("A file from the other computer could not be saved: {e}"));
                        }
                    }
                },
                _ => {}
            }
        }
    }

    /// Copies files into the other computer's Downloads folder over the open connection.
    pub fn drop_files(self: &Arc<Self>, paths: Vec<std::path::PathBuf>) {
        let c = self.clone();
        std::thread::spawn(move || {
            let out = c.out.lock().unwrap().clone();
            for p in paths {
                let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                c.note(format!("Sending {name}"));
                let r = net::send_file(&p, &mut |k, b| {
                    ensure!(out.file(k, b), "the connection was interrupted");
                    Ok(())
                });
                if let Err(e) = r {
                    c.note(format!("{name} was not sent: {e}"));
                }
            }
        });
    }
}

/// Tells the person something when there is no window to show it in.
pub fn notify(text: &str) {
    if net::trial() {
        return println!("NOTIFY {text}");
    }
    #[cfg(target_os = "linux")]
    if let Ok(mut c) = std::process::Command::new("notify-send").args(["-a", "remote-desktop", "-i", "remote-desktop", "remote-desktop", text]).spawn() {
        std::thread::spawn(move || c.wait());
    }
    #[cfg(windows)]
    crate::window::tell_briefly(text);
}

#[cfg(windows)]
use crate::win::speaker;

/// Plays through the desktop's own sound tools, so the viewer needs no sound libraries.
#[cfg(target_os = "linux")]
fn speaker() -> mpsc::SyncSender<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    std::thread::spawn(move || {
        let tools: [(&str, &[&str]); 2] = [
            ("pacat", &["--playback", "--format=s16le", "--rate=48000", "--channels=2", "--latency-msec=40", "--client-name=remote-desktop"]),
            ("pw-cat", &["--playback", "--raw", "--format=s16", "--rate=48000", "--channels=2", "--latency=40ms", "-"]),
        ];
        let Some(mut child) = tools.iter().find_map(|(t, a)| Command::new(t).args(*a).stdin(Stdio::piped()).stderr(Stdio::null()).spawn().ok()) else {
            eprintln!("sound needs pacat or pw-cat");
            for _ in rx {}
            return;
        };
        let mut pipe = child.stdin.take().unwrap();
        for b in rx {
            if pipe.write_all(&b).is_err() {
                break;
            }
        }
        drop(pipe);
        let _ = child.wait();
    });
    tx
}

fn resolve(host: &str) -> Result<SocketAddr> {
    let r = if host.contains(':') { host.to_socket_addrs() } else { (host, net::host_port()).to_socket_addrs() };
    r?.find(SocketAddr::is_ipv4).with_context(|| format!("{host} was not found"))
}

fn known(p: &net::Peer) -> Vec<SocketAddr> {
    p.addr.split(',').filter_map(|a| a.parse().ok()).collect()
}

/// Where to try paired PCs: seen on the LAN just now first, then every address they were ever
/// reachable at, such as their Tailscale one.
fn candidates(peers: &[net::Peer], typed: Option<&str>) -> Vec<(net::Peer, SocketAddr)> {
    if let Some(t) = typed {
        let Ok(a) = resolve(t) else { return vec![] };
        // Which one lives there now is not certain, but only the right one's key works.
        let (mut v, others): (Vec<_>, Vec<_>) = peers.iter().cloned().partition(|p| known(p).contains(&a));
        v.extend(others);
        return v.into_iter().map(|p| (p, a)).collect();
    }
    if far::only_far() {
        return vec![];
    }
    let found = net::discover(Duration::from_millis(250)).unwrap_or_default();
    let mut v: Vec<(net::Peer, SocketAddr)> = Vec::new();
    for p in peers {
        if let Some((.., a)) = found.iter().find(|(id, ..)| *id == p.id) {
            v.push((p.clone(), *a));
        }
    }
    for p in peers {
        for a in known(p) {
            if !v.iter().any(|(_, x)| *x == a) {
                v.push((p.clone(), a));
            }
        }
    }
    // Asked all at once, as those that do not answer take their time.
    let up: Vec<bool> = v.par_iter().map(|(_, a)| TcpStream::connect_timeout(a, Duration::from_millis(900)).is_ok()).collect();
    v.into_iter().zip(up).filter(|(_, up)| *up).map(|(c, _)| c).collect()
}

/// Puts the other computer used last, and the address that worked, first.
fn remember(peer: &net::Peer, addr: SocketAddr) -> Result<()> {
    let mut all = vec![addr];
    all.extend(known(peer).into_iter().filter(|a| *a != addr));
    net::save_peer(net::Peer { addr: list(all), ..peer.clone() })
}

pub fn learn<'a>(peer: &net::Peer, new: impl Iterator<Item = &'a str>) -> Result<()> {
    let peer = net::devices().into_iter().find(|p| p.id == peer.id).ok_or_else(|| anyhow!("no longer paired"))?;
    let mut all = known(&peer);
    for a in new.filter_map(|a| a.parse().ok()) {
        if !all.contains(&a) {
            all.push(a);
        }
    }
    let addr = list(all);
    if addr != peer.addr { net::set_addresses(&peer.id, &addr) } else { Ok(()) }
}

fn list(mut all: Vec<SocketAddr>) -> String {
    all.truncate(6);
    all.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")
}

/// Whether a paired PC can be reached now, on the LAN or through its other addresses.
pub fn online(p: &net::Peer, found: &[(net::Id, String, SocketAddr)]) -> bool {
    found.iter().any(|(id, ..)| *id == p.id) || known(p).par_iter().any(|a| TcpStream::connect_timeout(a, Duration::from_millis(400)).is_ok())
}

/// `remote-desktop send`: copies files into the other computer's Downloads folder, with or without a viewer.
pub fn send_files(paths: &[String]) -> Result<()> {
    let r = (|| {
        ensure!(!paths.is_empty(), "Name at least one file.");
        ensure!(!net::devices().is_empty(), "Open a device from the page first.");
        let dial = |(p, a): (net::Peer, SocketAddr)| match net::connect(a, net::FILES, &p.key) {
            Ok(Dialed::Up(tx, rx, s)) => Some((p, tx, rx, s)),
            _ => None,
        };
        // To the device opened last, wherever it is; the others are only for when that is off.
        let all = net::devices();
        let link = all.iter().find_map(|p| {
            candidates(std::slice::from_ref(p), None).into_iter().find_map(dial).or_else(|| {
                let (port, _) = agent::way(&p.id).ok()?;
                dial((p.clone(), SocketAddr::from(([127, 0, 0, 1], port))))
            })
        });
        let (peer, mut tx, mut rx, sock) = link.context("None of your devices could be reached.")?;
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        for p in paths {
            net::send_file(p.as_ref(), &mut |k, b| tx.send(k, &b))?;
            // The host answers each file once it is safely on disk.
            let (_, answer) = rx.recv()?;
            ensure!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
            println!("sent {p}");
        }
        notify(&match paths {
            [one] => format!("Sent {} to {}", std::path::Path::new(one).file_name().unwrap_or_default().to_string_lossy(), peer.name),
            _ => format!("Sent {} files to {}", paths.len(), peer.name),
        });
        Ok(())
    })();
    r.inspect_err(|e: &anyhow::Error| notify(&format!("Nothing was sent. {e}")))
}
