//! Encrypted link between the two machines, PIN pairing, discovery and file transfer.
//!
//! Pairing: SPAKE2 turns the 6-digit PIN into a strong key without exposing it to guessing by
//! an eavesdropper; the host then hands over a random 256-bit key. Every later connection is
//! Noise NNpsk0 with that key, so both sides are authenticated and each session has fresh keys.
use anyhow::{Context, Result, anyhow, bail, ensure};
use snow::{Builder, StatelessTransportState};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const PORT: u16 = 47820;
const MAGIC: &[u8; 4] = b"SS01";
const NOISE: &str = "Noise_NNpsk0_25519_AESGCM_BLAKE2s";
const ASK: &[u8] = b"REMOTE_DESKTOP?1";
const ANSWER: &[u8] = b"REMOTE_DESKTOP!1";
const RECORD: usize = 65535 - 16;
/// Largest picture, enough for several 4K screens side by side.
pub const MAX_SIDE: usize = 16384;
pub const MAX_PIXELS: usize = 100_000_000;
const MAX_MESSAGE: usize = 64 << 20;

pub type Id = [u8; 16];
pub type Key = [u8; 32];

/// Message kinds, host to viewer.
pub mod to_viewer {
    pub const HELLO: u8 = 1; // width u16, height u16, screen index u8, screen names by line
    pub const STATUS: u8 = 2; // text shown instead of the picture
    pub const TILES: u8 = 3; // one codec group
    pub const FRAME: u8 = 4; // frame id u32: everything before it belongs together
    pub const CHECK: u8 = 5; // u64 hash the viewer's picture must have
    pub const POINTER: u8 = 6; // visible u8, x i32, y i32
    pub const SHAPE: u8 = 7; // w, h, hot x, hot y as u16, then 0xAARRGGBB pixels
    pub const AUDIO: u8 = 8; // 48 kHz stereo s16le
    pub const STATS: u8 = 9; // frames/s, MB/s, average and worst delay in ms, link MB/s, motion frames
    pub const TAKEN: u8 = 10; // another device, named here, now shows the screen
    pub const NOTE: u8 = 11; // short message to show
    pub const ADDRESSES: u8 = 12; // where else this PC can be reached, comma separated
}
/// Message kinds, viewer to host.
pub mod to_host {
    pub const ACK: u8 = 33; // frame id u32
    pub const REFRESH: u8 = 34;
    pub const MOVE: u8 = 35; // x u16, y u16 in screen pixels
    pub const BUTTON: u8 = 36; // 0 left, 1 right, 2 middle, 3 back, 4 forward; down u8
    pub const WHEEL: u8 = 37; // horizontal i16, vertical i16 in 1/120 notches
    pub const KEY: u8 = 38; // evdev code u16, down u8
    pub const RELEASE: u8 = 39; // let go of all keys and buttons
    pub const SCREEN: u8 = 40; // index u8, 255 for all of them
    pub const AUDIO: u8 = 41; // on u8
    pub const NUDGE: u8 = 43; // dx i16, dy i16 in screen pixels, from wherever the pointer is
    pub const ATTENTION: u8 = 44; // Ctrl+Alt+Del
    pub const PICK: u8 = 42; // ask on the other computer which files to send
}
/// Both ways.
pub mod both {
    pub const PING: u8 = 64;
    pub const CLIPBOARD: u8 = 65; // utf-8, \n line ends
    pub const FILE_BEGIN: u8 = 66; // size u64, name
    pub const FILE_DATA: u8 = 67;
    pub const FILE_END: u8 = 68;
    pub const VERSION: u8 = 69; // of the program, so that the older one updates; answered by the viewer
    pub const ECHO: u8 = 70; // anything short, sent back as it is, to time the way there and back
    pub const HEALTH: u8 = 71; // a line about how the connection runs, from the viewer
}

// ---------------------------------------------------------------- saved identity and pairings

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    PathBuf::from(std::env::var_os(var).unwrap_or_else(|| ".".into()))
}

/// Every network, except in the trial installation, which must not make Windows ask about its firewall.
pub fn listen_on() -> &'static str {
    if trial() { "127.0.0.1" } else { "0.0.0.0" }
}

