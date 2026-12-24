//! Windows shows its sign-in screen, lock screen and administrator prompts on a desktop of their own,
//! which only programs that run as part of Windows can see and use. The service keeps one such program
//! in whichever session is on the monitors: `run`. The rest is how the app makes use of it.
use crate::capture::{self, Capture};
use crate::pipe::{self, ask, put};
use crate::wire::{LOST, read_input, read_screen, read_shot, write_input, write_screen, write_shot};
use crate::stream::{Got, Input, Screen, Shot, Source};
use crate::{host, net};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME};

const PIPE: &str = "screen";

// ---------------------------------------------------------------- which desktop

fn input_desktop(access: u32) -> Option<HDESK> {
    unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(access)).ok() }
}

fn name_of(d: HDESK) -> String {
    let (mut b, mut n) = ([0u16; 128], 0);
    let ok = unsafe { GetUserObjectInformationW(HANDLE(d.0), UOI_NAME, Some(b.as_mut_ptr().cast()), size_of_val(&b) as u32, Some(&mut n)) };
    if ok.is_err() {
        return String::new();
    }
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

/// Whether the monitors show something that this program cannot see by itself.
pub fn out_of_reach() -> bool {
    let mut mine = 0;
    let here = unsafe { ProcessIdToSessionId(std::process::id(), &mut mine).is_ok() && mine == WTSGetActiveConsoleSessionId() };
    let ordinary = here && input_desktop(1).is_some_and(|d| {
        let n = name_of(d);
        let _ = unsafe { CloseDesktop(d) };
        n.eq_ignore_ascii_case("default")
    });
    !ordinary
}

/// The desktop that a thread of the helper works on.
#[derive(Default)]
struct Desk(Option<HDESK>, String);
impl Desk {
    /// The desktop in use now, if this thread is not on it yet.
    fn moved(&self) -> Option<HDESK> {
        let d = input_desktop(0x1000_0000)?; // all rights
        if self.0.is_some() && name_of(d) == self.1 {
            let _ = unsafe { CloseDesktop(d) };
            return None;
        }
        Some(d)
    }
    fn go(&mut self, d: HDESK) {
        unsafe {
            if SetThreadDesktop(d).is_err() {
                let _ = CloseDesktop(d);
                return;
            }
            self.1 = name_of(d);
            if let Some(old) = self.0.replace(d) {
                let _ = CloseDesktop(old);
            }
        }
    }
}

// ---------------------------------------------------------------- the helper

/// Runs until the service ends it. `person` may use it, through the app that the service started.
pub fn run(person: &str) -> Result<()> {
    host::dpi_aware();
    // The one before may still be on its way out.
    for _ in 0..50 {
        let e = pipe::serve(PIPE, person, |f, ours| {
            if ours {
                let _ = help(f);
            }
        });
        if let Err(e) = e {
            println!("{e:#}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("no pipe")
}

fn help(mut f: File) -> Result<()> {
    let (mut desk, mut source) = (Desk::default(), None::<Capture>);
    loop {
        let q = pipe::get(&mut f)?;
        if let Some(d) = desk.moved() {
            // Belongs to the desktop that is being left.
            source = None;
            desk.go(d);
        }
        let n = |i: usize| q.get(i..i + 4).map_or(0, |b| i32::from_le_bytes(b.try_into().unwrap()));
        match q.first() {
            Some(b'I') => {
                // No answer, so that a fast mouse does not wait for one.
                if let Some(i) = read_input(&q[1..]) {
                    host::do_input(i);
                }
            }
            Some(b'W') => host::wake_screens(),
            Some(b'S') => pipe::answer(&mut f, capture::screens().map(|all| all.iter().map(write_screen).collect::<String>().into_bytes()))?,
            Some(b'L') => pipe::answer(&mut f, Ok(capture::layout().iter().flatten().flat_map(|v| v.to_le_bytes()).collect()))?,
            Some(b'O') => {
                source = None;
                let id = String::from_utf8_lossy(&q[1..]).into_owned();
                let r = capture::screens().and_then(|all| Capture::open(all.iter().find(|s| s.id == id).context("this screen is gone")?));
                pipe::answer(&mut f, r.map(|mut c| {
                    let size = [c.shot().cur.w as u32, c.shot().cur.h as u32];
                    source = Some(c);
                    size.iter().flat_map(|v| v.to_le_bytes()).collect()
                }))?;
            }
            Some(b'N') => {
                let r = match &mut source {
                    None => Ok(vec![LOST]),
                    Some(c) => c.next(n(1).clamp(1, 1000) as u32).map(|g| write_shot(g, c.shot())),
                };
                if r.as_ref().map_or(true, |b| b[0] == LOST) {
                    source = None;
                }
                pipe::answer(&mut f, r)?;
            }
            _ => bail!("not a question"),
        }
    }
}

// ---------------------------------------------------------------- the app's side

/// The connection for everything but pictures, and when it was last tried.
static LINK: Mutex<(Option<File>, Option<Instant>)> = Mutex::new((None, None));

fn with<T>(f: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
    let mut l = LINK.lock().unwrap();
    if l.0.is_none() {
        // Without the service this comes up with every movement of the mouse.
        if l.1.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            bail!("no helper");
        }
        l.1 = Some(Instant::now());
        l.0 = Some(pipe::connect(PIPE)?);
    }
    let r = f(l.0.as_mut().unwrap());
    if r.is_err() {
        // It ended, as it does when somebody else's session comes to the monitors.
        *l = (None, None);
    }
    r
}

/// False when there is no helper, so the app has to do it.
pub fn input(i: Input) -> bool {
    with(|f| put(f, &write_input(i))).is_ok()
}
pub fn wake() -> bool {
    with(|f| put(f, b"W")).is_ok()
}

pub fn screens() -> Result<Vec<Screen>> {
    let b = with(|f| ask(f, b"S"))?;
    Ok(String::from_utf8_lossy(&b).lines().filter_map(read_screen).collect())
}

pub fn layout() -> Result<Vec<[i32; 4]>> {
    let b = with(|f| ask(f, b"L"))?;
    let v: Vec<i32> = b.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect();
    Ok(v.chunks_exact(4).map(|c| c.try_into().unwrap()).collect())
}

/// A screen as the helper sees it.
struct Remote {
    f: File,
    shot: Shot,
    looked: Instant,
}

pub fn open(s: &Screen) -> Result<Box<dyn Source>> {
    let mut f = pipe::connect(PIPE)?;
    let b = ask(&mut f, &[b"O", s.id.as_bytes()].concat())?;
    let n = |i: usize| b.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) as usize;
    let (w, h) = (n(0), n(4));
    anyhow::ensure!(w > 0 && h > 0 && w <= net::MAX_SIDE && h <= net::MAX_SIDE, "odd screen");
    Ok(Box::new(Remote { f, shot: Shot::new(w, h), looked: Instant::now() }))
}

impl Source for Remote {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        // Back to what the app can see by itself, which is the quicker way.
        if self.looked.elapsed() > Duration::from_millis(200) {
            self.looked = Instant::now();
            if !host::needs_help() {
                return Ok(Got::Lost);
            }
        }
        let Ok(b) = ask(&mut self.f, &[b"N", &(wait_ms as i32).to_le_bytes()[..]].concat()) else { return Ok(Got::Lost) };
        read_shot(&b, &mut self.shot).context("unreadable picture")
    }
}
