//! What the engine needs from a Linux computer. On Wayland, screens and input come through the
//! desktop's portal; on X11 see `xhost`. Sound comes through the system's own tools.
use crate::net::{self, Door, PinDialog, both, log, to_viewer};
use crate::pipewire::{Stream, Watch};
use crate::stream::{self, Input, Machine, Screen, Session, Source};
use crate::ui::{Action, Panel};
use crate::{agent, panel, portal, system, wayland, x, x11, xhost};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::Read;
use std::net::{IpAddr, TcpListener};
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Whether this desktop runs on X11 and not on Wayland.
pub fn on_x11() -> bool {
    static YES: AtomicBool = AtomicBool::new(false);
    if !YES.load(Relaxed) && wayland_client::Connection::connect_to_env().is_err() && x::is_session() {
        YES.store(true, Relaxed);
    }
    YES.load(Relaxed)
}

/// Opens the viewer's window; what follows is the same on both.
pub fn show(target: Option<net::Id>, address: Option<String>, name: &str) -> Result<()> {
    if on_x11() { x11::show(target, address, name) } else { wayland::show(target, address, name) }
}

/// Wayland desktops do not let a program raise its own window.
pub fn raise(name: &str) {
    if on_x11() {
        x11::raise(name);
    }
}

/// Whether other devices can open this computer: see `agent::sharing`.
pub fn standing() -> &'static str {
    if on_x11() || system::installed() { "ready" } else { portal::standing() }
}

/// The app in the background: the page's link to this computer, and the door for other devices.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(net::data_dir())?;
    std::thread::spawn(|| {
        system::attach();
        let desktop: Option<Arc<dyn Machine>> = if on_x11() {
            match xhost::Pc::new() {
                Ok(p) => Some(Arc::new(p)),
                Err(e) => {
                    log(&format!("this desktop cannot be opened by itself: {e:#}"));
                    None
                }
            }
        } else {
            end_with_the_desktop();
            if portal::possible() { Some(Arc::new(Pc::default())) } else { None }
        };
        // The service may still come, when it is turned on from the page.
        while desktop.is_none() && !system::installed() {
            std::thread::sleep(Duration::from_secs(1));
        }
        let machine = Arc::new(system::Seat::new(desktop));
        let mut l = TcpListener::bind((net::listen_on(), net::host_port()));
        // What stood in for the app may still be closing.
        for _ in 0..12 {
            if l.is_err() {
                std::thread::sleep(Duration::from_millis(250));
                l = TcpListener::bind((net::listen_on(), net::host_port()));
            }
        }
        match l {
            Ok(l) => {
                log("started");
                std::thread::spawn(|| net::answer_discovery().inspect_err(|e| log(&format!("discovery: {e:#}"))));
                let _ = stream::serve(l, Door::new(Box::new(Dialog::default())), machine);
            }
            Err(e) => log(&format!("port {}: {e}", net::host_port())),
        }
    });
    crate::update::keep_current();
    agent::run(crate::open_viewer)
}

/// When the person signs out of a Wayland desktop, this goes too: the next session starts its own.
fn end_with_the_desktop() {
    let Ok(c) = wayland_client::Connection::connect_to_env() else { return };
    std::thread::spawn(move || {
        let _ = c.display().get_registry(&c.new_event_queue::<Nothing>().handle(), ());
        loop {
            let _ = c.flush();
            let mut p = [rustix::event::PollFd::from_borrowed_fd(c.as_fd(), rustix::event::PollFlags::IN)];
            if rustix::event::poll(&mut p, None).is_err() {
                continue;
            }
            let gone = p[0].revents().intersects(rustix::event::PollFlags::HUP | rustix::event::PollFlags::ERR);
            if gone || c.prepare_read().is_some_and(|r| r.read().is_err()) {
                log("the session is over");
                std::process::exit(0);
            }
        }
    });
}
struct Nothing;
impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()> for Nothing {
    fn event(_: &mut Self, _: &wayland_client::protocol::wl_registry::WlRegistry, _: wayland_client::protocol::wl_registry::Event, _: &(), _: &wayland_client::Connection, _: &wayland_client::QueueHandle<Self>) {}
}

/// Asks the person once whether other devices may control this computer.
pub fn allow() -> Result<()> {
    portal::Session::open(Duration::from_secs(120)).map(drop)
}

/// Files chosen with the desktop's own window; none when it has no such tool.
pub fn choose_files(title: &str) -> Option<Vec<String>> {
    let tools: [(&str, &[&str]); 2] = [
        ("zenity", &["--file-selection", "--multiple", "--separator=\n", "--title", title]),
        ("kdialog", &["--getopenfilename", "--multiple", "--separate-output", "--title", title, "."]),
    ];
    let o = tools.iter().find_map(|(t, a)| Command::new(t).args(*a).output().ok())?;
    Some(String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.is_empty()).map(Into::into).collect())
}

