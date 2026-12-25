//! The part that runs as part of a Linux system, from the moment the computer starts. It hands the
//! screens to the app of one person and moves the mouse and keyboard for it, which works before anybody
//! signs in, on the lock screen, and on desktops that would otherwise ask. It never talks to the
//! network: that is up to the app, or to `standby` in its place, and both run as the person.
use crate::kms::{self, Place};
use crate::net::{self, Door, PinDialog, log, to_viewer};
use crate::stream::{self, Got, Input, Machine, Screen, Session, Shot, Source};
use crate::uinput::Desk;
use crate::wire::{self, LOST, ask, put, read_input, read_screen, read_shot, write_input, write_screen, write_shot};
use crate::{linux, portal, update, wifi, x, xhost};
use anyhow::{Context, Result, bail, ensure};
use std::net::{IpAddr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DOOR: &str = "/run/remote-desktop/socket";
/// Belongs to the system: whose computer this is, newer versions, and a folder for that person's app.
const HOME: &str = "/var/lib/remote-desktop";
const UNIT: &str = "/etc/systemd/system/remote-desktop.service";
/// Where the program goes when no package brought it.
const OWN: &str = "/usr/local/lib/remote-desktop/remote-desktop";
/// Where a package puts it.
const PACKAGED: &str = "/usr/bin/remote-desktop";

// ---------------------------------------------------------------- whose computer it is

/// A line of the system's list of people.
struct Person {
    name: String,
    uid: u32,
    gid: u32,
}

fn person_with(uid: u32) -> Option<Person> {
    // Also those that are kept elsewhere, such as on a company's server.
    let o = Command::new("getent").args(["passwd", &uid.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let mut p = text.lines().next()?.split(':');
    let (name, _, uid, gid) = (p.next()?, p.next()?, p.next()?, p.next()?);
    Some(Person { name: name.into(), uid: uid.parse().ok()?, gid: gid.parse().ok()? })
}

fn owner() -> Option<u32> {
    std::fs::read_to_string(Path::new(HOME).join("person")).ok()?.trim().parse().ok()
}

/// Whether this person may administer the computer anyway.
fn is_administrator(p: &Person) -> bool {
    let o = Command::new("id").args(["-Gn", "--", &p.name]).output();
    p.uid == 0 || o.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().any(|g| ["sudo", "wheel", "admin"].contains(&g)))
}

fn shelf(uid: u32) -> PathBuf {
    Path::new(HOME).join(format!("person-{uid}"))
}

/// From now on this is the computer of this person.
fn belong_to(p: &Person) -> Result<()> {
    std::fs::create_dir_all(HOME)?;
    let dir = shelf(p.uid);
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700))?;
    chown(&dir, Some(p.uid), Some(p.gid))?;
    Ok(std::fs::write(Path::new(HOME).join("person"), format!("{}\n", p.uid))?)
}

// ---------------------------------------------------------------- the service

/// How many connections of the app are open that say it is there.
static PRESENT: AtomicUsize = AtomicUsize::new(0);
static STANDBY: Mutex<Option<Child>> = Mutex::new(None);

pub fn run() -> Result<()> {
    update::settle();
    calm_down_after_all();
    let desk = Arc::new(Desk::new()?);
    let dir = Path::new(DOOR).parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::remove_file(DOOR);
    let l = UnixListener::bind(DOOR)?;
    // Everybody may knock; who is let in is decided by who they are.
    std::fs::set_permissions(DOOR, PermissionsExt::from_mode(0o666))?;
    log(&format!("service {} started", update::VERSION));
    std::thread::spawn(stand_in);
    std::thread::spawn(leave_with_package);
    std::thread::spawn(|| loop {
        crate::wake::listen();
        // Network cards come and go, and other programs may change it back.
        std::thread::sleep(Duration::from_secs(600));
    });
    for s in l.incoming() {
        let s = s?;
        let desk = desk.clone();
        std::thread::spawn(move || {
            let r = rustix::net::sockopt::socket_peercred(&s).map_err(Into::into).and_then(|c| serve(s, c.uid.as_raw(), &desk));
            if let Err(e) = r {
                log(&format!("service: {e:#}"));
            }
        });
    }
    Ok(())
}

