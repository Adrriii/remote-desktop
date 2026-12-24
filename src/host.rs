//! What the engine needs from a Windows PC: screens, input, clipboard, sound and the PIN window.
use crate::capture::{self, Capture};
use crate::net::{self, Door, PinDialog, both, to_viewer};
use crate::stream::{self, Input, Machine, Screen, Session, Source};
use crate::ui::{Action, Panel};
use crate::{agent, install, screen, service, window};
use anyhow::{Result, ensure};
use std::net::{IpAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, POINT};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::HSTRING;

const CF_UNICODETEXT: u32 = 13;

pub use crate::net::log;

pub fn dpi_aware() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// The app in the background: one per computer, with a tray icon.
pub fn run() -> Result<()> {
    dpi_aware();
    std::fs::create_dir_all(net::data_dir())?;
    let l = match TcpListener::bind((net::listen_on(), net::host_port())) {
        Ok(l) => l,
        Err(_) if install::running() => return Ok(()),
        Err(e) => {
            log(&format!("port {}: {e}", net::host_port()));
            window::tell(&Panel::Failed(format!("Another program is already using port {}, which remote-desktop needs.", net::host_port())));
            return Ok(());
        }
    };
    log("started");
    std::thread::spawn(install::wait_for_quit);
    crate::update::keep_current();
    std::thread::spawn(|| net::answer_discovery().inspect_err(|e| log(&format!("discovery: {e:#}"))));
    std::thread::spawn(|| agent::run(crate::open_viewer).inspect_err(|e| log(&format!("page link: {e:#}"))));
    std::thread::spawn(|| stream::serve(l, Door::new(Box::new(Dialog::default())), Arc::new(Pc { control: true })));
    if service::installed() {
        service::settle_in();
    }
    window::run_tray();
    if let Some(s) = stream::current() {
        s.end();
    }
    log("stopped");
    Ok(())
}

static STANDING_BY: AtomicBool = AtomicBool::new(false);
pub fn standing_by() -> bool {
    STANDING_BY.load(Relaxed)
}