pub fn pick_files() {
    static ASKING: Mutex<()> = Mutex::new(());
    std::thread::spawn(|| {
        let Ok(_one) = ASKING.try_lock() else { return };
        match choose_files("Send files to the connected device") {
            Some(f) if !f.is_empty() => {
                if let Err(e) = stream::queue_files(&f) {
                    crate::client::notify(&format!("Nothing was sent. {e}"));
                }
            }
            Some(_) => {}
            None => crate::client::notify("Choosing files needs zenity or kdialog."),
        }
    });
}

// ---------------------------------------------------------------- PIN window

#[derive(Default)]
struct Dialog {
    open: Mutex<Option<panel::Handle>>,
    refused: Arc<AtomicBool>,
}

impl PinDialog for Dialog {
    fn show(&self, name: &str, from: IpAddr, pin: &str) {
        self.hide();
        self.refused.store(false, Relaxed);
        #[cfg(feature = "dev")]
        println!("PIN {pin} for {name}");
        let refused = self.refused.clone();
        match panel::open(Panel::Pin(name.into(), from.to_string(), pin.into(), 1.0), move |a| refused.store(a == Action::Close, Relaxed)) {
            Ok(h) => *self.open.lock().unwrap() = Some(h),
            // A notification does it too.
            Err(_) => crate::client::notify(&format!("{name} wants to control this computer. PIN: {} {}", &pin[..3], &pin[3..])),
        }
    }
    fn hide(&self) {
        if let Some(h) = self.open.lock().unwrap().take() {
            h.close();
        }
    }
    fn refused(&self) -> bool {
        self.refused.load(Relaxed)
    }
}

// ---------------------------------------------------------------- the computer

/// One shared screen: as the engine sees it, in pixels, and as the desktop measures it.
struct Shared {
    screen: Screen,
    stream: Arc<Mutex<Stream>>,
    node: u32,
    /// Desktop units per pixel.
    unit: (f64, f64),
}

struct Open {
    session: portal::Session,
    screens: Vec<Shared>,
}

#[derive(Default)]
enum State {
    #[default]
    Closed,
    /// The desktop may be asking the person.
    Asking,
    Refused(String),
    Open(Arc<Open>),
}

#[derive(Default)]
pub struct Pc {
    state: Arc<Mutex<State>>,
    wanted: Arc<AtomicBool>,
    keys: Mutex<HashSet<u16>>,
    /// The screen the pointer was last put on, for distances.
    unit: Mutex<Option<(f64, f64)>>,
    copied: Arc<Mutex<String>>,
}

/// Where each screen starts when all are laid out in pixels: exact when all have the same scale, else
/// each one next to those it is right of or below.
pub fn arrange(all: &[((i32, i32), (i32, i32), (usize, usize))]) -> Vec<(i32, i32)> {
    let scale = |s: &((i32, i32), (i32, i32), (usize, usize))| s.2.0 as f64 / s.1.0.max(1) as f64;
    let first = all.first().map(scale).unwrap_or(1.0);
    if all.iter().all(|s| (scale(s) - first).abs() < 0.01) {
        return all.iter().map(|s| ((s.0.0 as f64 * first).round() as i32, (s.0.1 as f64 * first).round() as i32)).collect();
    }
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|&i| (all[i].0.0, all[i].0.1));
    let mut at = vec![(0, 0); all.len()];
    for &i in &order {
        for &j in &order {
            let (a, b) = (&all[i], &all[j]);
            if b.0.0 + b.1.0 <= a.0.0 {
                at[i].0 = at[i].0.max(at[j].0 + b.2.0 as i32);
            }
        }
    }
    order.sort_by_key(|&i| (all[i].0.1, all[i].0.0));
    for &i in &order {
        for &j in &order {
            let (a, b) = (&all[i], &all[j]);
            if b.0.1 + b.1.1 <= a.0.1 {
                at[i].1 = at[i].1.max(at[j].1 + b.2.1 as i32);
            }
        }
    }
    at
}