/// A package from before there was a service knows nothing about it. When that is removed, the service
/// must not stay behind and still let other devices in.
fn leave_with_package() {
    let mark = Path::new(HOME).join("package");
    let mut missing = 0;
    while missing < 3 {
        std::thread::sleep(Duration::from_secs(5));
        // Not while an upgrade puts a new one there.
        missing = if mark.exists() && !Path::new(PACKAGED).exists() { missing + 1 } else { 0 };
    }
    log("remote-desktop was removed from this computer, and so this goes too");
    // The service itself may not write there, and would end halfway.
    let all = format!("systemctl disable --now remote-desktop.service; rm -f {UNIT}; rm -rf /usr/local/lib/remote-desktop {HOME}; systemctl daemon-reload");
    if let Err(e) = Command::new("systemd-run").args(["--quiet", "--collect", "/bin/sh", "-c", &all]).status() {
        log(&format!("systemd-run: {e}"));
    }
}

fn admit(uid: u32) -> Result<()> {
    match owner() {
        Some(o) if o == uid => Ok(()),
        Some(_) => bail!("Somebody else uses remote-desktop on this computer."),
        None => {
            let p = person_with(uid).context("unknown person")?;
            ensure!(is_administrator(&p), "Only an administrator of this computer can turn this on.");
            log(&format!("this computer now belongs to {}", p.name));
            belong_to(&p)
        }
    }
}

struct Presence;
impl Drop for Presence {
    fn drop(&mut self) {
        PRESENT.fetch_sub(1, Relaxed);
    }
}

fn serve(mut f: UnixStream, uid: u32, desk: &Desk) -> Result<()> {
    let (mut source, mut present, mut pressed) = (None::<kms::Capture>, None, false);
    let mut calm = None::<Calm>;
    let mut allowed = owner() == Some(uid);
    let r = loop {
        let q = match wire::get(&mut f) {
            Ok(q) => q,
            Err(_) => break Ok(()),
        };
        let kind = q.first().copied().unwrap_or(0);
        // Which version runs is no secret, and a signed update may come from anybody.
        if !allowed && !matches!(kind, b'V' | b'U' | b'H') {
            break Err(anyhow::anyhow!("refused somebody else ({uid})"));
        }
        let rest = q.get(1..).unwrap_or_default();
        let a = match kind {
            b'V' => Ok(update::VERSION.into()),
            b'U' => take_update(rest).map(|()| vec![]),
            // The app is there, for as long as this stays open.
            b'H' => admit(uid).map(|()| {
                allowed = true;
                present = Some(Presence);
                PRESENT.fetch_add(1, Relaxed);
                dismiss_standby();
                shelf(uid).to_string_lossy().into_owned().into_bytes()
            }),
            b'I' => {
                // No answer, so that a fast mouse does not wait for one.
                if let Some(i) = read_input(rest) {
                    pressed = true;
                    desk.input(i);
                }
                continue;
            }
            b'W' => {
                desk.wake();
                continue;
            }
            // No saving power on this Wi-Fi card, and quick to be back, for as long as this stays open.
            b'L' => match &calm {
                Some(c) => c.again(),
                None => Calm::new(&String::from_utf8_lossy(rest)).map(|c| calm = Some(c)),
            }
            .map(|()| vec![]),
            b'P' => {
                kms::set_places(String::from_utf8_lossy(rest).lines().filter_map(read_place).collect());
                Ok(vec![])
            }
            b'S' => Ok(kms::screens().iter().map(write_screen).collect::<String>().into_bytes()),
            b'O' => {
                source = None;
                kms::Capture::open(&String::from_utf8_lossy(rest)).map(|mut c| {
                    let size = [c.shot().cur.w as u32, c.shot().cur.h as u32];
                    source = Some(c);
                    size.iter().flat_map(|v| v.to_le_bytes()).collect()
                })
            }
            b'N' => {
                let wait = rest.get(..4).map_or(1, |b| i32::from_le_bytes(b.try_into().unwrap())).clamp(1, 1000);
                let r = match &mut source {
                    None => Ok(vec![LOST]),
                    Some(c) => c.next(wait as u32).map(|g| write_shot(g, c.shot())),
                };
                if r.as_ref().map_or(true, |b| b[0] == LOST) {
                    source = None;
                }
                r
            }
            _ => Err(anyhow::anyhow!("not a question")),
        };
        if wire::answer(&mut f, a).is_err() {
            break Ok(());
        }
    };
    if pressed {
        desk.let_go();
    }
    drop(present);
    r
}