/// Being tested on a computer in use.
pub fn trial() -> bool {
    cfg!(feature = "dev") && std::env::var_os("REMOTE_DESKTOP_TRIAL").is_some()
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("REMOTE_DESKTOP_DIR").map(PathBuf::from).unwrap_or_else(|| if cfg!(windows) { home().join(".remote-desktop") } else { home().join(".config/remote-desktop") })
}

pub fn log(text: &str) {
    use std::io::Write;
    println!("{text}");
    let path = data_dir().join("log.txt");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 500_000) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        // In one piece, as others may write at the same time.
        let _ = f.write_all(format!("{t} {text}\n").as_bytes());
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let mut o = [0; N];
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    for (i, b) in o.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(o)
}

pub fn write_private(path: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(path.parent().context("no folder")?)?;
    // Its own for each writer, as there may be several at once.
    let tmp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(text.as_bytes())?;
    // Losing power right after this must not lose the pairings.
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).inspect_err(|_| drop(fs::remove_file(&tmp)))?;
    Ok(())
}

/// The file's text, or nothing if there is no such file. Not being able to read it is an error.
fn existing(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

pub fn my_id() -> Result<Id> {
    id_in(&data_dir().join("id"))
}

fn id_in(path: &Path) -> Result<Id> {
    // Only without a file is this a new computer: another identity would undo every pairing.
    if let Some(id) = existing(path)?.and_then(|s| unhex(s.trim())) {
        return Ok(id);
    }
    // Several parts of the program may get here at the same moment, at its very first start. Only one
    // can put its file in place; the others take that one.
    let mine: Id = rand::random();
    let tmp = path.with_extension(hex(&mine));
    write_private(&tmp, &hex(&mine))?;
    let first = fs::hard_link(&tmp, path).is_ok();
    let theirs = if first { None } else { existing(path)?.and_then(|s| unhex(s.trim())) };
    if first || theirs.is_some() {
        let _ = fs::remove_file(&tmp);
        return Ok(theirs.unwrap_or(mine));
    }
    // The file is damaged, or this disk knows no links.
    fs::rename(tmp, path)?;
    Ok(mine)
}

pub fn my_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "computer".into())
}

#[derive(Clone)]
pub struct Peer {
    pub id: Id,
    pub key: Key,
    /// Known addresses, best first, comma separated. "-" for a device that may open this one.
    pub addr: String,
    pub name: String,
}

pub fn peers() -> Vec<Peer> {
    read_peers().unwrap_or_default()
}

/// For changing the list: one that cannot be read must not be replaced by an empty one.
fn read_peers() -> Result<Vec<Peer>> {
    let text = existing(&data_dir().join("peers"))?.unwrap_or_default();
    Ok(text
        .lines()
        .filter_map(|l| {
            let mut p = l.splitn(4, ' ');
            Some(Peer { id: unhex(p.next()?)?, key: unhex(p.next()?)?, addr: p.next()?.into(), name: p.next()?.into() })
        })
        .collect())
}

impl Peer {
    /// It may open this computer. Otherwise this computer may open it.
    pub fn is_guest(&self) -> bool {
        self.addr == "-"
    }
}

/// Computers that this one can open.
pub fn devices() -> Vec<Peer> {
    peers().into_iter().filter(|p| !p.is_guest()).collect()
}

/// Devices that can open this computer.
pub fn guests() -> Vec<Peer> {
    peers().into_iter().filter(Peer::is_guest).collect()
}

/// A computer is here twice when it can be opened from here and may open this one.
pub fn save_peer(peer: Peer) -> Result<()> {
    let _one = CHANGING.lock().unwrap();
    let mut all = read_peers()?;
    all.retain(|p| p.id != peer.id || p.is_guest() != peer.is_guest());
    all.insert(0, peer);
    let text: String = all.iter().map(line).collect();
    write_private(&data_dir().join("peers"), &text)
}

static CHANGING: Mutex<()> = Mutex::new(());

/// Until when a new device may ask for a PIN. Otherwise nobody can make a window appear here.
static LETTING_IN: Mutex<Option<Instant>> = Mutex::new(None);

/// Lets one new device in within the next five minutes, or stops that.
pub fn let_in(on: bool) {
    *LETTING_IN.lock().unwrap() = on.then(|| Instant::now() + Duration::from_secs(300));
}
pub fn letting_in() -> bool {
    LETTING_IN.lock().unwrap().is_some_and(|t| t > Instant::now())
}