fn open_desktop() -> Result<Open> {
    let session = portal::Session::open(Duration::from_secs(120))?;
    let mut streams = Vec::new();
    for s in &session.screens {
        streams.push(Stream::open(session.pipewire()?, s.node)?);
    }
    let mut sizes = Vec::new();
    for (s, t) in session.screens.iter().zip(&mut streams) {
        let px = t.wait_for_size(Duration::from_secs(5))?;
        t.set_active(false)?;
        let units = if s.size.0 > 0 && s.size.1 > 0 { s.size } else { (px.0 as i32, px.1 as i32) };
        sizes.push((s.at, units, px));
    }
    let (places, monitors) = (arrange(&sizes), portal::monitors());
    let main = sizes.iter().position(|s| monitors.iter().any(|m| m.0 == s.0 && m.1)).or_else(|| sizes.iter().position(|s| s.0 == (0, 0))).unwrap_or(0);
    let screens = streams
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            let (at, units, px) = sizes[i];
            Shared {
                screen: Screen {
                    // The place tells the same screen again after a reconnect; stream numbers change.
                    id: format!("{},{}", at.0, at.1),
                    name: monitors.iter().find(|m| m.0 == at).map(|m| m.2.clone()).unwrap_or_default(),
                    is_main: i == main,
                    x: places[i].0,
                    y: places[i].1,
                    w: px.0,
                    h: px.1,
                },
                stream: Arc::new(Mutex::new(t)),
                node: session.screens[i].node,
                unit: (units.0 as f64 / px.0 as f64, units.1 as f64 / px.1 as f64),
            }
        })
        .collect();
    Ok(Open { session, screens })
}

impl Pc {
    fn now(&self) -> Option<Arc<Open>> {
        match &*self.state.lock().unwrap() {
            State::Open(o) if !o.session.is_closed() => Some(o.clone()),
            _ => None,
        }
    }