/// A Wi-Fi card that is set up for as short gaps as possible, and how it was before.
#[derive(Clone, PartialEq, Debug)]
struct Card {
    name: String,
    /// How often that is wanted right now.
    users: usize,
    saved_power: bool,
    /// Milliseconds until it asks again where a computer of the network is.
    asks_every: Option<u32>,
}
static CALM: Mutex<Vec<Card>> = Mutex::new(vec![]);

impl Card {
    fn write(&self) -> String {
        format!("{} {} {}\n", self.name, self.saved_power as u8, self.asks_every.map_or("-".into(), |n| n.to_string()))
    }
    /// 0.5.1 wrote only the name.
    fn read(line: &str) -> Option<Self> {
        let mut p = line.split(' ');
        let name = p.next().filter(|n| !n.is_empty())?.to_owned();
        Some(Card { name, users: 0, saved_power: p.next() != Some("0"), asks_every: p.next().and_then(|n| n.parse().ok()) })
    }
    fn set_back(&self) {
        let Some(i) = wifi::index(&self.name) else { return };
        if self.saved_power {
            if let Err(e) = wifi::save_power(i, true) {
                log(&format!("{}: {e:#}", self.name));
            }
        }
        if let Some(n) = self.asks_every {
            let _ = std::fs::write(asks_every(&self.name), n.to_string());
        }
    }
}

/// Whoever leaves a Wi-Fi network forgets where the others are, and asks once it is back. When that is
/// lost, nothing gets through until it asks again, which is only after a second.
const ASK_EVERY: u32 = 100;
fn asks_every(card: &str) -> PathBuf {
    Path::new("/proc/sys/net/ipv4/neigh").join(card).join("retrans_time_ms")
}

/// Keeps a card from saving power, and quick to be back, for as long as somebody looks at a screen through it.
struct Calm(String);

impl Calm {
    fn new(name: &str) -> Result<Self> {
        let i = wifi::index(name).context("no Wi-Fi card")?;
        let mut all = CALM.lock().unwrap();
        match all.iter_mut().find(|c| c.name == name) {
            Some(c) => c.users += 1,
            None => {
                let asks_every = std::fs::read_to_string(asks_every(name)).ok().and_then(|t| t.trim().parse().ok());
                all.push(Card { name: name.into(), users: 1, saved_power: wifi::power_saving(i).unwrap_or(false), asks_every });
                keep_calm_list(&all);
            }
        }
        drop(all);
        let c = Calm(name.into());
        c.again()?;
        Ok(c)
    }
    /// The system sets it anew when it joins a network.
    fn again(&self) -> Result<()> {
        let i = wifi::index(&self.0).context("no Wi-Fi card")?;
        let file = asks_every(&self.0);
        if std::fs::read_to_string(&file).is_ok_and(|t| t.trim().parse().is_ok_and(|n: u32| n > ASK_EVERY)) {
            let _ = std::fs::write(file, ASK_EVERY.to_string());
        }
        if wifi::power_saving(i).unwrap_or(false) { wifi::save_power(i, false) } else { Ok(()) }
    }
}

