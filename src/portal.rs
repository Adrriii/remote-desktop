//! The desktop's own door for remote control on Linux (XDG desktop portal). The person allows it once;
//! what comes back then lets later connections in without asking again.
use crate::net;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

type Options = HashMap<&'static str, Value<'static>>;
type Answer = (u32, HashMap<String, OwnedValue>);

struct Bus {
    conn: Connection,
    /// Questions asked to the desktop, by the path their answer comes from.
    waiting: Mutex<HashMap<String, mpsc::Sender<Answer>>>,
    session: Mutex<Option<Arc<Inner>>>,
}

fn bus() -> Result<&'static Bus> {
    static BUS: OnceLock<Bus> = OnceLock::new();
    static STARTING: Mutex<()> = Mutex::new(());
    let _one = STARTING.lock().unwrap();
    if let Some(b) = BUS.get() {
        return Ok(b);
    }
    let conn = zbus::blocking::connection::Builder::session().and_then(|b| b.method_timeout(Duration::from_secs(10)).build()).context("This desktop session has no message bus.")?;
    // Newer desktops then show the app's name when they ask. Older ones do not know this call.
    let _ = conn.call_method(Some(DESKTOP), PATH, Some("org.freedesktop.host.portal.Registry"), "Register", &("remote-desktop", Options::new()));
    let rule = zbus::MatchRule::builder().msg_type(Type::Signal).path_namespace(PATH)?.build();
    let signals = MessageIterator::for_match_rule(rule, &conn, Some(256))?;
    let b = BUS.get_or_init(|| Bus { conn, waiting: Mutex::default(), session: Mutex::default() });
    std::thread::spawn(move || signals.flatten().for_each(|m| b.signal(&m)));
    // When the desktop's side restarts, what it shared before is gone.
    let rule = zbus::MatchRule::builder().msg_type(Type::Signal).sender("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(0, DESKTOP)?.build();
    let owners = MessageIterator::for_match_rule(rule, &b.conn, Some(16))?;
    std::thread::spawn(move || {
        for m in owners.flatten() {
            if m.body().deserialize::<(String, String, String)>().is_ok_and(|(_, old, _)| !old.is_empty()) {
                b.waiting.lock().unwrap().clear();
                if let Some(s) = &*b.session.lock().unwrap() {
                    s.closed.store(true, Relaxed);
                }
            }
        }
    });
    Ok(b)
}

impl Bus {
    fn signal(&self, m: &zbus::Message) {
        let head = m.header();
        let (Some(path), Some(member)) = (head.path(), head.member()) else { return };
        // The desktop's inner side sends the same news on the same path. Answering a paste for both
        // crashes it.
        if !head.interface().is_some_and(|i| i.starts_with("org.freedesktop.portal.")) {
            return;
        }
        let session = self.session.lock().unwrap().clone().filter(|s| !s.closed.load(Relaxed));
        let ours = |p: &ObjectPath| session.clone().filter(|s| s.path.as_str() == p.as_str());
        match member.as_str() {
            "Response" => {
                if let (Some(to), Ok(a)) = (self.waiting.lock().unwrap().remove(path.as_str()), m.body().deserialize::<Answer>()) {
                    let _ = to.send(a);
                }
            }
            "Closed" => {
                if let Some(s) = ours(path) {
                    s.closed.store(true, Relaxed);
                }
            }
            "SelectionOwnerChanged" => {
                let Ok((p, o)) = m.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>() else { return };
                let own = o.get("session_is_owner").is_some_and(|v| matches!(**v, Value::Bool(true)));
                let kinds = o.get("mime_types").map(|v| strings(v)).unwrap_or_default();
                // Password managers mark what should not leave the machine.
                let private = kinds.iter().any(|k| k == "x-kde-passwordManagerHint");
                if let (Some(s), Some(kind)) = (ours(&p), TEXT.iter().find(|t| kinds.iter().any(|k| k == *t)).filter(|_| !own && !private)) {
                    std::thread::spawn(move || s.read_clipboard(kind));
                }
            }
            "SelectionTransfer" => {
                let Ok((p, _, serial)) = m.body().deserialize::<(OwnedObjectPath, String, u32)>() else { return };
                if let Some(s) = ours(&p) {
                    std::thread::spawn(move || s.write_clipboard(serial));
                }
            }
            _ => {}
        }
    }