/// Both sides save both directions, so one PIN is enough for the two computers.
fn save_both(id: Id, key: Key, addr: String, name: String) -> Result<()> {
    save_peer(Peer { id, key, addr: "-".into(), name: name.clone() })?;
    save_peer(Peer { id, key, addr, name })
}

/// Gives a paired computer another name on this one.
pub fn rename_peer(id: &Id, name: &str) -> Result<()> {
    let _one = CHANGING.lock().unwrap();
    let mut all = read_peers()?;
    all.iter_mut().filter(|p| p.id == *id).for_each(|p| p.name = clean_name(name.as_bytes()));
    write_private(&data_dir().join("peers"), &all.iter().map(line).collect::<String>())
}

/// The account's other devices: each can open this one and be opened from it. `before` are those of the
/// list until now; whoever is not on it any more is forgotten.
pub fn set_members(now: &[(Id, Key, String)], before: &[Id]) -> Result<()> {
    let _one = CHANGING.lock().unwrap();
    let mut all = read_peers()?;
    all.retain(|p| !before.contains(&p.id) || now.iter().any(|n| n.0 == p.id));
    for (id, key, name) in now {
        for addr in ["-", ""] {
            match all.iter_mut().find(|p| p.id == *id && p.is_guest() == (addr == "-")) {
                Some(p) => (p.key, p.name) = (*key, name.clone()),
                None => all.push(Peer { id: *id, key: *key, addr: addr.into(), name: name.clone() }),
            }
        }
    }
    write_private(&data_dir().join("peers"), &all.iter().map(line).collect::<String>())
}

/// Where a computer can be reached. Unlike `save_peer` this does not make it the one opened last.
pub fn set_addresses(id: &Id, addr: &str) -> Result<()> {
    let _one = CHANGING.lock().unwrap();
    let mut all = read_peers()?;
    all.iter_mut().filter(|p| p.id == *id && !p.is_guest()).for_each(|p| p.addr = addr.into());
    write_private(&data_dir().join("peers"), &all.iter().map(line).collect::<String>())
}

pub fn forget_peer(id: &Id, guest: bool) -> Result<()> {
    let _one = CHANGING.lock().unwrap();
    let text: String = read_peers()?.iter().filter(|p| p.id != *id || p.is_guest() != guest).map(line).collect();
    write_private(&data_dir().join("peers"), &text)
}

fn line(p: &Peer) -> String {
    format!("{} {} {} {}\n", hex(&p.id), hex(&p.key), p.addr, p.name)
}

/// Names come from the other machine and end up in dialogs and files.
pub fn clean_name(b: &[u8]) -> String {
    let s: String = String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).take(40).collect();
    if s.trim().is_empty() { "unnamed".into() } else { s }
}

// ---------------------------------------------------------------- encrypted channel

/// Reading and writing share the connection. Windows would copy it by opening the program's own process,
/// which is closed to the person's programs, and so to itself.
pub type Link = Arc<TcpStream>;

pub struct Tx {
    s: Link,
    crypto: Arc<StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

pub struct Rx {
    s: Link,
    crypto: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    at: usize,
    /// When something last arrived, even if only a part of a message.
    pub heard: Arc<Mutex<Instant>>,
}

impl Tx {
    pub fn send(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        let mut head = [kind, 0, 0, 0, 0];
        head[1..].copy_from_slice(&(body.len() as u32).to_le_bytes());
        self.buf.clear();
        let first = body.len().min(RECORD - 5);
        let mut plain = Vec::with_capacity(first + 5);
        plain.extend_from_slice(&head);
        plain.extend_from_slice(&body[..first]);
        self.record(&plain)?;
        for c in body[first..].chunks(RECORD) {
            self.record(c)?;
        }
        (&*self.s).write_all(&self.buf)?;
        Ok(())
    }
    fn record(&mut self, plain: &[u8]) -> Result<()> {
        let at = self.buf.len();
        self.buf.resize(at + 2 + plain.len() + 16, 0);
        let n = self.crypto.write_message(self.nonce, plain, &mut self.buf[at + 2..])?;
        self.nonce += 1;
        self.buf[at..at + 2].copy_from_slice(&(n as u16).to_le_bytes());
        Ok(())
    }
}

impl Rx {
    pub fn recv(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut head = [0; 5];
        self.fill(&mut head)?;
        let n = u32::from_le_bytes(head[1..].try_into()?) as usize;
        ensure!(n <= MAX_MESSAGE, "message too large");
        let mut body = vec![0; n];
        self.fill(&mut body)?;
        Ok((head[0], body))
    }
    fn fill(&mut self, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            if self.at == self.plain.len() {
                let c = read_block(&self.s)?;
                *self.heard.lock().unwrap() = Instant::now();
                ensure!(c.len() >= 16, "short record");
                self.plain.resize(c.len(), 0);
                let n = self.crypto.read_message(self.nonce, &c, &mut self.plain)?;
                self.nonce += 1;
                self.plain.truncate(n);
                self.at = 0;
            }
            let n = (out.len() - done).min(self.plain.len() - self.at);
            out[done..done + n].copy_from_slice(&self.plain[self.at..self.at + n]);
            self.at += n;
            done += n;
        }
        Ok(())
    }
}