impl Drop for Calm {
    fn drop(&mut self) {
        let mut all = CALM.lock().unwrap();
        let Some(at) = all.iter().position(|c| c.name == self.0) else { return };
        all[at].users -= 1;
        if all[at].users == 0 {
            all.remove(at).set_back();
            keep_calm_list(&all);
        }
    }
}

/// In case this ends without undoing it.
fn keep_calm_list(all: &[Card]) {
    let file = Path::new(HOME).join("wifi");
    let text: String = all.iter().map(Card::write).collect();
    let _ = if text.is_empty() { std::fs::remove_file(file) } else { std::fs::write(file, text) };
}
fn calm_down_after_all() {
    let file = Path::new(HOME).join("wifi");
    for c in std::fs::read_to_string(&file).unwrap_or_default().lines().filter_map(Card::read) {
        c.set_back();
    }
    let _ = std::fs::remove_file(file);
}

fn dismiss_standby() {
    if let Some(mut c) = STANDBY.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Keeps `standby` going while the app of the person is not there.
fn stand_in() {
    let (mut away, mut last) = (Instant::now(), None::<Instant>);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        if PRESENT.load(Relaxed) > 0 {
            away = Instant::now();
            continue;
        }
        let mut now = STANDBY.lock().unwrap();
        if let Some(c) = now.as_mut() {
            if !matches!(c.try_wait(), Ok(Some(_))) {
                continue;
            }
            *now = None;
        }
        // An app that updates itself is back in a moment.
        if away.elapsed() < Duration::from_secs(3) || last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            continue;
        }
        let Some(p) = owner().and_then(person_with) else { continue };
        let dir = shelf(p.uid);
        if !dir.join("peers").exists() || PRESENT.load(Relaxed) > 0 {
            continue;
        }
        last = Some(Instant::now());
        let c = std::env::current_exe().and_then(|exe| {
            Command::new(exe).arg("standby").env_clear().env("PATH", "/usr/bin:/bin").env("HOME", &dir).env("REMOTE_DESKTOP_DIR", &dir).current_dir(&dir).uid(p.uid).gid(p.gid).stdin(Stdio::null()).spawn()
        });
        match c {
            Ok(c) => *now = Some(c),
            Err(e) => log(&format!("standby: {e}")),
        }
    }
}

/// A newer version, which counts only with the maker's signature.
fn take_update(b: &[u8]) -> Result<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let (n, rest) = b.split_first_chunk::<4>().context("cut off")?;
    let n = u32::from_le_bytes(*n) as usize;
    ensure!(n <= rest.len(), "cut off");
    let (offer, program) = rest.split_at(n);
    let version = update::check(std::str::from_utf8(offer)?, program)?;
    log(&format!("updating from {} to {version}", update::VERSION));
    update::keep(std::str::from_utf8(offer)?, program)?;
    std::thread::spawn(|| {
        // After the answer. The system starts it again, and it continues as the newest.
        std::thread::sleep(Duration::from_millis(300));
        dismiss_standby();
        std::process::exit(0);
    });
    Ok(())
}

// ---------------------------------------------------------------- putting it there and taking it away

const SERVICE: &str = include_str!("../linux/remote-desktop.service");

fn systemctl(args: &[&str]) -> Result<()> {
    let o = Command::new("systemctl").args(args).output().context("This system does not use systemd.")?;
    ensure!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr).trim());
    Ok(())
}