    /// Calls a method whose answer comes later, after the person was asked if need be.
    fn ask<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, interface: &str, method: &str, wait: Duration, body: impl FnOnce(Options) -> (Options, Box<dyn FnOnce(Options) -> B>)) -> Result<HashMap<String, OwnedValue>> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let token = format!("rd{}_{}", std::process::id(), COUNT.fetch_add(1, Relaxed));
        let me = self.conn.unique_name().context("no name on the bus")?.trim_start_matches(':').replace('.', "_");
        let path = format!("{PATH}/request/{me}/{token}");
        let (tx, rx) = mpsc::channel();
        self.waiting.lock().unwrap().insert(path.clone(), tx);
        let (mut options, build) = body(Options::new());
        options.insert("handle_token", Value::from(token));
        let r = self.conn.call_method(Some(DESKTOP), PATH, Some(interface), method, &build(options));
        let done = r.map_err(|e| anyhow!("The desktop does not allow this: {e}")).and_then(|_| rx.recv_timeout(wait).map_err(|_| anyhow!("Nobody answered on that computer.")));
        self.waiting.lock().unwrap().remove(&path);
        match done? {
            (0, results) => Ok(results),
            (1, _) => bail!("Sharing was refused on that computer."),
            _ => bail!("The desktop ended the request."),
        }
    }

    fn property(&self, interface: &str, name: &str) -> Option<u32> {
        let m = self.conn.call_method(Some(DESKTOP), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(interface, name)).ok()?;
        let v: OwnedValue = m.body().deserialize().ok()?;
        number(&v).map(|n| n as u32)
    }
}

/// Whether this desktop can let other devices control it at all.
pub fn possible() -> bool {
    static YES: AtomicBool = AtomicBool::new(false);
    if !YES.load(Relaxed) && bus().is_ok_and(|b| b.property(REMOTE, "version").is_some() && b.property(CAST, "version").is_some()) {
        YES.store(true, Relaxed);
    }
    YES.load(Relaxed)
}

/// Whether other devices can open this computer: see `agent::sharing`.
pub fn standing() -> &'static str {
    match () {
        _ if !possible() => "no",
        _ if token_file().exists() => "ready",
        _ if bus().ok().and_then(|b| b.property(REMOTE, "version")).unwrap_or(1) < 2 => "asks",
        _ => "ask",
    }
}

/// Keeps the computer and its screens on until dropped.
pub struct Awake(OwnedObjectPath);

pub fn stay_awake() -> Option<Awake> {
    let mut o = Options::new();
    o.insert("reason", Value::from("A remote-desktop session is open"));
    // 4 is sleeping, 8 is being idle.
    let m = bus().ok()?.conn.call_method(Some(DESKTOP), PATH, Some("org.freedesktop.portal.Inhibit"), "Inhibit", &("", 12u32, o)).ok()?;
    Some(Awake(m.body().deserialize().ok()?))
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Ok(b) = bus() {
            let _ = b.conn.call_method(Some(DESKTOP), &self.0, Some("org.freedesktop.portal.Request"), "Close", &());
        }
    }
}

fn token_file() -> std::path::PathBuf {
    net::data_dir().join("sharing")
}

// ---------------------------------------------------------------- reading answers

fn inner<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    if let Value::Value(v) = v { inner(v) } else { v }
}

fn number(v: &Value) -> Option<i64> {
    match inner(v) {
        Value::U32(n) => Some(*n as i64),
        Value::I32(n) => Some(*n as i64),
        _ => None,
    }
}

