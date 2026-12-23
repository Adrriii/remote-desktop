//! Viewer logic without any window: finds the PC, pairs, stays connected, decodes the picture.
use crate::codec::{Canvas, Frame, Rect, decode};
use crate::net::{self, Dialed, Inbox, Outbox, both, to_host, to_viewer};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

pub struct View {
    pub frame: Frame,
    /// Areas changed since the window last took them.
    pub damage: Vec<Rect>,
    /// Frame to acknowledge once shown.
    pub ack: Option<u32>,
    /// Shown over the picture when set.
    pub status: Option<String>,
    /// Waiting for the PIN to be typed.
    pub ask_pin: bool,
    pub stats: String,
    pub pointer: (bool, i32, i32),
    pub pointer_new: bool,
    /// width, height, hot x, hot y, pixels
    pub shape: Option<(usize, usize, i32, i32, Vec<u32>)>,
    pub clipboard: Option<String>,
    pub checks: (u32, u32),
}

pub struct Client {
    pub view: Mutex<View>,
    pub out: Mutex<Arc<Outbox>>,
    pub audio: AtomicBool,
    pub wake: Box<dyn Fn() + Send + Sync>,
    /// Another device has the screen; stay away until asked back.
    pub paused: AtomicBool,
    pin: Mutex<Option<String>>,
    pin_cv: Condvar,
}

fn fnv(px: &[u32]) -> u64 {
    // Rows are hashed in parallel, then combined in order.
    let parts: Vec<u64> = px.par_chunks(1 << 16).map(|c| c.iter().fold(0xcbf2_9ce4_8422_2325, |h, &p| (h ^ p as u64).wrapping_mul(0x100_0000_01b3))).collect();
    parts.iter().fold(0xcbf2_9ce4_8422_2325, |h, &p| (h ^ p).wrapping_mul(0x100_0000_01b3).rotate_left(17))
}

pub fn picture_hash(f: &Frame) -> u64 {
    fnv(&f.px)
}