/// As root, for the person who asked.
pub fn set_up() -> Result<()> {
    ensure!(rustix::process::geteuid().is_root(), "This needs an administrator.");
    let uid = ["PKEXEC_UID", "SUDO_UID"].iter().find_map(|n| std::env::var(n).ok()?.parse().ok()).filter(|u| *u != 0);
    if let Some(p) = uid.and_then(person_with) {
        ensure!(owner().is_none_or(|o| o == p.uid), "Somebody else uses remote-desktop on this computer.");
        belong_to(&p)?;
    }
    // A package brings its own.
    if !Path::new("/usr/lib/systemd/system/remote-desktop.service").exists() {
        let to = Path::new(OWN);
        std::fs::create_dir_all(to.parent().unwrap())?;
        let new = to.with_extension("new");
        // What runs now, which was given the permission, and not what may lie in its place by then.
        std::fs::copy("/proc/self/exe", &new)?;
        std::fs::set_permissions(&new, PermissionsExt::from_mode(0o755))?;
        chown(&new, Some(0), Some(0))?;
        std::fs::rename(&new, to)?;
        std::fs::write(UNIT, SERVICE.replace(PACKAGED, OWN))?;
        std::fs::create_dir_all(HOME)?;
        if Path::new(PACKAGED).exists() {
            std::fs::write(Path::new(HOME).join("package"), "")?;
        }
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "remote-desktop.service"])?;
    systemctl(&["restart", "remote-desktop.service"])
}

/// Turned on from the page: the system asks for the password in its own window.
pub fn extend() -> Result<()> {
    let r = Command::new("pkexec").arg(crate::program()?).arg("set-up").output();
    let why = match r {
        Ok(o) if o.status.success() => return Ok(()),
        // Closed by the person.
        Ok(o) if o.status.code() == Some(126) => return Ok(()),
        Ok(o) if o.status.code() == Some(127) => {
            log(&format!("turning it on: {}", String::from_utf8_lossy(&o.stderr).trim()));
            "Nothing was turned on, as this computer did not give its permission.".into()
        }
        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_owned(),
        Err(_) => "This system has no way to ask for the administrator password (pkexec).".into(),
    };
    crate::client::notify(&why);
    bail!("{why}")
}

// ---------------------------------------------------------------- the app's side

static STANDING_BY: AtomicBool = AtomicBool::new(false);
pub fn standing_by() -> bool {
    STANDING_BY.load(Relaxed)
}

fn connect() -> Result<UnixStream> {
    let s = UnixStream::connect(DOOR).context("the service does not run")?;
    // Its folder can only be made by the system, so nobody else can take its place.
    ensure!(std::fs::metadata(DOOR)?.uid() == 0, "another program pretends to be the service");
    Ok(s)
}

/// The connection for everything but pictures, and when it was last tried.
static LINK: Mutex<(Option<UnixStream>, Option<Instant>)> = Mutex::new((None, None));

fn with<T>(f: impl FnOnce(&mut UnixStream) -> Result<T>) -> Result<T> {
    let mut l = LINK.lock().unwrap();
    if l.0.is_none() {
        ensure!(l.1.is_none_or(|t| t.elapsed() > Duration::from_millis(500)), "no service");
        l.1 = Some(Instant::now());
        l.0 = Some(connect()?);
    }
    let r = f(l.0.as_mut().unwrap());
    if r.is_err() {
        *l = (None, None);
    }
    r
}

/// Nothing it said, but the connection itself: it may be starting again, such as after an update.
fn is_broken(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<std::io::Error>())
}

/// Whether the service is there and lets this person in.
static LET_IN: AtomicBool = AtomicBool::new(false);
pub fn installed() -> bool {
    LET_IN.load(Relaxed) || standing_by()
}

pub fn replace(offer: &str, program: &Path) -> Result<()> {
    let data = std::fs::read(program)?;
    ask(&mut connect()?, &[b"U", &(offer.len() as u32).to_le_bytes()[..], offer.as_bytes(), &data].concat()).map(drop)
}

