//! The Windows side: streams a screen to one paired viewer and carries out its input.
use crate::capture::{Capture, Got, screens};
use crate::client::picture_hash;
use crate::codec::{encode_exact, encode_jpeg, is_photo};
use crate::net::{self, Door, Inbox, Outbox, PinDialog, both, to_host, to_viewer};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, LPARAM, WPARAM};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::HSTRING;

const TITLE: &str = "SideScreen pairing";
const VIRTUAL: usize = usize::MAX;
const CF_UNICODETEXT: u32 = 13;

pub fn log(text: &str) {
    use std::io::Write;
    println!("{text}");
    let path = net::data_dir().join("log.txt");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 500_000) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let _ = writeln!(f, "{t} {text}");
    }
}

// ---------------------------------------------------------------- PIN dialog

#[derive(Default)]
struct DialogState {
    turn: u64,
    refused: bool,
}
#[derive(Default)]
pub struct Dialog(Arc<Mutex<DialogState>>);

impl PinDialog for Dialog {
    fn show(&self, name: &str, from: IpAddr, pin: &str) {
        let turn = {
            let mut s = self.0.lock().unwrap();
            s.turn += 1;
            s.refused = false;
            s.turn
        };
        let text = format!("\"{name}\" ({from}) wants to show and control this PC.\n\nType this PIN on it:\n\n        {} {}\n\nIf this isn't you, press Cancel.", &pin[..3], &pin[3..]);
        let state = self.0.clone();
        std::thread::spawn(move || {
            let r = unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_OKCANCEL | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND) };
            let mut s = state.lock().unwrap();
            if s.turn == turn && r == IDCANCEL {
                s.refused = true;
            }
        });
    }
    fn hide(&self) {
        self.0.lock().unwrap().turn += 1; // the close below is not a refusal
        unsafe {
            if let Ok(w) = FindWindowW(None, &HSTRING::from(TITLE)) {
                let _ = PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    fn refused(&self) -> bool {
        self.0.lock().unwrap().refused
    }
}

// ---------------------------------------------------------------- sessions

struct Acks {
    waiting: VecDeque<(u32, usize, Instant)>,
    /// Bytes per second the link has shown it can carry.
    rate: f64,
    /// Capture to shown on the laptop, recent worst and average.
    delay: Vec<f64>,
}

struct Session {
    id: net::Id,
    stop: AtomicBool,
    out: Arc<Outbox>,
    sock: TcpStream,
    acks: Mutex<Acks>,
    want: AtomicUsize,
    refresh: AtomicBool,
    audio: AtomicBool,
    /// Position and size of the shown screen on the Windows desktop.
    area: Mutex<(i32, i32, i32, i32)>,
}

impl Session {
    fn end(&self) {
        self.stop.store(true, Relaxed);
        self.out.close();
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
    fn live(&self) -> bool {
        !self.stop.load(Relaxed)
    }
}

static CURRENT: Mutex<Option<Arc<Session>>> = Mutex::new(None);
/// Assumed link speed until measured, in bytes per second.
pub static START_RATE: AtomicUsize = AtomicUsize::new(60_000_000);

/// `control` false leaves mouse, keyboard and clipboard alone (used by the self-test).
pub fn serve(listener: TcpListener, door: Door, control: bool) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let door = Arc::new(door);
    let busy = Arc::new(AtomicUsize::new(0));
    for s in listener.incoming() {
        let Ok(s) = s else { continue };
        if !s.peer_addr().is_ok_and(|a| net::is_local(a.ip())) || busy.load(Relaxed) >= 16 {
            continue;
        }
        let (door, busy) = (door.clone(), busy.clone());
        busy.fetch_add(1, Relaxed);
        std::thread::spawn(move || {
            let from = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            match door.admit(s) {
                Ok(Some((net::VIEW, id, tx, rx, s))) => {
                    log(&format!("viewer connected from {from}"));
                    let r = view(id, tx, rx, s, control);
                    log(&format!("viewer {from} left{}", r.err().map(|e| format!(": {e:#}")).unwrap_or_default()));
                }
                Ok(Some((_, _, tx, rx, s))) => {
                    if let Err(e) = files(tx, rx, s) {
                        log(&format!("files from {from}: {e:#}"));
                    }
                }
                Ok(None) => {}
                Err(e) => log(&format!("connection from {from}: {e:#}")),
            }
            busy.fetch_sub(1, Relaxed);
        });
    }
    Ok(())
}

fn files(mut tx: net::Tx, mut rx: net::Rx, s: TcpStream) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut inbox = Inbox::default();
    loop {
        let Ok((kind, b)) = rx.recv() else { return Ok(()) };
        match inbox.take(kind, &b) {
            Ok(None) => {}
            Ok(Some(p)) => {
                log(&format!("received {}", p.display()));
                tx.send(both::FILE_END, &[])?;
            }
            Err(e) => {
                tx.send(both::FILE_END, e.to_string().as_bytes())?;
                return Err(e);
            }
        }
    }
}

fn view(id: net::Id, mut tx: net::Tx, mut rx: net::Rx, sock: TcpStream, control: bool) -> Result<()> {
    sock.set_read_timeout(Some(Duration::from_millis(2500)))?;
    let s = Arc::new(Session {
        id,
        stop: AtomicBool::new(false),
        out: Arc::default(),
        sock,
        acks: Mutex::new(Acks { waiting: VecDeque::new(), rate: START_RATE.load(Relaxed) as f64, delay: vec![] }),
        want: AtomicUsize::new(VIRTUAL),
        refresh: AtomicBool::new(false),
        audio: AtomicBool::new(false),
        area: Mutex::new((0, 0, 1, 1)),
    });
    // The newest viewer wins, so a laptop that lost its link gets straight back in.
    let old = CURRENT.lock().unwrap().replace(s.clone());
    if let Some(old) = old.filter(|o| o.live()) {
        if old.id != id {
            // Told why, so the two do not keep taking the screen from each other.
            old.out.urgent(to_viewer::TAKEN, vec![]);
            std::thread::sleep(Duration::from_millis(100));
        }
        old.end();
    }
    let spawn = |f: fn(&Session)| {
        let s = s.clone();
        std::thread::spawn(move || f(&s))
    };
    let mut threads = vec![spawn(video), spawn(audio), spawn(outgoing_files)];
    if control {
        threads.push(spawn(clipboard_watch));
    }
    {
        let s = s.clone();
        threads.push(std::thread::spawn(move || {
            let _ = s.out.run(&mut tx);
            s.end();
        }));
    }
    let r = input(&s, &mut rx, control);
    s.end();
    for t in threads {
        let _ = t.join();
    }
    if s.stop.load(Relaxed) && r.is_ok() { Ok(()) } else { r }
}

// ---------------------------------------------------------------- picture

fn video(s: &Session) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut told = String::new();
    while s.live() {
        if let Err(e) = stream(s) {
            let e = format!("{e:#}");
            if told != e {
                log(&format!("picture: {e}"));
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

/// Streams one screen until it changes, vanishes or another is asked for.
fn stream(s: &Session) -> Result<()> {
    let all = screens()?;
    let want = s.want.load(Relaxed);
    let index = if want == VIRTUAL { all.iter().position(|x| x.is_virtual).context("The virtual screen is off.\nTurn it on with \"Virtual Screen On\" on your PC,\nor press Ctrl+Alt+Shift+F2 to see its main screen.")? } else { want % all.len().max(1) };
    let mut cap = Capture::open(index)?;
    let (w, h) = (cap.cur.w, cap.cur.h);
    *s.area.lock().unwrap() = (cap.screen.x, cap.screen.y, w as i32, h as i32);
    let mut hello = Vec::new();
    hello.extend_from_slice(&(w as u16).to_le_bytes());
    hello.extend_from_slice(&(h as u16).to_le_bytes());
    hello.extend_from_slice(&[index as u8, all.len() as u8]);
    s.acks.lock().unwrap().waiting.clear();
    s.out.video(to_viewer::HELLO, hello);

    let tiles = cap.cur.tiles();
    let cols = cap.cur.cols();
    let mut soft = vec![false; tiles]; // shown as JPEG, exact version still to come
    let mut sent_at = vec![Instant::now(); tiles];
    let (mut frame, mut quality) = (0u32, 90u8);
    let mut pointer = (false, i32::MIN, 0);
    let (mut unchecked, mut checked_at) = (true, Instant::now());
    let (mut stats_at, mut frames, mut bytes, mut soft_frames) = (Instant::now(), 0u32, 0usize, 0u32);

    while s.live() && s.want.load(Relaxed) == want {
        let refining = soft.contains(&true);
        let pending = cap.changed.contains(&true);
        match cap.next(if pending || refining { 1 } else { 8 })? {
            Got::Lost => return Ok(()),
            Got::Nothing | Got::Update => {}
        }
        if !cap.ready() {
            continue;
        }
        if s.refresh.swap(false, Relaxed) {
            cap.changed.fill(true);
        }
        if std::mem::take(&mut cap.shape_changed) && cap.pointer.shape.w > 0 {
            let p = &cap.pointer.shape;
            let mut b = Vec::with_capacity(8 + p.px.len() * 4);
            for v in [p.w as i32, p.h as i32, p.hot_x, p.hot_y] {
                b.extend_from_slice(&(v as u16).to_le_bytes());
            }
            b.extend(p.px.iter().flat_map(|p| p.to_le_bytes()));
            s.out.urgent(to_viewer::SHAPE, b);
        }
        let p = (cap.pointer.visible, cap.pointer.x, cap.pointer.y);
        if p != pointer {
            pointer = p;
            s.out.urgent(to_viewer::POINTER, [&[p.0 as u8][..], &p.1.to_le_bytes(), &p.2.to_le_bytes()].concat());
        }

        let (waiting, rate) = {
            let a = s.acks.lock().unwrap();
            (a.waiting.len(), a.rate)
        };
        let now = Instant::now();
        if now - stats_at > Duration::from_secs(1) {
            let d = std::mem::take(&mut s.acks.lock().unwrap().delay);
            if !d.is_empty() {
                let secs = (now - stats_at).as_secs_f64();
                let (avg, max) = (d.iter().sum::<f64>() / d.len() as f64, d.iter().cloned().fold(0.0, f64::max));
                let t = format!("{:.0} fps  {:.1} MB/s  shown in {avg:.1} ms (max {max:.0})  link {:.0} MB/s  {soft_frames} motion frames", frames as f64 / secs, bytes as f64 / 1e6 / secs, rate / 1e6);
                s.out.urgent(to_viewer::STATS, t.into_bytes());
            }
            (stats_at, frames, bytes, soft_frames) = (now, 0, 0, 0);
        }
        // Never more than two frames on their way: newer content replaces what is still waiting
        // here, so a slow moment costs frames, not delay.
        if waiting >= 2 {
            continue;
        }
        let changed: Vec<usize> = (0..tiles).filter(|&i| cap.changed[i]).collect();
        // What the link carries in about one 60 Hz frame.
        let budget = (rate * 0.014) as usize;
        let mut groups: Vec<Vec<u8>>;
        if !changed.is_empty() {
            let f = &cap.cur;
            let kinds: Vec<bool> = changed.par_iter().with_min_len(8).map(|&i| is_photo(f, i)).collect();
            let pick = |photo: bool| -> Vec<usize> { changed.iter().zip(&kinds).filter(|(_, k)| **k == photo).map(|(i, _)| *i).collect() };
            let (flat, photos) = (pick(false), pick(true));
            groups = flat.par_chunks(8).map(|g| encode_exact(f, g)).collect();
            let exact: Vec<Vec<u8>> = photos.par_chunks(8).map(|g| encode_exact(f, g)).collect();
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
                        Some((a, n)) if *a + *n == i && i % cols != 0 => *n += 1,
                        _ => runs.push((i, 1)),
                    }
                }
                groups.extend(runs.par_iter().map(|&(a, n)| encode_jpeg(f, a, n, quality)).collect::<Result<Vec<_>>>()?);
                soft_frames += 1;
                let size: usize = groups.iter().map(Vec::len).sum();
                quality = if size > budget * 2 { quality.saturating_sub(5).max(50) } else { (quality + 1).min(90) };
            }
            cap.changed.fill(false);
            unchecked = true;
        } else if refining && waiting == 0 {
            // Areas that stopped moving get their exact pixels, a frame's worth at a time.
            let still: Vec<usize> = (0..tiles).filter(|&i| soft[i] && now - sent_at[i] > Duration::from_millis(80)).take((budget / 9000).max(4)).collect();
            if still.is_empty() {
                continue;
            }
            groups = still.par_chunks(8).map(|g| encode_exact(&cap.cur, g)).collect();
            for i in still {
                soft[i] = false;
            }
        } else {
            if unchecked && !refining && waiting == 0 && now - checked_at > Duration::from_secs(1) {
                (unchecked, checked_at) = (false, now);
                s.out.video(to_viewer::CHECK, picture_hash(&cap.cur).to_le_bytes().to_vec());
            }
            continue;
        }
        let size = groups.iter().map(Vec::len).sum();
        frame = frame.wrapping_add(1);
        s.acks.lock().unwrap().waiting.push_back((frame, size, now));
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
    let now = Instant::now();
    let (_, size, sent) = a.waiting[at];
    a.waiting.drain(..=at);
    let took = (now - sent).as_secs_f64().max(0.0005);
    a.delay.push(took * 1000.0);
    // Small frames say little about capacity.
    if size > 100_000 {
        let seen = size as f64 / took;
        a.rate = (a.rate * 0.7 + seen * 0.3).clamp(2e6, 500e6);
    } else if took < 0.010 {
        a.rate = (a.rate * 1.01).min(60e6f64.max(a.rate));
    }
}

// ---------------------------------------------------------------- input

/// Linux key codes to PC scan codes; 0xE000 marks extended keys. The PC applies its own layout.
fn scancode(k: u16) -> Option<u16> {
    Some(match k {
        1..=83 | 86..=88 => k,
        89 => 0x73,
        96 => 0xE01C,
        97 => 0xE01D,
        98 => 0xE035,
        99 => 0xE037,
        100 => 0xE038,
        102 => 0xE047,
        103 => 0xE048,
        104 => 0xE049,
        105 => 0xE04B,
        106 => 0xE04D,
        107 => 0xE04F,
        108 => 0xE050,
        109 => 0xE051,
        110 => 0xE052,
        111 => 0xE053,
        113 => 0xE020,
        114 => 0xE02E,
        115 => 0xE030,
        117 => 0x59,
        125 => 0xE05B,
        126 => 0xE05C,
        127 => 0xE05D,
        163 => 0xE019,
        164 => 0xE022,
        165 => 0xE010,
        166 => 0xE024,
        _ => return None,
    })
}

fn key(k: u16, down: bool) {
    let mut i = INPUT { r#type: INPUT_KEYBOARD, ..Default::default() };
    let up = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    i.Anonymous.ki = if k == 119 {
        KEYBDINPUT { wVk: VK_PAUSE, dwFlags: up, ..Default::default() }
    } else {
        let Some(c) = scancode(k) else { return };
        let ext = if c >= 0xE000 { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
        KEYBDINPUT { wScan: c & 0xff, dwFlags: up | ext | KEYEVENTF_SCANCODE, ..Default::default() }
    };
    unsafe { SendInput(&[i], size_of::<INPUT>() as i32) };
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
    let mut i = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
    i.Anonymous.mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, ..Default::default() };
    unsafe { SendInput(&[i], size_of::<INPUT>() as i32) };
}

fn button(b: u8, down: bool) {
    let (flags, data) = match (b, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (3 | 4, true) => (MOUSEEVENTF_XDOWN, b as i32 - 2),
        (3 | 4, false) => (MOUSEEVENTF_XUP, b as i32 - 2),
        _ => return,
    };
    mouse(0, 0, data, flags);
}

/// Desktop pixel to the 0..65535 range SendInput wants, landing on that exact pixel.
fn normalize(v: i32, origin: i32, size: i32) -> i32 {
    (((v - origin) as i64 * 65536 + size as i64 - 1) / size.max(1) as i64) as i32
}

fn input(s: &Session, rx: &mut net::Rx, control: bool) -> Result<()> {
    let mut held: HashSet<(bool, u16)> = HashSet::new();
    let r = loop {
        let (kind, b) = match rx.recv() {
            Ok(m) => m,
            Err(e) => break if s.live() { Err(e) } else { Ok(()) },
        };
        let n = |i: usize| b.get(i..i + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
        match (kind, b.len()) {
            (to_host::ACK, 4) => acknowledge(s, u32::from_le_bytes(b[..].try_into()?)),
            (to_host::REFRESH, _) => s.refresh.store(true, Relaxed),
            (to_host::SCREEN, _) => {
                // Cycles through the real screens, then back to "the virtual one".
                let count = screens().map(|v| v.len()).unwrap_or(1);
                let now = s.want.load(Relaxed);
                let next = if now == VIRTUAL { 1 } else { now + 1 };
                s.want.store(if next >= count && now != VIRTUAL { VIRTUAL } else { next % count }, Relaxed);
            }
            (to_host::AUDIO, 1) => s.audio.store(b[0] != 0, Relaxed),
            _ if !control => {}
            (to_host::MOVE, 4) => {
                let (x, y, w, h) = *s.area.lock().unwrap();
                let (x, y) = (x + (n(0) as i32).min(w - 1), y + (n(2) as i32).min(h - 1));
                let (vx, vy, vw, vh) = unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
                mouse(normalize(x, vx, vw), normalize(y, vy, vh), 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
            }
            (to_host::BUTTON, 2) => {
                let down = b[1] != 0;
                if down { held.insert((true, b[0] as u16)) } else { held.remove(&(true, b[0] as u16)) };
                button(b[0], down);
            }
            (to_host::WHEEL, 4) => {
                let (x, y) = (n(0) as i16 as i32, n(2) as i16 as i32);
                if x != 0 {
                    mouse(0, 0, x, MOUSEEVENTF_HWHEEL);
                }
                if y != 0 {
                    mouse(0, 0, y, MOUSEEVENTF_WHEEL);
                }
            }
            (to_host::KEY, 3) => {
                let down = b[2] != 0;
                if down { held.insert((false, n(0))) } else { held.remove(&(false, n(0))) };
                key(n(0), down);
            }
            (to_host::RELEASE, _) => release(&mut held),
            (both::CLIPBOARD, _) => {
                let text = String::from_utf8_lossy(&b).into_owned();
                *LAST_CLIP.lock().unwrap() = Some(text.clone());
                if let Err(e) = set_clipboard(&text) {
                    log(&format!("clipboard: {e:#}"));
                }
            }
            _ => {}
        }
    };
    release(&mut held);
    r
}

/// Nothing stays pressed on the PC when the laptop leaves or loses the link.
fn release(held: &mut HashSet<(bool, u16)>) {
    for (is_button, c) in held.drain() {
        if is_button { button(c as u8, false) } else { key(c, false) }
    }
}

// ---------------------------------------------------------------- clipboard

static LAST_CLIP: Mutex<Option<String>> = Mutex::new(None);

struct Clip;
impl Clip {
    fn open() -> Result<Self> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Clip);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("another program holds the clipboard")
    }
}
impl Drop for Clip {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn get_clipboard() -> Result<Option<String>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
        let _c = Clip::open()?;
        // Password managers mark what should not leave the machine.
        let private = RegisterClipboardFormatW(&HSTRING::from("ExcludeClipboardContentFromMonitorProcessing"));
        if IsClipboardFormatAvailable(private).is_ok() {
            return Ok(None);
        }
        let h = HGLOBAL(GetClipboardData(CF_UNICODETEXT)?.0);
        let p = GlobalLock(h).cast::<u16>();
        ensure!(!p.is_null(), "clipboard is empty");
        let all = std::slice::from_raw_parts(p, GlobalSize(h) / 2);
        let t = String::from_utf16_lossy(&all[..all.iter().position(|&c| c == 0).unwrap_or(all.len())]);
        let _ = GlobalUnlock(h);
        Ok(Some(t.replace("\r\n", "\n")))
    }
}

fn set_clipboard(text: &str) -> Result<()> {
    let wide: Vec<u16> = text.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).collect();
    unsafe {
        let _c = Clip::open()?;
        EmptyClipboard()?;
        let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)?;
        let p = GlobalLock(h).cast::<u16>();
        ensure!(!p.is_null(), "no memory");
        p.copy_from_nonoverlapping(wide.as_ptr(), wide.len());
        let _ = GlobalUnlock(h);
        SetClipboardData(CF_UNICODETEXT, Some(HANDLE(h.0)))?;
    }
    Ok(())
}