fn write_block(mut s: &TcpStream, b: &[u8]) -> Result<()> {
    let mut m = (b.len() as u16).to_le_bytes().to_vec();
    m.extend_from_slice(b);
    Ok(s.write_all(&m)?)
}

fn read_block(mut s: &TcpStream) -> Result<Vec<u8>> {
    let mut n = [0; 2];
    s.read_exact(&mut n)?;
    let mut b = vec![0; u16::from_le_bytes(n) as usize];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn read_byte(mut s: &TcpStream) -> Result<u8> {
    let mut b = [0];
    s.read_exact(&mut b)?;
    Ok(b[0])
}

fn prologue(mode: u8, id: &Id) -> Vec<u8> {
    [&MAGIC[..], &[mode], id].concat()
}

fn channel(s: &Link, c: StatelessTransportState) -> (Tx, Rx) {
    let crypto = Arc::new(c);
    (Tx { s: s.clone(), crypto: crypto.clone(), nonce: 0, buf: Vec::new() }, Rx { s: s.clone(), crypto, nonce: 0, plain: Vec::new(), at: 0, heard: Arc::new(Mutex::new(Instant::now())) })
}

fn noise(s: &TcpStream, start: bool, key: &Key, prologue: &[u8]) -> Result<StatelessTransportState> {
    let b = Builder::new(NOISE.parse()?).psk(0, key)?.prologue(prologue)?;
    let mut h = if start { b.build_initiator()? } else { b.build_responder()? };
    let (mut buf, mut sink) = ([0; 256], [0; 256]);
    for step in 0..2 {
        if (step == 0) == start {
            let n = h.write_message(&[], &mut buf)?;
            write_block(s, &buf[..n])?;
        } else {
            h.read_message(&read_block(s)?, &mut sink)?;
        }
    }
    Ok(h.into_stateless_transport_mode()?)
}

// ---------------------------------------------------------------- viewer side

pub const VIEW: u8 = b'V';
pub const FILES: u8 = b'F';
const PAIR: u8 = b'P';

fn dial(addr: SocketAddr) -> Result<Link> {
    prepare(TcpStream::connect_timeout(&addr, Duration::from_millis(1500))?)
}

fn prepare(s: TcpStream) -> Result<Link> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(4)))?;
    s.set_write_timeout(Some(Duration::from_secs(4)))?;
    Ok(Arc::new(s))
}

pub enum Dialed {
    Up(Tx, Rx, Link),
    /// The host answered but does not know this machine.
    NotPaired,
}

pub fn connect(addr: SocketAddr, mode: u8, key: &Key) -> Result<Dialed> {
    greet(dial(addr)?, mode, key)
}

/// Goes on with a connection that was only opened so far, which the other side takes no notice of.
pub fn enter(s: TcpStream, mode: u8, key: &Key) -> Result<Dialed> {
    let s = prepare(s)?;
    s.set_read_timeout(Some(Duration::from_millis(1500)))?;
    greet(s, mode, key)
}

fn greet(s: Link, mode: u8, key: &Key) -> Result<Dialed> {
    let hello = prologue(mode, &my_id()?);
    (&*s).write_all(&hello)?;
    if read_byte(&s)? != 1 {
        return Ok(Dialed::NotPaired);
    }
    let c = noise(&s, true, key, &hello)?;
    let (tx, rx) = channel(&s, c);
    Ok(Dialed::Up(tx, rx, s))
}