fn strings(v: &Value) -> Vec<String> {
    let text = |v: &Value| if let Value::Str(s) = inner(v) { Some(s.to_string()) } else { None };
    match inner(v) {
        Value::Array(a) => a.iter().filter_map(text).collect(),
        // Some desktops wrap the list once more.
        Value::Structure(s) => s.fields().first().map(strings).unwrap_or_default(),
        v => text(v).into_iter().collect(),
    }
}

fn pair(v: &Value) -> Option<(i32, i32)> {
    let Value::Structure(s) = inner(v) else { return None };
    Some((number(s.fields().first()?)? as i32, number(s.fields().get(1)?)? as i32))
}

/// A shared screen: its stream, and its place and size in the desktop's own units.
#[derive(Clone, Debug, PartialEq)]
pub struct Shared {
    pub node: u32,
    pub at: (i32, i32),
    pub size: (i32, i32),
}

fn shared(v: &Value) -> Vec<Shared> {
    let Value::Array(all) = inner(v) else { return vec![] };
    all.iter()
        .filter_map(|s| {
            let Value::Structure(s) = inner(s) else { return None };
            let Value::Dict(d) = inner(s.fields().get(1)?) else { return None };
            let get = |key: &str| d.iter().find(|(k, _)| matches!(inner(k), Value::Str(s) if s.as_str() == key)).and_then(|(_, v)| pair(v));
            Some(Shared { node: number(s.fields().first()?)? as u32, at: get("position").unwrap_or_default(), size: get("size").unwrap_or_default() })
        })
        .collect()
}

// ---------------------------------------------------------------- a session

struct Inner {
    path: OwnedObjectPath,
    closed: AtomicBool,
    /// Text to hand to programs here that paste.
    text: Mutex<String>,
    copied: Mutex<Option<Box<dyn Fn(String) + Send>>>,
}

pub struct Session {
    s: Arc<Inner>,
    pub screens: Vec<Shared>,
    pub clipboard: bool,
}

impl Session {
    /// Asks the desktop to share its screens, mouse and keyboard. The person sees its question
    /// unless they have allowed it before.
    pub fn open(wait: Duration) -> Result<Self> {
        let b = bus()?;
        ensure!(possible(), "This desktop does not let other devices control it. GNOME and KDE Plasma do.");
        let soon = Duration::from_secs(10);
        let r = b.ask(REMOTE, "CreateSession", soon, |mut o| {
            o.insert("session_handle_token", Value::from(format!("rd{:08x}", rand::random::<u32>())));
            (o, Box::new(|o| (o,)))
        })?;
        let path = r.get("session_handle").map(|v| strings(v)).and_then(|s| s.into_iter().next()).context("the desktop gave no session")?;
        let path: OwnedObjectPath = ObjectPath::try_from(path)?.into();
        let s = Arc::new(Inner { path: path.clone(), closed: AtomicBool::new(false), text: Mutex::default(), copied: Mutex::default() });
        *b.session.lock().unwrap() = Some(s.clone());
        // Dropping it on any failure below closes it again.
        let mut session = Session { s, screens: vec![], clipboard: false };

        let keeps = b.property(REMOTE, "version").unwrap_or(1) >= 2;
        let token = std::fs::read_to_string(token_file()).ok().filter(|_| keeps);
        let p = path.clone();
        b.ask(REMOTE, "SelectDevices", soon, move |mut o| {
            o.insert("types", Value::from(3u32)); // keyboard and pointer
            if keeps {
                o.insert("persist_mode", Value::from(2u32)); // until taken back
                if let Some(t) = token {
                    o.insert("restore_token", Value::from(t));
                }
            }
            (o, Box::new(move |o| (p, o)))
        })?;
        let modes = b.property(CAST, "AvailableCursorModes").unwrap_or(1);
        let p = path.clone();
        b.ask(CAST, "SelectSources", soon, move |mut o| {
            o.insert("types", Value::from(1u32)); // whole screens
            o.insert("multiple", Value::from(true));
            // The pointer beside the picture, or else in it.
            o.insert("cursor_mode", Value::from(if modes & 4 != 0 { 4u32 } else { 2 }));
            (o, Box::new(move |o| (p, o)))
        })?;
        let _ = b.conn.call_method(Some(DESKTOP), PATH, Some(CLIPBOARD), "RequestClipboard", &(&path, Options::new()));
        let r = b.ask(REMOTE, "Start", wait, move |o| (o, Box::new(move |o| (path, "", o))))?;
        session.screens = r.get("streams").map(|v| shared(v)).unwrap_or_default();
        session.clipboard = r.get("clipboard_enabled").is_some_and(|v| matches!(inner(v), Value::Bool(true)));
        // GNOME leaves the switch for mouse and keyboard off until the person turns it on. Such an
        // answer is not kept, so that it asks again.
        if r.get("devices").and_then(|v| number(v)).unwrap_or(0) & 3 != 3 {
            let _ = std::fs::remove_file(token_file());
            bail!("The mouse and keyboard were not allowed on that computer. Turn on \"Allow Remote Interaction\" there before you choose Share.");
        }
        ensure!(!session.screens.is_empty(), "No screen was chosen on that computer.");
        // Good for one use; each session brings the next one.
        match r.get("restore_token").map(|v| strings(v)).and_then(|s| s.into_iter().next()) {
            Some(t) => net::write_private(&token_file(), &t)?,
            None => {
                let _ = std::fs::remove_file(token_file());
            }
        }
        Ok(session)
    }