fn clipboard_watch(s: &Session) {
    // What was copied before the laptop connected stays where it is.
    let mut seen = unsafe { GetClipboardSequenceNumber() };
    while s.live() {
        let n = unsafe { GetClipboardSequenceNumber() };
        if n != seen {
            seen = n;
            if let Ok(Some(t)) = get_clipboard() {
                let mut last = LAST_CLIP.lock().unwrap();
                if last.as_ref() != Some(&t) && t.len() <= 4 << 20 {
                    s.out.urgent(both::CLIPBOARD, t.clone().into_bytes());
                    *last = Some(t);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------- sound

fn audio(s: &Session) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    while s.live() {
        if s.audio.load(Relaxed) {
            if let Err(e) = sound(s) {
                log(&format!("sound: {e:#}"));
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends what the PC plays until switched off or the output device changes.
fn sound(s: &Session) -> Result<()> {
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = e.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let f = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 192_000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 1_000_000, 0, &f, None)?;
        let c: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        while s.live() && s.audio.load(Relaxed) {
            while c.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut flags) = (std::ptr::null_mut(), 0, 0);
                c.GetBuffer(&mut p, &mut n, &mut flags, None, None)?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                    s.out.urgent(to_viewer::AUDIO, std::slice::from_raw_parts(p, n as usize * 4).to_vec());
                }
                c.ReleaseBuffer(n)?;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        client.Stop()?;
    }
    Ok(())
}

// ---------------------------------------------------------------- files to the laptop

/// `sidescreen send` on the PC leaves a list here for the running host.
pub fn queue_files(paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "name at least one file");
    let dir = net::data_dir().join("outbox");
    std::fs::create_dir_all(&dir)?;
    let mut list = String::new();
    for p in paths {
        let p = std::fs::canonicalize(p).with_context(|| format!("cannot find {p}"))?;
        ensure!(p.is_file(), "{} is a folder; send files or a zip", p.display());
        list += &format!("{}\n", p.display());
    }
    let tmp = dir.join(format!("{:016x}.tmp", rand::random::<u64>()));
    std::fs::write(&tmp, list)?;
    std::fs::rename(&tmp, tmp.with_extension("list"))?;
    Ok(())
}

fn outgoing_files(s: &Session) {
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
                    ensure!(s.out.file(k, b), "the laptop disconnected");
                    Ok(())
                });
                log(&match r {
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

    #[test]
    fn pointer_lands_on_the_exact_pixel() {
        // Windows maps back with v * size / 65536.
        for (origin, size) in [(0, 3840), (-1920, 3840), (0, 1200), (0, 1366)] {
            for v in origin..origin + size {
                assert_eq!((normalize(v, origin, size) as i64 * size as i64 / 65536) as i32 + origin, v);
            }
        }
    }

    #[test]
    fn keys_map() {
        assert_eq!(scancode(30), Some(0x1E)); // A position
        assert_eq!(scancode(105), Some(0xE04B)); // left arrow
        assert_eq!(scancode(125), Some(0xE05B)); // Super
        assert_eq!(scancode(240), None);
    }
}