/// Asks the host to show a PIN. The returned stream waits for `finish_pairing`; nothing is returned
/// when nobody is letting new devices in there.
pub fn ask_pairing(addr: SocketAddr) -> Result<Option<(Link, String)>> {
    let s = dial(addr)?;
    (&*s).write_all(&prologue(PAIR, &my_id()?))?;
    write_block(&s, my_name().as_bytes())?;
    if read_byte(&s)? != 1 {
        return Ok(None);
    }
    let name = clean_name(&read_block(&s)?);
    Ok(Some((s, name)))
}

pub fn finish_pairing(s: Link, pin: &str) -> Result<Peer> {
    let addr = s.peer_addr()?;
    let id = my_id()?;
    let (state, msg) = Spake2::<Ed25519Group>::start_a(&Password::new(pin), &Identity::new(&id), &Identity::new(b"host"));
    write_block(&s, &msg)?;
    let key = state.finish(&read_block(&s)?).map_err(|e| anyhow!("{e}"))?;
    let key: Key = key.try_into().map_err(|_| anyhow!("bad key length"))?;
    let c = noise(&s, true, &key, &prologue(PAIR, &id)).map_err(|_| anyhow!("wrong PIN"))?;
    let (mut tx, mut rx) = channel(&s, c);
    let (_, m) = rx.recv()?;
    ensure!(m.len() >= 48, "bad pairing answer");
    let peer = Peer { id: m[..16].try_into()?, key: m[16..48].try_into()?, addr: addr.to_string(), name: clean_name(&m[48..]) };
    save_both(peer.id, peer.key, peer.addr.clone(), peer.name.clone())?;
    tx.send(both::PING, &[])?;
    // The other side hangs up once it has saved this too. Connecting earlier would ask for a PIN again.
    s.set_read_timeout(Some(Duration::from_secs(4)))?;
    while rx.recv().is_ok() {}
    Ok(peer)
}

/// Computers running the host on this LAN.
pub fn discover(wait: Duration) -> Result<Vec<(Id, String, SocketAddr)>> {
    let u = UdpSocket::bind("0.0.0.0:0")?;
    u.set_broadcast(true)?;
    let port = host_port();
    let mut sent = false;
    for to in ["255.255.255.255", "127.0.0.1"] {
        sent |= u.send_to(ASK, (to, port)).is_ok();
    }
    ensure!(sent, "no network");
    let (end, mut b, me) = (Instant::now() + wait, [0; 256], my_id()?);
    let mut found: Vec<(Id, String, SocketAddr)> = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        u.set_read_timeout(Some(left))?;
        let Ok((n, from)) = u.recv_from(&mut b) else { continue };
        if let Some(m) = b[..n].strip_prefix(ANSWER).filter(|m| m.len() >= 16) {
            let id: Id = m[..16].try_into()?;
            if id != me && !found.iter().any(|(i, ..)| *i == id) {
                found.push((id, clean_name(&m[16..]), SocketAddr::new(from.ip(), port)));
            }
        }
    }
    Ok(found)
}

pub fn host_port() -> u16 {
    std::env::var("REMOTE_DESKTOP_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(PORT)
}

// ---------------------------------------------------------------- host side

pub fn answer_discovery() -> Result<()> {
    let u = UdpSocket::bind((listen_on(), host_port()))?;
    let reply = [ANSWER, &my_id()?, my_name().as_bytes()].concat();
    let mut b = [0; 64];
    loop {
        // Windows reports an earlier unreachable reply as an error here; keep listening.
        if let Ok((n, from)) = u.recv_from(&mut b) {
            if &b[..n] == ASK && is_local(from.ip()) {
                let _ = u.send_to(&reply, from);
            }
        }
    }
}

/// Addresses this machine can be reached at: its LAN one and, if present, its Tailscale one.
pub fn my_addresses() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    // Connecting a UDP socket only picks the route; nothing is sent.
    for to in ["192.0.2.1:9", "100.100.100.100:9"] {
        let a = UdpSocket::bind("0.0.0.0:0").and_then(|u| u.connect(to).and_then(|()| u.local_addr()));
        if let Ok(a) = a.map(|a| a.ip()).map_err(drop).and_then(|a| if is_local(a) { Ok(a) } else { Err(()) }) {
            let a = SocketAddr::new(a, host_port()).to_string();
            if !v.contains(&a) {
                v.push(a);
            }
        }
    }
    v
}

pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        // 100.64.0.0/10 is what Tailscale and similar private networks use.
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local() || (a.octets()[0] == 100 && a.octets()[1] & 0xC0 == 64),
        IpAddr::V6(_) => false,
    }
}

/// Shows and withdraws the PIN on the host.
pub trait PinDialog: Send + Sync {
    fn show(&self, name: &str, from: IpAddr, pin: &str);
    fn hide(&self);
    /// The person closed the dialog, which refuses the device.
    fn refused(&self) -> bool;
}

struct Pending {
    id: Id,
    pin: String,
    tries: u32,
    until: Instant,
}

pub struct Door {
    pending: Mutex<Option<Pending>>,
    quiet_until: Mutex<Instant>,
    dialog: Box<dyn PinDialog>,
}

impl Door {
    pub fn new(dialog: Box<dyn PinDialog>) -> Self {
        Door { pending: Mutex::new(None), quiet_until: Mutex::new(Instant::now()), dialog }
    }

    /// Handles a new connection up to the point where it is trusted.
    pub fn admit(&self, s: TcpStream) -> Result<Option<(u8, Peer, Tx, Rx, Link)>> {
        let link = Arc::new(s);
        let mut s = &*link;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_secs(4)))?;
        s.set_write_timeout(Some(Duration::from_secs(4)))?;
        let mut hello = [0; 21];
        // Somebody only looked whether this computer is there.
        if s.peek(&mut hello)? == 0 {
            return Ok(None);
        }
        s.read_exact(&mut hello)?;
        ensure!(hello[..4] == MAGIC[..], "not a remote-desktop viewer");
        let (mode, id): (u8, Id) = (hello[4], hello[5..].try_into()?);
        match mode {
            VIEW | FILES => {
                let Some(peer) = guests().into_iter().find(|p| p.id == id) else {
                    s.write_all(&[0])?;
                    return Ok(None);
                };
                s.write_all(&[1])?;
                let c = noise(s, false, &peer.key, &hello)?;
                let (tx, rx) = channel(&link, c);
                Ok(Some((mode, peer, tx, rx, link)))
            }
            PAIR => {
                let r = self.pair(&link, id);
                if let Err(e) = &r {
                    let _ = s.write_all(&[0]);
                    bail!("pairing: {e}");
                }
                Ok(None)
            }
            _ => bail!("unknown mode"),
        }
    }

    fn pair(&self, link: &Link, id: Id) -> Result<()> {
        let mut s = &**link;
        let name = clean_name(&read_block(s)?);
        let from = s.peer_addr()?.ip();
        let known = self.pending.lock().unwrap().as_ref().is_some_and(|p| p.id == id && p.until > Instant::now());
        if !letting_in() && !known {
            s.write_all(&[0])?;
            return Ok(());
        }
        let pin = {
            let mut p = self.pending.lock().unwrap();
            if p.as_ref().is_some_and(|p| self.dialog.refused() || p.until < Instant::now()) {
                if self.dialog.refused() {
                    let_in(false);
                    *self.quiet_until.lock().unwrap() = Instant::now() + Duration::from_secs(30);
                }
                self.dialog.hide();
                *p = None;
            }
            match &*p {
                Some(p) if p.id == id => p.pin.clone(),
                Some(_) => bail!("another device is pairing"),
                None => {
                    ensure!(*self.quiet_until.lock().unwrap() <= Instant::now(), "refused a moment ago");
                    let pin = format!("{:06}", rand::random_range(0..1_000_000u32));
                    self.dialog.show(&name, from, &pin);
                    *p = Some(Pending { id, pin: pin.clone(), tries: 0, until: Instant::now() + Duration::from_secs(120) });
                    pin
                }
            }
        };
        s.write_all(&[1])?;
        write_block(s, my_name().as_bytes())?;
        s.set_read_timeout(Some(Duration::from_secs(120)))?;
        let theirs = read_block(s)?;
        s.set_read_timeout(Some(Duration::from_secs(4)))?;
        {
            // Counted before checking, so dropping the connection does not give free guesses.
            let mut p = self.pending.lock().unwrap();
            let q = p.as_mut().filter(|q| q.id == id && q.pin == pin && q.until > Instant::now()).context("PIN expired")?;
            ensure!(!self.dialog.refused(), "refused");
            q.tries += 1;
            if q.tries >= 3 {
                // No new PIN by itself, or a program could go on guessing.
                *p = None;
                let_in(false);
            }
        }
        let (state, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(&pin), &Identity::new(&id), &Identity::new(b"host"));
        let key: Key = state.finish(&theirs).map_err(|e| anyhow!("{e}"))?.try_into().map_err(|_| anyhow!("bad key length"))?;
        write_block(s, &msg)?;
        let c = noise(s, false, &key, &prologue(PAIR, &id));
        if c.is_err() && self.pending.lock().unwrap().is_none() {
            self.dialog.hide();
        }
        let (mut tx, mut rx) = channel(link, c.map_err(|_| anyhow!("wrong PIN"))?);
        let new: Key = rand::random();
        tx.send(both::PING, &[&my_id()?[..], &new, my_name().as_bytes()].concat())?;
        rx.recv()?;
        save_both(id, new, SocketAddr::new(from, PORT).to_string(), name)?;
        let_in(false);
        *self.pending.lock().unwrap() = None;
        self.dialog.hide();
        Ok(())
    }
}