/// Asks the service to keep a Wi-Fi card from saving power, and quick to be back, until `held` is dropped. Without the service,
/// or with one from before 0.5.1, it stays as it is.
pub fn keep_calm(card: &str, held: &mut Option<UnixStream>) {
    // Twice, as the service may have started again since the last time.
    for _ in 0..2 {
        if held.is_none() {
            *held = connect().ok().filter(|s| s.set_read_timeout(Some(Duration::from_secs(3))).is_ok());
        }
        if held.as_mut().is_none_or(|s| ask(s, &[b"L", card.as_bytes()].concat()).is_ok()) {
            break;
        }
        *held = None;
    }
}

const KEPT: [&str; 4] = ["id", "account", "peers", "wake"];

/// Tells the service that the app is there, for as long as it is, and leaves what `standby` needs to
/// know where that finds it.
pub fn attach() {
    // Gives it a moment to make room before the app answers other devices.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut told, mut seen) = (String::new(), None::<Instant>);
        loop {
            let r = (|| -> Result<()> {
                let mut s = connect()?;
                let dir = PathBuf::from(String::from_utf8(ask(&mut s, b"H")?)?);
                LET_IN.store(true, Relaxed);
                let _ = tx.send(());
                let (mut kept, mut placed) = (None, None);
                loop {
                    let now = KEPT.map(|f| std::fs::read_to_string(net::data_dir().join(f)).unwrap_or_default());
                    if kept.as_ref() != Some(&now) {
                        for (f, text) in KEPT.iter().zip(&now) {
                            if text.is_empty() {
                                let _ = std::fs::remove_file(dir.join(f));
                            } else {
                                net::write_private(&dir.join(f), text)?;
                            }
                        }
                        kept = Some(now);
                    }
                    let now = places();
                    if placed.as_ref() != Some(&now) && !now.is_empty() {
                        ask(&mut s, &[b"P", now.iter().map(write_place).collect::<String>().as_bytes()].concat())?;
                        placed = Some(now);
                    }
                    // Also notices when it is gone.
                    ask(&mut s, b"V")?;
                    seen = Some(Instant::now());
                    std::thread::sleep(Duration::from_secs(2));
                }
            })();
            // Back in a moment, usually. Until then nobody is asked for what it does.
            let soon = r.as_ref().is_err_and(is_broken) && seen.is_some_and(|t| t.elapsed() < Duration::from_secs(12));
            LET_IN.store(soon, Relaxed);
            let _ = tx.send(());
            let e = r.err().map(|e| format!("{e:#}")).unwrap_or_default();
            if e != told {
                log(&format!("system service: {e}"));
                told = e;
            }
            std::thread::sleep(Duration::from_millis(if soon { 300 } else { 2000 }));
        }
    });
    let _ = rx.recv_timeout(Duration::from_secs(4));
}

fn write_place(p: &Place) -> String {
    let u = p.units;
    format!("{} {} {} {} {} {}\n", p.is_main as u8, u[0], u[1], u[2], u[3], p.connector)
}
fn read_place(l: &str) -> Option<Place> {
    let mut p = l.splitn(6, ' ');
    let mut n = || p.next()?.parse::<i32>().ok();
    let (main, units) = (n()?, [n()?, n()?, n()?, n()?]);
    ensure_some(units[2] > 0 && units[3] > 0)?;
    Some(Place { connector: p.next()?.into(), units, is_main: main != 0 })
}
fn ensure_some(ok: bool) -> Option<()> {
    ok.then_some(())
}

/// Where the Wayland desktop of this person has its screens.
fn places() -> Vec<Place> {
    if linux::on_x11() {
        return vec![];
    }
    let monitors = portal::monitors();
    let mut all = crate::outputs::list().unwrap_or_default();
    for p in &mut all {
        p.is_main = monitors.iter().any(|m| m.0 == (p.units[0], p.units[1]) && m.1);
    }
    if !all.iter().any(|p| p.is_main) {
        if let Some(p) = all.iter_mut().min_by_key(|p| (p.units[0], p.units[1])) {
            p.is_main = true;
        }
    }
    all
}