    pub fn is_closed(&self) -> bool {
        self.s.closed.load(Relaxed)
    }

    /// A connection to the pictures, one for each screen.
    pub fn pipewire(&self) -> Result<std::os::fd::OwnedFd> {
        let m = bus()?.conn.call_method(Some(DESKTOP), PATH, Some(CAST), "OpenPipeWireRemote", &(&self.s.path, Options::new()))?;
        let fd: OwnedFd = m.body().deserialize()?;
        Ok(fd.into())
    }

    /// Waits until the desktop has taken it: it handles calls side by side, so keys sent without
    /// waiting can change places.
    fn notify<A: serde::Serialize + zbus::zvariant::DynamicType>(&self, method: &str, args: impl FnOnce(&OwnedObjectPath, Options) -> A) {
        let Ok(b) = bus() else { return };
        if let Err(e) = b.conn.call_method(Some(DESKTOP), PATH, Some(REMOTE), method, &args(&self.s.path, Options::new())) {
            if !self.is_closed() {
                net::log(&format!("{method}: {e}"));
            }
        }
    }
    /// In the units of that screen.
    pub fn move_to(&self, node: u32, x: f64, y: f64) {
        self.notify("NotifyPointerMotionAbsolute", |s, o| (s.clone(), o, node, x, y));
    }
    pub fn move_by(&self, x: f64, y: f64) {
        self.notify("NotifyPointerMotion", |s, o| (s.clone(), o, x, y));
    }
    /// Linux button and key codes.
    pub fn button(&self, code: i32, down: bool) {
        self.notify("NotifyPointerButton", |s, o| (s.clone(), o, code, down as u32));
    }
    pub fn key(&self, code: i32, down: bool) {
        self.notify("NotifyKeyboardKeycode", |s, o| (s.clone(), o, code, down as u32));
    }
    /// Whole notches, down and right positive.
    pub fn notches(&self, sideways: bool, n: i32) {
        self.notify("NotifyPointerAxisDiscrete", |s, o| (s.clone(), o, sideways as u32, n));
    }
    /// A distance, as from a touchpad.
    pub fn scroll(&self, x: f64, y: f64) {
        self.notify("NotifyPointerAxis", |s, o| (s.clone(), o, x, y));
    }

    // ------------------------------------------------------------ clipboard