// ---------------------------------------------------------------- outgoing queue

#[derive(Default)]
struct Queues {
    /// Input, pointer, clipboard; then picture; then files.
    q: [VecDeque<(u8, Vec<u8>)>; 3],
    closed: bool,
}

/// Messages waiting to be sent. Small urgent ones overtake the picture, which overtakes files.
#[derive(Default)]
pub struct Outbox {
    pub health: crate::health::Health,
    q: Mutex<Queues>,
    cv: Condvar,
}

impl Outbox {
    pub fn urgent(&self, kind: u8, body: Vec<u8>) {
        self.push(0, kind, body)
    }
    pub fn video(&self, kind: u8, body: Vec<u8>) {
        self.push(1, kind, body)
    }
    fn push(&self, lane: usize, kind: u8, body: Vec<u8>) {
        let mut q = self.q.lock().unwrap();
        if !q.closed {
            q.q[lane].push_back((kind, body));
            self.cv.notify_all();
        }
    }
    /// Waits for room, so a large file never piles up in memory. False once closed.
    pub fn file(&self, kind: u8, body: Vec<u8>) -> bool {
        let mut q = self.q.lock().unwrap();
        while q.q[2].len() >= 4 && !q.closed {
            q = self.cv.wait(q).unwrap();
        }
        if !q.closed {
            q.q[2].push_back((kind, body));
            self.cv.notify_all();
        }
        !q.closed
    }
    /// Whether a file is on its way, which a new connection would cut off.
    pub fn has_files(&self) -> bool {
        !self.q.lock().unwrap().q[2].is_empty()
    }
    pub fn close(&self) {
        self.q.lock().unwrap().closed = true;
        self.cv.notify_all();
    }
    /// Sends until closed or the link fails. An idle link carries a ping every 500 ms.
    pub fn run(&self, tx: &mut Tx) -> Result<()> {
        loop {
            let m = {
                let mut q = self.q.lock().unwrap();
                loop {
                    if q.closed {
                        return Ok(());
                    }
                    if let Some(m) = q.q.iter_mut().find_map(VecDeque::pop_front) {
                        break m;
                    }
                    let (g, t) = self.cv.wait_timeout(q, Duration::from_millis(500)).unwrap();
                    q = g;
                    if t.timed_out() {
                        break (both::PING, vec![]);
                    }
                }
            };
            self.cv.notify_all();
            let began = Instant::now();
            tx.send(m.0, &m.1)?;
            self.health.took("send", began.elapsed());
        }
    }
}

// ---------------------------------------------------------------- files

pub fn send_file(path: &Path, put: &mut dyn FnMut(u8, Vec<u8>) -> Result<()>) -> Result<()> {
    let mut f = fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let meta = f.metadata()?;
    ensure!(meta.is_file(), "{} is a folder; send files or a zip", path.display());
    let name = path.file_name().context("no file name")?.to_string_lossy();
    put(both::FILE_BEGIN, [&meta.len().to_le_bytes()[..], name.as_bytes()].concat())?;
    loop {
        let mut b = vec![0; 256 << 10];
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        b.truncate(n);
        put(both::FILE_DATA, b)?;
    }
    put(both::FILE_END, vec![])
}