/// The computer as the service shows it, with whatever else the desktop of the person offers.
pub struct Seat {
    /// How it goes without the service, if at all.
    desktop: Option<Arc<dyn Machine>>,
    clip: Option<Arc<x::Clip>>,
    copied: Arc<Mutex<String>>,
    /// The service could not read the pictures of this graphics card.
    blind: AtomicBool,
}

impl Seat {
    pub fn new(desktop: Option<Arc<dyn Machine>>) -> Self {
        // Wayland desktops share what was copied with X11 programs, and only those may look at any time.
        let clip = if standing_by() || linux::on_x11() || std::env::var_os("DISPLAY").is_none() { None } else { x::Clip::start().ok() };
        Seat { desktop, clip, copied: Arc::default(), blind: AtomicBool::new(false) }
    }

    /// Whether the service has to show it. On X11 only when the monitors show another session.
    fn direct(&self) -> bool {
        if standing_by() || self.desktop.is_none() {
            return true;
        }
        installed() && !self.blind.load(Relaxed) && (!linux::on_x11() || elsewhere())
    }
    fn own(&self) -> Result<&Arc<dyn Machine>> {
        self.desktop.as_ref().context("This desktop cannot be opened from other devices.")
    }
}

/// Whether the monitors show another session than this one.
fn elsewhere() -> bool {
    let (Ok(mine), Ok(now)) = (std::env::var("XDG_VTNR"), std::fs::read_to_string("/sys/class/tty/tty0/active")) else { return false };
    now.trim() != format!("tty{mine}")
}

impl Machine for Seat {
    fn screens(&self) -> Result<Vec<Screen>> {
        if !self.direct() {
            return self.own()?.screens();
        }
        let look = || with(|s| ask(s, b"S")).map(|b| String::from_utf8_lossy(&b).lines().filter_map(read_screen).collect::<Vec<_>>());
        for i in 0..15 {
            let all = look()?;
            if !all.is_empty() {
                return Ok(all);
            }
            // They may just be switched off to save power.
            if i % 5 == 0 {
                with(|s| put(s, b"W"))?;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("No screen is switched on there.")
    }
    fn layout(&self) -> Vec<[i32; 4]> {
        if !self.direct() {
            return self.desktop.as_ref().map(|d| d.layout()).unwrap_or_default();
        }
        let b = with(|s| ask(s, b"S")).unwrap_or_default();
        String::from_utf8_lossy(&b).lines().filter_map(read_screen).map(|s| [s.x, s.y, s.w as i32, s.h as i32]).collect()
    }
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>> {
        if !self.direct() {
            return self.own()?.open(s);
        }
        let again = |e: anyhow::Error| if is_broken(&e) { e.context("The picture there is just starting.") } else { e };
        let mut f = connect().map_err(again)?;
        let b = ask(&mut f, &[b"O", s.id.as_bytes()].concat()).map_err(again)?;
        let n = |i: usize| b.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) as usize;
        let (w, h) = (n(0), n(4));
        ensure!(w > 0 && h > 0 && w <= net::MAX_SIDE && h <= net::MAX_SIDE, "odd screen");
        let mut r = Remote { f, shot: Shot::new(w, h) };
        // A card whose pictures cannot be read says so at once, and then the desktop has to do it.
        if self.desktop.is_some() {
            if let Err(e) = r.ask_for(200) {
                if is_broken(&e) {
                    return Err(again(e));
                }
                log(&format!("the service cannot see this screen: {e:#}"));
                self.blind.store(true, Relaxed);
                return Err(e);
            }
        }
        Ok(Box::new(r))
    }
    fn takes_files(&self) -> bool {
        !standing_by()
    }
    fn pick_files(&self) {
        if !standing_by() {
            linux::pick_files();
        }
    }
    fn input(&self, i: Input) {
        if self.direct() {
            let _ = with(|s| put(s, &write_input(i)));
        } else if let Some(d) = &self.desktop {
            d.input(i);
        }
    }
    fn set_clipboard(&self, text: &str) {
        if standing_by() {
            return;
        }
        match &self.clip {
            Some(c) if self.direct() => {
                *self.copied.lock().unwrap() = text.into();
                if let Err(e) = c.copy(text) {
                    log(&format!("clipboard: {e:#}"));
                }
            }
            _ => self.desktop.iter().for_each(|d| d.set_clipboard(text)),
        }
    }
    fn watch_clipboard(&self, s: &Session) {
        match &self.clip {
            Some(c) if self.direct() => xhost::watch_clip(c, &self.copied, s),
            _ => self.desktop.iter().for_each(|d| d.watch_clipboard(s)),
        }
    }
    fn sound(&self, s: &Session) {
        while s.live() && standing_by() {
            std::thread::sleep(Duration::from_millis(200));
        }
        linux::sound_while(s);
    }
    fn log(&self, text: &str) {
        log(text);
    }
    fn connected(&self, name: Option<&str>) {
        self.blind.store(false, Relaxed);
        if name.is_some() && self.direct() {
            let _ = with(|s| put(s, b"W"));
        }
        if let Some(d) = &self.desktop {
            d.connected(name);
        }
    }
    fn received(&self, file: &Path) {
        linux::received(file);
    }
}

/// A screen as the service sees it.
struct Remote {
    f: UnixStream,
    shot: Shot,
}

impl Remote {
    fn ask_for(&mut self, wait_ms: u32) -> Result<Got> {
        let b = ask(&mut self.f, &[b"N", &(wait_ms as i32).to_le_bytes()[..]].concat())?;
        read_shot(&b, &mut self.shot).context("unreadable picture")
    }
}

impl Source for Remote {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        self.ask_for(wait_ms).or(Ok(Got::Lost))
    }
}