/// In place of the app while its person is not signed in: the screens and nothing else. There is no
/// page, and nobody new gets in, as there is nobody to ask.
pub fn stand_by() -> Result<()> {
    STANDING_BY.store(true, Relaxed);
    log("standing by");
    let mut tries = 0;
    let l = loop {
        // The app that answered until now may still be closing.
        match TcpListener::bind((net::listen_on(), net::host_port())) {
            Ok(l) => break l,
            Err(e) if tries > 20 => return Err(e.into()),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
        tries += 1;
    };
    crate::update::keep_current();
    std::thread::spawn(|| net::answer_discovery().inspect_err(|e| log(&format!("discovery: {e:#}"))));
    crate::account::keep_in_touch();
    stream::serve(l, Door::new(Box::new(Dialog::default())), Arc::new(Pc { control: true }))
}

/// Whether the picture has to come from the helper right now.
pub fn needs_help() -> bool {
    // Set to try the helper out on an ordinary desktop.
    standing_by() || screen::out_of_reach() || cfg!(feature = "dev") && std::env::var_os("REMOTE_DESKTOP_HELP").is_some()
}

// ---------------------------------------------------------------- PIN window

#[derive(Default)]
pub struct Dialog {
    open: Mutex<Option<window::Handle>>,
    refused: Arc<Mutex<bool>>,
}

impl PinDialog for Dialog {
    fn show(&self, name: &str, from: IpAddr, pin: &str) {
        self.hide();
        *self.refused.lock().unwrap() = false;
        let refused = self.refused.clone();
        let (h, _) = window::open(Panel::Pin(name.into(), from.to_string(), pin.into(), 1.0), move |a, _| {
            *refused.lock().unwrap() |= a == Action::Close;
            true
        });
        *self.open.lock().unwrap() = Some(h);
    }
    fn hide(&self) {
        if let Some(h) = self.open.lock().unwrap().take() {
            h.close();
        }
    }
    fn refused(&self) -> bool {
        *self.refused.lock().unwrap()
    }
}

// ---------------------------------------------------------------- the PC

pub struct Pc {
    /// False leaves mouse, keyboard and clipboard alone (used by the self-test).
    pub control: bool,
}

impl Machine for Pc {
    fn screens(&self) -> Result<Vec<Screen>> {
        if needs_help() {
            if let Ok(s) = screen::screens() {
                return Ok(s);
            }
        }
        capture::screens()
    }
    fn layout(&self) -> Vec<[i32; 4]> {
        if needs_help() {
            if let Ok(l) = screen::layout() {
                return l;
            }
        }
        capture::layout()
    }
    fn takes_files(&self) -> bool {
        !standing_by()
    }
    fn attention(&self) {
        if let Err(e) = service::attention() {
            log(&format!("Ctrl+Alt+Del: {e:#}"));
            if let Some(s) = stream::current() {
                s.out.urgent(to_viewer::NOTE, "That computer cannot take Ctrl+Alt+Del yet. Click Turn on under \u{201c}This device\u{201d} on its own page, once.".into());
            }
        }
    }
    fn pick_files(&self) {
        if standing_by() {
            return;
        }
        window::pick_files();
    }
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>> {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        if needs_help() {
            if let Ok(c) = screen::open(s) {
                return Ok(c);
            }
        }
        Ok(Box::new(Capture::open(s)?))
    }
    fn input(&self, i: Input) {
        // The helper also reaches the windows of programs that run as administrator.
        if self.control && !screen::input(i) {
            do_input(i);
        }
    }
    fn set_clipboard(&self, text: &str) {
        if self.control && !standing_by() {
            *LAST_CLIP.lock().unwrap() = Some(text.into());
            if let Err(e) = set_clipboard(text) {
                log(&format!("clipboard: {e:#}"));
            }
        }
    }
    fn watch_clipboard(&self, s: &Session) {
        if self.control && !standing_by() {
            clipboard_watch(s);
        }
    }
    fn sound(&self, s: &Session) {
        // Runs as long as the session does, so it also keeps the computer and its screens on.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        // The sound of the sign-in screen is in another session.
        while s.live() && standing_by() {
            std::thread::sleep(Duration::from_millis(200));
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
    fn log(&self, text: &str) {
        log(text);
    }
    fn connected(&self, name: Option<&str>) {
        if name.is_some() && self.control {
            if !screen::wake() {
                wake_screens();
            }
        }
        if !standing_by() {
            window::connected(name);
        }
    }
    fn received(&self, file: &std::path::Path) {
        log(&format!("received {}", file.display()));
        window::news("File received".into(), format!("{} is in your Downloads.", file.file_name().unwrap_or_default().to_string_lossy()));
    }
}

/// Presses, moves and turns as asked, on the desktop that this thread belongs to.
pub fn do_input(i: Input) {
    match i {
        Input::Nudge(dx, dy) => {
            // The PC's own mouse may have moved the pointer, so each movement starts from where
            // it is. Within a burst the last target counts, as Windows may still be applying it.
            static LAST: Mutex<Option<(i32, i32, Instant)>> = Mutex::new(None);
            let mut last = LAST.lock().unwrap();
            let from = last.filter(|l| l.2.elapsed() < Duration::from_millis(30)).map(|l| (l.0, l.1)).unwrap_or_else(|| {
                let mut p = POINT::default();
                let _ = unsafe { GetCursorPos(&mut p) };
                (p.x, p.y)
            });
            let to = onto_a_screen(from.0 + dx, from.1 + dy, &capture::layout());
            *last = Some((to.0, to.1, Instant::now()));
            do_input(Input::Move(to.0, to.1));
        }
        Input::Move(x, y) => {
            let (vx, vy, vw, vh) = unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
            mouse(normalize(x, vx, vw), normalize(y, vy, vh), 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
        }
        Input::Button(b, down) => button(b, down),
        Input::Wheel(x, y) => {
            if x != 0 {
                mouse(0, 0, x, MOUSEEVENTF_HWHEEL);
            }
            if y != 0 {
                mouse(0, 0, y, MOUSEEVENTF_WHEEL);
            }
        }
        Input::Key(k, down) => key(k, down),
    }
}

/// Screens that were switched off to save power show nothing to send. Any movement wakes them.
pub fn wake_screens() {
    for dx in [1, -1] {
        let i = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } } };
        unsafe { SendInput(&[i], size_of::<INPUT>() as i32) };
    }
}

// ---------------------------------------------------------------- input

/// Linux key codes to PC scan codes; 0xE000 marks extended keys. The PC applies its own layout.
pub fn scancode(k: u16) -> Option<u16> {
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

/// Moves the real pointer for a moment: from where it is, after the PC's own mouse has moved it, and
/// onto each other screen.
#[cfg(feature = "dev")]
pub fn trial_mouse() -> Result<()> {
    dpi_aware();
    let pc = Pc { control: true };
    let at = || {
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    };
    let before = at();
    let screens = capture::layout();
    let mut wrong = 0;
    let mut check = |what: &str, start: (i32, i32), moves: &[(i32, i32)]| {
        // Stands for the PC's own mouse.
        let _ = unsafe { SetCursorPos(start.0, start.1) };
        std::thread::sleep(Duration::from_millis(40));
        for &(x, y) in moves {
            pc.input(Input::Nudge(x, y));
        }
        std::thread::sleep(Duration::from_millis(25));
        let want = moves.iter().fold(start, |a, m| onto_a_screen(a.0 + m.0, a.1 + m.1, &screens));
        println!("{what}: {start:?} to {:?}, expected {want:?}", at());
        wrong += (at() != want) as u32;
    };
    let center = |s: &[i32; 4]| ((s[0] + s[2]) / 2, (s[1] + s[3]) / 2);
    let main = screens.iter().find(|s| s[0] == 0 && s[1] == 0).map(center).unwrap_or_default();
    check("small", main, &[(10, 5)]);
    check("after the PC's mouse", (main.0 - 300, main.1 + 100), &[(-7, 3), (1, 1), (2, 2), (3, 3)]);
    for s in &screens {
        let c = center(s);
        check("to a screen", main, &[(c.0 - main.0, c.1 - main.1)]);
    }
    let _ = unsafe { SetCursorPos(before.0, before.1) };
    ensure!(wrong == 0, "{wrong} wrong");
    Ok(())
}

/// The nearest point that is on one of the screens.
fn onto_a_screen(x: i32, y: i32, screens: &[[i32; 4]]) -> (i32, i32) {
    let near = |s: &[i32; 4]| (x.clamp(s[0], s[2] - 1), y.clamp(s[1], s[3] - 1));
    let far = |p: (i32, i32)| (p.0 - x) as i64 * (p.0 - x) as i64 + (p.1 - y) as i64 * (p.1 - y) as i64;
    screens.iter().filter(|s| s[2] > s[0] && s[3] > s[1]).map(near).min_by_key(|&p| far(p)).unwrap_or((x, y))
}

/// Desktop pixel to the 0..65535 range SendInput wants, landing on that exact pixel.
fn normalize(v: i32, origin: i32, size: i32) -> i32 {
    (((v - origin) as i64 * 65536 + size as i64 - 1) / size.max(1) as i64) as i32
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

pub fn get_clipboard() -> Result<Option<String>> {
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

pub fn set_clipboard(text: &str) -> Result<()> {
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
    // What was copied before the viewer connected stays where it is.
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
    fn free_pointer_crosses_screens_but_not_gaps() {
        let s = [[0, 0, 1000, 800], [1000, 100, 1600, 500], [-500, 0, 0, 800]];
        assert_eq!(onto_a_screen(1005, 300, &s), (1005, 300));
        assert_eq!(onto_a_screen(-1, 10, &s), (-1, 10));
        assert_eq!(onto_a_screen(1003, 700, &s), (999, 700));
        assert_eq!(onto_a_screen(2000, 300, &s), (1599, 300));
        assert_eq!(onto_a_screen(5, 5, &[]), (5, 5));
    }

    #[test]
    fn keys_map() {
        assert_eq!(scancode(30), Some(0x1E)); // A position
        assert_eq!(scancode(105), Some(0xE04B)); // left arrow
        assert_eq!(scancode(125), Some(0xE05B)); // Super
        assert_eq!(scancode(240), None);
    }
}