pub fn downloads() -> PathBuf {
    let d = std::env::var_os("REMOTE_DESKTOP_DOWNLOADS").map(PathBuf::from).unwrap_or_else(|| home().join("Downloads"));
    if d.is_dir() { d } else { home() }
}

/// Receives files into Downloads. Never overwrites, never leaves the folder.
#[derive(Default)]
pub struct Inbox {
    now: Option<(fs::File, PathBuf, String, u64)>,
}

fn safe_name(n: &str) -> String {
    let n = n.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = n.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).take(150).collect();
    let s = s.trim_matches(['.', ' ']).to_owned();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let device = matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL") || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")));
    if s.is_empty() || device { format!("file_{s}") } else { s }
}

impl Inbox {
    /// Returns the finished file's path when one is complete.
    pub fn take(&mut self, kind: u8, body: &[u8]) -> Result<Option<PathBuf>> {
        match kind {
            both::FILE_BEGIN => {
                self.abandon();
                ensure!(body.len() > 8, "bad file header");
                let name = safe_name(&String::from_utf8_lossy(&body[8..]));
                let part = downloads().join(format!(".{:016x}.part", rand::random::<u64>()));
                let f = fs::OpenOptions::new().write(true).create_new(true).open(&part)?;
                self.now = Some((f, part, name, u64::from_le_bytes(body[..8].try_into()?)));
            }
            both::FILE_DATA => {
                let (f, .., left) = self.now.as_mut().context("no file open")?;
                *left = left.checked_sub(body.len() as u64).context("file longer than announced")?;
                f.write_all(body)?;
            }
            both::FILE_END => {
                let (_, _, _, left) = self.now.as_ref().context("no file open")?;
                ensure!(*left == 0, "file is incomplete");
                let (f, part, name, _) = self.now.take().unwrap();
                f.sync_all()?;
                drop(f);
                let (stem, ext) = match name.rfind('.') {
                    Some(i) if i > 0 => name.split_at(i),
                    _ => (&*name, ""),
                };
                for n in 0..1000 {
                    let to = downloads().join(if n == 0 { name.clone() } else { format!("{stem} ({n}){ext}") });
                    // Reserving the name first keeps an existing file safe.
                    if fs::OpenOptions::new().write(true).create_new(true).open(&to).is_ok() {
                        fs::rename(&part, &to)?;
                        return Ok(Some(to));
                    }
                }
                bail!("no free name for {name}");
            }
            _ => {}
        }
        Ok(None)
    }
    fn abandon(&mut self) {
        if let Some((f, part, ..)) = self.now.take() {
            drop(f);
            let _ = fs::remove_file(part);
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.abandon();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_in_the_folder() {
        for (a, b) in [("../../etc/passwd", "passwd"), ("C:\\Windows\\x.dll", "x.dll"), ("..", "file_"), ("a:b?.txt", "a_b_.txt"), ("NUL.txt", "file_NUL.txt"), ("été.pdf", "été.pdf"), (".bashrc", "bashrc")] {
            assert_eq!(safe_name(a), b);
        }
    }

    #[test]
    fn one_identity_however_many_ask_first() {
        let dir = std::env::temp_dir().join(format!("rd-id-{}", std::process::id()));
        for i in 0..50 {
            let path = dir.join(i.to_string()).join("id");
            let start = std::sync::Barrier::new(8);
            let ids: Vec<Id> = std::thread::scope(|s| (0..8).map(|_| s.spawn(|| (start.wait(), id_in(&path).unwrap()).1)).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect());
            assert!(ids.iter().all(|i| *i == ids[0]) && id_in(&path).unwrap() == ids[0]);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_lan_addresses() {
        assert!(is_local("192.168.1.4".parse().unwrap()));
        assert!(is_local("10.0.0.4".parse().unwrap()));
        assert!(is_local("100.127.46.62".parse().unwrap()));
        assert!(!is_local("100.200.1.1".parse().unwrap()));
        assert!(!is_local("8.8.8.8".parse().unwrap()));
    }
}