// ---------------------------------------------------------------- in place of the app

/// Nobody new gets in, as there is nobody to ask.
struct Nobody;
impl PinDialog for Nobody {
    fn show(&self, _: &str, _: IpAddr, _: &str) {
        if let Some(s) = stream::current() {
            s.out.urgent(to_viewer::NOTE, "Nobody is signed in there.".into());
        }
    }
    fn hide(&self) {}
    fn refused(&self) -> bool {
        true
    }
}

/// While the person is not signed in: the screens and nothing else.
pub fn stand_by() -> Result<()> {
    STANDING_BY.store(true, Relaxed);
    log("standing by");
    let mut tries = 0;
    let l = loop {
        match TcpListener::bind((net::listen_on(), net::host_port())) {
            Ok(l) => break l,
            Err(e) if tries > 20 => return Err(e.into()),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
        tries += 1;
    };
    update::keep_current();
    std::thread::spawn(|| net::answer_discovery().inspect_err(|e| log(&format!("discovery: {e:#}"))));
    crate::account::keep_in_touch();
    stream::serve(l, Door::new(Box::new(Nobody)), Arc::new(Seat::new(None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_are_set_back_after_a_restart() {
        let c = Card { name: "wlan0".into(), users: 0, saved_power: false, asks_every: Some(1000) };
        assert_eq!(Card::read(c.write().trim_end()), Some(c.clone()));
        let c = Card { saved_power: true, asks_every: None, ..c };
        assert_eq!(Card::read(c.write().trim_end()), Some(c.clone()));
        assert_eq!((Card::read("wlan0"), Card::read("")), (Some(c), None));
    }

    #[test]
    fn places_survive_the_way() {
        let p = Place { connector: "HDMI-A-1".into(), units: [-1920, 0, 1920, 1080], is_main: true };
        assert_eq!(read_place(write_place(&p).trim_end()), Some(p));
        assert_eq!(read_place("1 0 0 0 5 X"), None);
        assert_eq!(read_place(""), None);
    }
}