    /// The open desktop, asking for it first if need be. An error says what it is waiting for.
    fn desktop(&self) -> Result<Arc<Open>> {
        let end = Instant::now() + Duration::from_millis(1500);
        loop {
            if let Some(o) = self.now() {
                return Ok(o);
            }
            {
                let mut s = self.state.lock().unwrap();
                match &*s {
                    State::Refused(e) => bail!("{e}"),
                    State::Asking => {}
                    State::Closed | State::Open(_) => {
                        *s = State::Asking;
                        let (state, wanted) = (self.state.clone(), self.wanted.clone());
                        std::thread::spawn(move || {
                            let r = open_desktop();
                            if let Err(e) = &r {
                                log(&format!("sharing: {e:#}"));
                            }
                            *state.lock().unwrap() = match r {
                                _ if !wanted.load(Relaxed) => State::Closed,
                                Ok(o) => State::Open(Arc::new(o)),
                                Err(e) => State::Refused(format!("{e}\nDisconnect and open it again to retry.")),
                            };
                        });
                    }
                }
            }
            if Instant::now() > end {
                bail!("That computer asks for permission on its own screen.\nTurn on \"Allow Remote Interaction\" there, choose its screens, then Share. It is only needed once.");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Machine for Pc {
    fn screens(&self) -> Result<Vec<Screen>> {
        let d = self.desktop()?;
        d.screens.iter().map(|s| {
            // The resolution may have changed since.
            let (w, h) = s.stream.lock().unwrap().size()?;
            Ok(Screen { w, h, ..s.screen.clone() })
        }).collect()
    }
    fn layout(&self) -> Vec<[i32; 4]> {
        let Some(d) = self.now() else { return vec![] };
        d.screens.iter().map(|s| [s.screen.x, s.screen.y, s.screen.w as i32, s.screen.h as i32]).collect()
    }
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>> {
        let d = self.desktop()?;
        let s = d.screens.iter().find(|o| o.screen.id == s.id).context("this screen is gone")?;
        Ok(Box::new(Watch::new(s.stream.clone())?))
    }
    fn pick_files(&self) {
        pick_files();
    }
    fn input(&self, i: Input) {
        let Some(d) = self.now() else { return };
        match i {
            Input::Move(x, y) => {
                let has = |s: &&Shared| (s.screen.x..s.screen.x + s.screen.w as i32).contains(&x) && (s.screen.y..s.screen.y + s.screen.h as i32).contains(&y);
                // Nowhere when it is over a gap between two screens.
                if let Some(s) = d.screens.iter().find(has) {
                    *self.unit.lock().unwrap() = Some(s.unit);
                    d.session.move_to(s.node, (x - s.screen.x) as f64 * s.unit.0, (y - s.screen.y) as f64 * s.unit.1);
                }
            }
            Input::Nudge(x, y) => {
                let u = self.unit.lock().unwrap().or_else(|| d.screens.first().map(|s| s.unit)).unwrap_or((1.0, 1.0));
                d.session.move_by(x as f64 * u.0, y as f64 * u.1);
            }
            Input::Button(b, down) => d.session.button(0x110 + b as i32, down),
            Input::Wheel(x, y) => {
                // Whole notches as such, anything finer as a distance.
                for (sideways, v) in [(true, x), (false, -y)] {
                    if v % 120 == 0 {
                        if v != 0 {
                            d.session.notches(sideways, v / 120);
                        }
                    } else {
                        let v = v as f64 / 8.0;
                        d.session.scroll(if sideways { v } else { 0.0 }, if sideways { 0.0 } else { v });
                    }
                }
            }
            // Programs here repeat held keys by themselves.
            Input::Key(k, down) => {
                let mut held = self.keys.lock().unwrap();
                if if down { held.insert(k) } else { held.remove(&k) } {
                    d.session.key(k as i32, down);
                }
            }
        }
    }
    fn set_clipboard(&self, text: &str) {
        *self.copied.lock().unwrap() = text.into();
        if let Some(d) = self.now().filter(|d| d.session.clipboard) {
            if let Err(e) = d.session.copy(text) {
                log(&format!("clipboard: {e:#}"));
            }
        }
    }
    fn watch_clipboard(&self, s: &Session) {
        let mut on: Option<Arc<Open>> = None;
        while s.live() {
            if let Some(d) = self.now().filter(|d| d.session.clipboard && on.as_ref().is_none_or(|o| !Arc::ptr_eq(o, d))) {
                let (out, last, since) = (s.out.clone(), self.copied.clone(), Instant::now());
                d.session.when_copied(move |t| {
                    // What was copied before the viewer connected stays where it is.
                    let mut last = last.lock().unwrap();
                    if *last != t && since.elapsed() > Duration::from_millis(700) {
                        out.urgent(both::CLIPBOARD, t.clone().into_bytes());
                        *last = t;
                    }
                });
                on = Some(d);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    fn sound(&self, s: &Session) {
        sound_while(s);
    }
    fn log(&self, text: &str) {
        log(text);
    }
    fn connected(&self, name: Option<&str>) {
        self.wanted.store(name.is_some(), Relaxed);
        let mut s = self.state.lock().unwrap();
        // Ends the sharing as soon as nobody watches; a new viewer may ask again after a refusal.
        if name.is_none() && !matches!(*s, State::Asking) || matches!(*s, State::Refused(_)) {
            *s = State::Closed;
            self.keys.lock().unwrap().clear();
        }
    }
    fn received(&self, file: &std::path::Path) {
        received(file);
    }
}

pub fn received(file: &std::path::Path) {
    log(&format!("received {}", file.display()));
    crate::client::notify(&format!("{} is in your Downloads.", file.file_name().unwrap_or_default().to_string_lossy()));
}

/// Sends sound whenever the viewer wants it, for as long as the session lives.
pub fn sound_while(s: &Session) {
    // Runs as long as the session does, so it also keeps the computer and its screens on.
    let _awake = portal::stay_awake();
    while s.live() {
        if s.audio.load(Relaxed) {
            if let Err(e) = sound(s) {
                log(&format!("sound: {e:#}"));
                s.out.urgent(to_viewer::NOTE, e.to_string().into_bytes());
                while s.live() && s.audio.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends what the computer plays until switched off.
fn sound(s: &Session) -> Result<()> {
    let args = ["--record", "--device=@DEFAULT_MONITOR@", "--format=s16le", "--rate=48000", "--channels=2", "--latency-msec=20", "--client-name=remote-desktop"];
    let mut child = Command::new("pacat").args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| anyhow::anyhow!("Sound needs the pulseaudio-utils package on that computer."))?;
    let mut pipe = child.stdout.take().context("no sound")?;
    let out = s.out.clone();
    let reader = std::thread::spawn(move || {
        let mut b = [0; 1920]; // 10 ms
        while pipe.read_exact(&mut b).is_ok() {
            if b.iter().any(|&b| b != 0) {
                out.urgent(to_viewer::AUDIO, b.to_vec());
            }
        }
    });
    while s.live() && s.audio.load(Relaxed) && !reader.is_finished() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_keep_their_places_in_pixels() {
        // Same scale: just larger.
        assert_eq!(arrange(&[((0, 0), (1280, 800), (1920, 1200)), ((1280, 100), (1280, 720), (1920, 1080))]), [(0, 0), (1920, 150)]);
        // Different scales: side by side without overlap.
        assert_eq!(arrange(&[((1280, 0), (1920, 1080), (1920, 1080)), ((0, 0), (1280, 800), (2560, 1600))]), [(2560, 0), (0, 0)]);
        assert_eq!(arrange(&[((0, 0), (1000, 500), (1000, 500)), ((0, 500), (1000, 500), (2000, 1000))]), [(0, 0), (0, 500)]);
    }
}