impl Client {
    pub fn new(wake: Box<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Client {
            view: Mutex::new(View {
                frame: Frame::new(1920, 1200),
                damage: vec![],
                ack: None,
                status: Some("Looking for your PC...".into()),
                ask_pin: false,
                stats: String::new(),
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
            pin: Mutex::new(None),
            pin_cv: Condvar::new(),
        })
    }

    pub fn send(&self, kind: u8, body: &[u8]) {
        self.out.lock().unwrap().urgent(kind, body.to_vec());
    }

    pub fn enter_pin(&self, pin: String) {
        *self.pin.lock().unwrap() = Some(pin);
        self.pin_cv.notify_all();
    }

    fn status(&self, s: &str) {
        let mut v = self.view.lock().unwrap();
        if v.status.as_deref() != Some(s) {
            v.status = Some(s.into());
            drop(v);
            (self.wake)();
        }
    }

    /// Runs forever. `host` skips discovery.
    pub fn run(self: &Arc<Self>, host: Option<String>) {
        let mut note = String::new();
        loop {
            while self.paused.load(Relaxed) {
                self.status("Your PC is now shown on another device.\nPress Enter to bring it back here.");
                std::thread::sleep(Duration::from_millis(100));
            }
            match self.once(host.as_deref(), &note) {
                Ok(n) => note = n,
                Err(e) => {
                    eprintln!("{e:#}");
                    note.clear();
                    self.status("Reconnecting to your PC...");
                    std::thread::sleep(Duration::from_millis(400));
                }
            }
        }
    }

    fn once(self: &Arc<Self>, host: Option<&str>, note: &str) -> Result<String> {
        if let Some((peer, addr)) = locate(host)? {
            match net::connect(addr, net::VIEW, &peer.key)? {
                Dialed::Up(tx, rx, s) => {
                    if peer.addr != addr.to_string() {
                        net::save_peer(net::Peer { addr: addr.to_string(), ..peer })?;
                    }
                    return self.session(tx, rx, s).map(|()| String::new());
                }
                Dialed::NotPaired => return self.pair(addr, note),
            }
        }
        let addr = match host {
            Some(h) => resolve(h)?,
            None => match net::discover(Duration::from_millis(700))?.first() {
                Some((.., a)) => *a,
                None => {
                    self.status("Looking for your PC...\nIs SideScreen running on it, on the same network?");
                    return Ok(note.into());
                }
            },
        };
        self.pair(addr, note)
    }

    fn pair(&self, addr: SocketAddr, note: &str) -> Result<String> {
        let s = match net::ask_pairing(addr) {
            Ok(s) => s,
            Err(e) => {
                self.status(&format!("Your PC refused the connection.\n{e}\nTrying again..."));
                std::thread::sleep(Duration::from_secs(3));
                return Ok(String::new());
            }
        };
        {
            let mut v = self.view.lock().unwrap();
            v.status = Some(format!("{note}Type the 6-digit PIN shown on your PC"));
            v.ask_pin = true;
        }
        (self.wake)();
        *self.pin.lock().unwrap() = None;
        let pin = {
            let g = self.pin.lock().unwrap();
            let (mut g, _) = self.pin_cv.wait_timeout_while(g, Duration::from_secs(110), |p| p.is_none()).unwrap();
            g.take()
        };
        self.view.lock().unwrap().ask_pin = false;
        let Some(pin) = pin else { return Ok("The PIN expired.\n".into()) };
        self.status("Pairing...");
        Ok(match net::finish_pairing(s, &pin) {
            Ok(_) => String::new(),
            Err(e) => format!("Pairing failed: {e}.\n"),
        })
    }

    fn session(self: &Arc<Self>, mut tx: net::Tx, mut rx: net::Rx, sock: TcpStream) -> Result<()> {
        // The host pings every 500 ms, so silence means the link is gone.
        sock.set_read_timeout(Some(Duration::from_millis(2500)))?;
        let out = Arc::new(Outbox::default());
        *self.out.lock().unwrap() = out.clone();
        if self.audio.load(Relaxed) {
            out.urgent(to_host::AUDIO, vec![1]);
        }
        let writer = {
            let (out, sock) = (out.clone(), sock.try_clone()?);
            std::thread::spawn(move || {
                let _ = out.run(&mut tx);
                let _ = sock.shutdown(std::net::Shutdown::Both);
            })
        };
        let r = self.receive(&mut rx, &out);
        out.close();
        let _ = sock.shutdown(std::net::Shutdown::Both);
        let _ = writer.join();
        r
    }

    fn receive(&self, rx: &mut net::Rx, out: &Outbox) -> Result<()> {
        let mut groups: Vec<Vec<u8>> = Vec::new();
        let mut inbox = Inbox::default();
        let mut sound: Option<mpsc::SyncSender<Vec<u8>>> = None;
        loop {
            let (kind, b) = rx.recv()?;
            match kind {
                to_viewer::HELLO => {
                    ensure!(b.len() >= 6, "bad hello");
                    let (w, h) = (u16::from_le_bytes([b[0], b[1]]) as usize, u16::from_le_bytes([b[2], b[3]]) as usize);
                    ensure!((1..=8192).contains(&w) && (1..=8192).contains(&h), "bad screen size");
                    groups.clear();
                    let mut v = self.view.lock().unwrap();
                    if (v.frame.w, v.frame.h) != (w, h) {
                        v.frame = Frame::new(w, h);
                    }
                    v.damage = vec![Rect { x: 0, y: 0, w, h }];
                }
                to_viewer::TAKEN => {
                    self.paused.store(true, Relaxed);
                    return Ok(());
                }
                to_viewer::STATUS => self.status(&String::from_utf8_lossy(&b)),
                to_viewer::TILES => groups.push(b),
                to_viewer::FRAME => {
                    let id = u32::from_le_bytes(b[..].try_into().context("bad frame end")?);
                    let mut v = self.view.lock().unwrap();
                    let c = Canvas::new(&mut v.frame);
                    let rects: Result<Vec<_>> = groups.par_iter().map(|g| decode(g, c)).collect();
                    v.damage.extend(rects?.into_iter().flatten());
                    v.ack = Some(id);
                    v.status = None;
                    drop(v);
                    groups.clear();
                    (self.wake)();
                }
                to_viewer::CHECK => {
                    let want = u64::from_le_bytes(b[..].try_into().context("bad check")?);
                    let mut v = self.view.lock().unwrap();
                    v.checks.0 += 1;
                    if picture_hash(&v.frame) != want {
                        v.checks.1 += 1;
                        eprintln!("picture differs from the PC; asking for a fresh one");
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
                    self.view.lock().unwrap().stats = String::from_utf8_lossy(&b).into();
                    (self.wake)();
                }
                to_viewer::AUDIO => {
                    let tx = sound.get_or_insert_with(speaker);
                    // A full queue means playback is behind: dropping keeps sound in step.
                    if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(b) {
                        sound = None;
                    }
                }
                both::CLIPBOARD => {
                    self.view.lock().unwrap().clipboard = Some(String::from_utf8_lossy(&b).into());
                    (self.wake)();
                }
                both::FILE_BEGIN | both::FILE_DATA | both::FILE_END => match inbox.take(kind, &b) {
                    Ok(Some(p)) => {
                        println!("received {}", p.display());
                        notify(&format!("Received {}", p.display()));
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("file: {e:#}"),
                },
                _ => {}
            }
        }
    }
}

fn notify(text: &str) {
    if cfg!(target_os = "linux") {
        if let Ok(mut c) = std::process::Command::new("notify-send").args(["SideScreen", text]).spawn() {
            std::thread::spawn(move || c.wait());
        }
    }
}

/// Plays through the desktop's own sound tools, so the viewer needs no sound libraries.
fn speaker() -> mpsc::SyncSender<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    std::thread::spawn(move || {
        let tools: [(&str, &[&str]); 2] = [
            ("pacat", &["--playback", "--format=s16le", "--rate=48000", "--channels=2", "--latency-msec=40", "--client-name=SideScreen"]),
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

/// The paired PC and where it is now, if there is one.
fn locate(host: Option<&str>) -> Result<Option<(net::Peer, SocketAddr)>> {
    let peers = net::peers();
    if peers.is_empty() {
        return Ok(None);
    }
    let found = if host.is_none() { net::discover(Duration::from_millis(250)).unwrap_or_default() } else { vec![] };
    if let Some(h) = host {
        let a = resolve(h)?;
        let p = peers.iter().find(|p| p.addr == a.to_string()).unwrap_or(&peers[0]);
        return Ok(Some((p.clone(), a)));
    }
    for p in &peers {
        if let Some((.., a)) = found.iter().find(|(id, ..)| *id == p.id) {
            return Ok(Some((p.clone(), *a)));
        }
    }
    // Discovery can be blocked by a firewall: fall back to the last known address.
    Ok(Some((peers[0].clone(), peers[0].addr.parse()?)))
}

/// `sidescreen send`: copies files into the PC's Downloads folder.
pub fn send_files(paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "name at least one file");
    let (peer, addr) = locate(None)?.context("not paired yet: open SideScreen first")?;
    let Dialed::Up(mut tx, mut rx, sock) = net::connect(addr, net::FILES, &peer.key)? else { anyhow::bail!("the PC no longer knows this laptop: open SideScreen to pair again") };
    sock.set_read_timeout(Some(Duration::from_secs(60)))?;
    for p in paths {
        net::send_file(p.as_ref(), &mut |k, b| tx.send(k, &b))?;
        // The host answers each file once it is safely on disk.
        let (_, answer) = rx.recv()?;
        ensure!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
        println!("sent {p}");
        notify(&format!("Sent {p} to {}", peer.name));
    }
    Ok(())
}