    /// Makes `text` what programs here paste.
    pub fn copy(&self, text: &str) -> Result<()> {
        *self.s.text.lock().unwrap() = text.into();
        let mut o = Options::new();
        o.insert("mime_types", Value::from(TEXT.to_vec()));
        bus()?.conn.call_method(Some(DESKTOP), PATH, Some(CLIPBOARD), "SetSelection", &(&self.s.path, o))?;
        Ok(())
    }

    /// Calls `f` with every text that is copied here from now on.
    pub fn when_copied(&self, f: impl Fn(String) + Send + 'static) {
        *self.s.copied.lock().unwrap() = Some(Box::new(f));
    }
}

/// Some desktops hand out pipes that do not wait.
fn pipe(fd: OwnedFd) -> Result<std::fs::File> {
    let fd = std::os::fd::OwnedFd::from(fd);
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(&fd, flags - rustix::fs::OFlags::NONBLOCK)?;
    Ok(fd.into())
}

impl Inner {
    fn read_clipboard(&self, kind: &str) {
        let read = || -> Result<String> {
            let m = bus()?.conn.call_method(Some(DESKTOP), PATH, Some(CLIPBOARD), "SelectionRead", &(&self.path, kind))?;
            let mut b = Vec::new();
            pipe(m.body().deserialize()?)?.take(4 << 20).read_to_end(&mut b)?;
            Ok(String::from_utf8_lossy(&b).into_owned())
        };
        match read() {
            Ok(t) if !t.is_empty() => {
                if let Some(f) = &*self.copied.lock().unwrap() {
                    f(t);
                }
            }
            Ok(_) => {}
            Err(e) => net::log(&format!("clipboard: {e:#}")),
        }
    }

    fn write_clipboard(&self, serial: u32) {
        let write = || -> Result<()> {
            let m = bus()?.conn.call_method(Some(DESKTOP), PATH, Some(CLIPBOARD), "SelectionWrite", &(&self.path, serial))?;
            let text = self.text.lock().unwrap().clone();
            pipe(m.body().deserialize()?)?.write_all(text.as_bytes())?;
            Ok(())
        };
        let r = write();
        if let Ok(b) = bus() {
            let _ = b.conn.call_method(Some(DESKTOP), PATH, Some(CLIPBOARD), "SelectionWriteDone", &(&self.path, serial, r.is_ok()));
        }
        if let Err(e) = r {
            net::log(&format!("clipboard: {e:#}"));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(b) = bus() {
            if !self.s.closed.swap(true, Relaxed) {
                let _ = b.conn.call_method(Some(DESKTOP), self.s.path.as_str(), Some("org.freedesktop.portal.Session"), "Close", &());
            }
        }
    }
}

// ---------------------------------------------------------------- names

/// Position, whether it is the main one, and the name of each monitor, where the desktop tells.
pub fn monitors() -> Vec<((i32, i32), bool, String)> {
    type Connector = (String, String, String, String);
    type Properties = HashMap<String, OwnedValue>;
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, Properties);
    type Monitor = (Connector, Vec<Mode>, Properties);
    type Logical = (i32, i32, f64, u32, bool, Vec<Connector>, Properties);
    let ask = || -> Result<Vec<_>> {
        let name = "org.gnome.Mutter.DisplayConfig";
        let m = bus()?.conn.call_method(Some(name), "/org/gnome/Mutter/DisplayConfig", Some(name), "GetCurrentState", &())?;
        let (_, monitors, logical, _): (u32, Vec<Monitor>, Vec<Logical>, Properties) = m.body().deserialize()?;
        let name_of = |c: &Connector| monitors.iter().find(|m| m.0 == *c).and_then(|m| strings(m.2.get("display-name")?).into_iter().next()).unwrap_or_else(|| c.2.clone());
        Ok(logical.iter().map(|l| ((l.0, l.1), l.4, l.5.first().map(name_of).unwrap_or_default())).collect())
    };
    ask().unwrap_or_default()
}