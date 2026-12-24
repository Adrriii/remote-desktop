//! The viewer's window on Windows, drawn with Direct2D. The tab strip is its title bar.
use crate::client::Client;
use crate::codec::{Frame, Rect};
use crate::host::{self, scancode};
use crate::net::{self, both, to_host};
use crate::ui::{self, Area, Paint};
use crate::viewer::{self, Cursor, Do, Edge, Image, Lock, NAME, Prefs, scaled};
use crate::window::app_icon;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, GetClipboardSequenceNumber};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};

/// Something arrived from the other computer.
const MSG_NEWS: u32 = WM_APP + 1;
/// The keyboard hook has caught keys.
const MSG_KEYS: u32 = WM_APP + 2;
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);

type App = viewer::App<Desk>;
type Place = (i32, i32, i32, i32);

struct Sheet {
    at: (i32, i32),
    w: usize,
    h: usize,
    px: Vec<u32>,
    bitmap: Option<ID2D1Bitmap>,
}

pub struct Desk {
    hwnd: HWND,
    factory: ID2D1Factory,
    target: Option<ID2D1HwndRenderTarget>,
    /// Pixels per logical unit.
    k: f64,
    picture: Option<ID2D1Bitmap>,
    picture_size: (usize, usize),
    crop: (usize, usize, usize, usize),
    shown: Place,
    sheets: [Option<Sheet>; 4],
    ghost: Option<Sheet>,
    ghost_at: (i32, i32),
    dirty: bool,
    /// The graphics card lost what it had; the whole picture is needed again.
    lost: bool,
    cursor: HCURSOR,
    made: Option<HICON>,
    /// Where the pointer was before the free mouse, and where it is held meanwhile.
    free: Option<(POINT, POINT)>,
    /// Done once the app is no longer borrowed, as Windows calls back at once.
    todo: Vec<Do>,
    hook: Option<HHOOK>,
    down: HashSet<u32>,
    /// The clipboard's number when it was last looked at.
    clip: u32,
    full: bool,
    before_full: WINDOWPLACEMENT,
    titled: String,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static CAUGHT: RefCell<Vec<(u32, bool)>> = const { RefCell::new(vec![]) };
    static HOOKED: RefCell<HashSet<u32>> = RefCell::default();
}
static NEWS: AtomicBool = AtomicBool::new(false);

fn class(name: &str) -> HSTRING {
    HSTRING::from(format!("remote-desktop-viewer-{name}"))
}

/// Brings the window that is open already to the front.
pub fn raise(name: &str) {
    unsafe {
        if let Ok(h) = FindWindowW(&class(name), None) {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            to_front(h);
        }
    }
}

/// The click was in the browser, so Windows would rather leave this window behind it.
pub unsafe fn to_front(h: HWND) {
    unsafe {
        // Having had input is what counts; this moves nothing.
        let i = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
        SendInput(&[i], size_of::<INPUT>() as i32);
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetForegroundWindow(h);
    }
}

pub fn choose_files(title: &str) -> Option<Vec<String>> {
    Some(crate::window::choose_files(title))
}

pub fn show(target: Option<net::Id>, address: Option<String>, name: &str) -> Result<()> {
    host::dpi_aware();
    unsafe {
        // Someone is looking at it, even if nothing here is touched.
        SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let module = GetModuleHandleW(None)?;
        let class = class(name);
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: module.into(),
            hIcon: app_icon(32),
            hIconSm: app_icon(16),
            hbrBackground: CreateSolidBrush(COLORREF(0x1b1510)),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        });
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), &class, &HSTRING::from(NAME), STYLE, CW_USEDEFAULT, CW_USEDEFAULT, 1280, 800, None, None, Some(module.into()), None)?;
        // Keeps the shadow and the animations of a normal window.
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cyBottomHeight: 1, ..Default::default() });
        DragAcceptFiles(hwnd, true);
        AddClipboardFormatListener(hwnd)?;

        let to = hwnd.0 as isize;
        let client = Client::new(target, Box::new(move || {
            if !NEWS.swap(true, Relaxed) {
                let _ = PostMessageW(Some(HWND(to as _)), MSG_NEWS, WPARAM(0), LPARAM(0));
            }
        }));
        let desk = Desk {
            hwnd,
            factory: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
            target: None,
            k: 1.0,
            picture: None,
            picture_size: (0, 0),
            crop: (0, 0, 1, 1),
            shown: (0, 0, 1, 1),
            sheets: [const { None }; 4],
            ghost: None,
            ghost_at: (0, 0),
            dirty: true,
            lost: false,
            cursor: LoadCursorW(None, IDC_ARROW)?,
            made: None,
            free: None,
            todo: vec![],
            hook: None,
            down: HashSet::new(),
            clip: 0,
            full: false,
            before_full: WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() },
            titled: String::new(),
        };
        let prefs = Prefs::load();
        let mut app = App::new(client.clone(), desk, prefs);
        app.repeat = key_repeat();
        APP.set(Some(app));
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        if prefs.full {
            with(|a| a.desk.window(Do::Full(true)));
        }
        to_front(hwnd);
        // Covers the times when Windows runs the messages itself, as while the window is dragged.
        SetTimer(Some(hwnd), 1, 100, None);
        std::thread::spawn(move || client.run(address));

        let mut m = MSG::default();
        'all: loop {
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                if m.message == WM_QUIT {
                    break 'all;
                }
                DispatchMessageW(&m);
            }
            let wait = step(hwnd);
            MsgWaitForMultipleObjectsEx(None, wait.as_millis() as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
        if let Some(a) = APP.take() {
            a.client.send(to_host::RELEASE, &[]);
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

/// Per second and milliseconds before the first, as set in Windows.
fn key_repeat() -> (i32, i32) {
    let (mut speed, mut delay) = (31u32, 1i32);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETKEYBOARDSPEED, 0, Some((&raw mut speed).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let _ = SystemParametersInfoW(SPI_GETKEYBOARDDELAY, 0, Some((&raw mut delay).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    // 0 is about 2.5 per second, 31 about 30; delays go in steps of a quarter second.
    ((2.5 + speed.min(31) as f32 * 27.5 / 31.0) as i32, (delay.clamp(0, 3) + 1) * 250)
}

/// Runs `f` on the app, then what it wants of the window. None while it is busy, as Windows may call
/// back in the middle of something.
fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let (r, todo, hwnd) = APP.with(|a| {
        let mut a = a.try_borrow_mut().ok()?;
        let a = a.as_mut()?;
        let r = f(a);
        Some((r, std::mem::take(&mut a.desk.todo), a.desk.hwnd))
    })?;
    for t in todo {
        unsafe { carry_out(hwnd, t) };
    }
    Some(r)
}

unsafe fn carry_out(hwnd: HWND, what: Do) {
    let drag = |code: u32| unsafe {
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = ReleaseCapture();
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(code as usize)), Some(LPARAM((p.y as i16 as isize) << 16 | (p.x as u16 as isize))));
    };
    unsafe {
        match what {
            Do::Minimize => drop(ShowWindow(hwnd, SW_MINIMIZE)),
            Do::Maximize(on) => drop(ShowWindow(hwnd, if on { SW_MAXIMIZE } else { SW_RESTORE })),
            Do::Move => drag(HTCAPTION),
            Do::Resize(e) => drag(edge_code(e)),
            Do::Full(true) => {
                let mut now = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(hwnd, &mut now);
                let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut m);
                if with(|a| !std::mem::replace(&mut a.desk.full, true) && { a.desk.before_full = now; true }) != Some(true) {
                    return;
                }
                let r = m.rcMonitor;
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN).0 as isize);
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOOWNERZORDER);
            }
            Do::Full(false) => {
                let Some(Some(before)) = with(|a| std::mem::take(&mut a.desk.full).then_some(a.desk.before_full)) else { return };
                SetWindowLongPtrW(hwnd, GWL_STYLE, (STYLE | WS_VISIBLE).0 as isize);
                let _ = SetWindowPlacement(hwnd, &before);
                let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER);
            }
        }
    }
    step(hwnd);
}

fn edge_code(e: Edge) -> u32 {
    match e {
        Edge::Left => HTLEFT,
        Edge::Right => HTRIGHT,
        Edge::Top => HTTOP,
        Edge::Bottom => HTBOTTOM,
        Edge::TopLeft => HTTOPLEFT,
        Edge::TopRight => HTTOPRIGHT,
        Edge::BottomLeft => HTBOTTOMLEFT,
        Edge::BottomRight => HTBOTTOMRIGHT,
    }
}

/// Brings everything up to date. Returns how long it can wait for the next time.
fn step(hwnd: HWND) -> Duration {
    let r = with(|a| {
        for (k, down) in CAUGHT.take() {
            a.press(k, down);
        }
        a.look_around();
        if let Err(e) = a.update() {
            eprintln!("window: {e:#}");
        }
        a.repeat_key();
        (a.closed, a.next_wakeup())
    });
    match r {
        Some((true, _)) => {
            let _ = unsafe { DestroyWindow(hwnd) };
            Duration::from_millis(10)
        }
        Some((_, t)) => t,
        None => Duration::from_millis(10),
    }
}

impl App {
    /// Takes over what the window has become since the last time.
    fn look_around(&mut self) {
        let h = self.desk.hwnd;
        let (mut r, iconic, zoomed, dpi) = (RECT::default(), unsafe { IsIconic(h) }.as_bool(), unsafe { IsZoomed(h) }.as_bool(), unsafe { GetDpiForWindow(h) }.max(96));
        let _ = unsafe { GetClientRect(h, &mut r) };
        if iconic || r.right <= 0 || r.bottom <= 0 {
            // Nothing is kept for a window that nobody sees; it is drawn whole when it is back.
            self.configured = false;
            self.damage.clear();
            self.redraw = true;
            return;
        }
        if self.desk.lost {
            self.desk.lost = false;
            self.redraw = true;
        }
        let scale = dpi * 120 / 96;
        let k = scale as f64 / 120.0;
        let window = ((r.right as f64 / k).round() as i32, (r.bottom as f64 / k).round() as i32);
        let now = (window, scale, self.desk.full, zoomed && !self.desk.full, true);
        if now != (self.window, self.scale, self.fullscreen, self.maximized, self.configured) {
            let full = self.desk.full != self.fullscreen;
            if self.scale != scale {
                self.cursor_now = Cursor::Unset;
            }
            (self.window, self.scale, self.fullscreen, self.maximized, self.configured) = now;
            self.relayout = true;
            if full {
                self.controls = false;
                self.grab_shortcuts();
                self.tell_about_tabs();
            }
        }
        let host = self.client.view.lock().unwrap().host.clone();
        if host != self.desk.titled {
            let _ = unsafe { SetWindowTextW(h, &HSTRING::from(if host.is_empty() { NAME.into() } else { format!("{host} - {NAME}") })) };
            self.desk.titled = host;
        }
        self.send_clipboard();
    }

    /// Text copied here goes to the other computer; what was copied before connecting, too.
    fn send_clipboard(&mut self) {
        let n = unsafe { GetClipboardSequenceNumber() };
        if n == self.desk.clip || !self.live() || !self.focus {
            return;
        }
        self.desk.clip = n;
        if !self.prefs.clipboard || self.to_copy.is_some() {
            return;
        }
        let (client, last) = (self.client.clone(), self.last_clip.clone());
        // Another program may hold the clipboard for a while.
        std::thread::spawn(move || {
            if let Ok(Some(t)) = host::get_clipboard() {
                if t.len() <= 4 << 20 && App::is_news(&last, &t) {
                    client.send(both::CLIPBOARD, t.as_bytes());
                }
            }
        });
    }

    /// Windows repeats held keys; the app does that itself.
    fn press(&mut self, k: u32, down: bool) {
        if if down { self.desk.down.insert(k) } else { self.desk.down.remove(&k) } {
            self.key(k, down);
        }
    }

    fn pointer_at(&mut self, lp: LPARAM) {
        let (x, y) = (lp.0 as i16 as f64, (lp.0 >> 16) as i16 as f64);
        if !std::mem::replace(&mut self.inside, true) {
            self.cursor_now = Cursor::Unset;
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.desk.hwnd, dwHoverTime: 0 };
            // In a test the real pointer is elsewhere, so it would leave at once.
            if !net::trial() || std::env::var_os("REMOTE_DESKTOP_SEEN").is_some() {
                let _ = unsafe { TrackMouseEvent(&mut t) };
            }
        }
        if let Some((_, held)) = self.desk.free {
            let mut p = POINT::default();
            let _ = unsafe { GetCursorPos(&mut p) };
            if (p.x, p.y) != (held.x, held.y) {
                // First, as this movement may be the one that lets the mouse go.
                let _ = unsafe { SetCursorPos(held.x, held.y) };
                self.moved_by((p.x - held.x) as f64 / self.desk.k, (p.y - held.y) as f64 / self.desk.k);
            }
        } else {
            self.moved(x / self.desk.k, y / self.desk.k);
        }
    }
}

// ---------------------------------------------------------------- drawing

fn rect(l: f64, t: f64, w: f64, h: f64) -> D2D_RECT_F {
    D2D_RECT_F { left: l as f32, top: t as f32, right: (l + w) as f32, bottom: (t + h) as f32 }
}

fn bitmap(t: &ID2D1HwndRenderTarget, w: usize, h: usize, px: Option<&[u32]>, see_through: bool) -> Result<ID2D1Bitmap> {
    let p = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: if see_through { D2D1_ALPHA_MODE_PREMULTIPLIED } else { D2D1_ALPHA_MODE_IGNORE } },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    debug_assert!(px.is_none_or(|p| p.len() >= w * h));
    Ok(unsafe { t.CreateBitmap(D2D_SIZE_U { width: w as u32, height: h as u32 }, px.map(|p| p.as_ptr().cast()), w as u32 * 4, &p)? })
}

viewer::is_window!(Desk);

impl Desk {
    /// The window's own surface. It goes away with the graphics driver, so it is made on demand.
    fn target(&mut self) -> Result<ID2D1HwndRenderTarget> {
        if let Some(t) = &self.target {
            return Ok(t.clone());
        }
        let mut r = RECT::default();
        let format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE };
        let t = unsafe {
            GetClientRect(self.hwnd, &mut r)?;
            self.factory.CreateHwndRenderTarget(
                &D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: format, dpiX: 96.0, dpiY: 96.0, usage: if net::trial() { D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE } else { D2D1_RENDER_TARGET_USAGE_NONE }, ..Default::default() },
                // Shown at once: waiting for the display would only add delay, and Windows never tears a window.
                &D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: self.hwnd, pixelSize: D2D_SIZE_U { width: r.right.max(1) as u32, height: r.bottom.max(1) as u32 }, presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY },
            )?
        };
        self.target = Some(t.clone());
        Ok(t)
    }

    pub fn commit(&mut self) {
        self.dirty = true;
    }

    pub fn size(&mut self, _: (i32, i32), scale: u32) -> Result<()> {
        self.k = scale as f64 / 120.0;
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        self.dirty = true;
        if self.target().and_then(|t| Ok(unsafe { t.Resize(&D2D_SIZE_U { width: r.right.max(1) as u32, height: r.bottom.max(1) as u32 })? })).is_err() {
            self.forget();
        }
        Ok(())
    }

    pub fn picture(&mut self, w: usize, h: usize) -> Result<()> {
        self.picture = None;
        self.picture_size = (w, h);
        Ok(())
    }

    pub fn place_picture(&mut self, shown: Place) {
        self.shown = shown;
        self.dirty = true;
    }

    pub fn present(&mut self, f: &Frame, damage: &[Rect], crop: (usize, usize, usize, usize), shown: Place) -> bool {
        (self.crop, self.shown, self.dirty) = (crop, shown, true);
        let mut upload = || -> Result<()> {
            let t = self.target()?;
            if self.picture.is_none() {
                self.picture = Some(bitmap(&t, f.w, f.h, Some(&f.px), false)?);
                return Ok(());
            }
            let b = self.picture.as_ref().context("no picture")?;
            for r in damage {
                let to = D2D_RECT_U { left: r.x as u32, top: r.y as u32, right: (r.x + r.w) as u32, bottom: (r.y + r.h) as u32 };
                unsafe { b.CopyFromMemory(Some(&to), f.px[r.y * f.w + r.x..].as_ptr().cast(), f.w as u32 * 4)? };
            }
            Ok(())
        };
        if let Err(e) = upload() {
            eprintln!("picture: {e:#}");
            self.forget();
        }
        true
    }

    /// Starts again from nothing on the graphics card.
    fn forget(&mut self) {
        (self.target, self.picture) = (None, None);
        for s in self.sheets.iter_mut().flatten().chain(&mut self.ghost) {
            s.bitmap = None;
        }
        (self.dirty, self.lost) = (true, true);
    }

    pub fn draw_sheet(&mut self, i: usize, place: Area, _: bool, p: Paint) -> Result<()> {
        let at = |v: f32| (v as f64 * self.k).round() as i32;
        self.sheets[i] = Some(Sheet { at: (at(place.x), at(place.y)), w: p.w, h: p.h, px: p.px, bitmap: None });
        self.dirty = true;
        Ok(())
    }
    pub fn clear_sheet(&mut self, i: usize) {
        self.sheets[i] = None;
        self.dirty = true;
    }

    pub fn draw_ghost(&mut self, i: Image) {
        let (w, h) = self.in_pixels(i.size);
        self.ghost = Some(Sheet { at: (w, h), w: i.w, h: i.h, px: i.px, bitmap: None });
        self.dirty = true;
    }
    pub fn move_ghost(&mut self, x: i32, y: i32) {
        self.ghost_at = (x, y);
        self.dirty = true;
    }
    pub fn hide_ghost(&mut self) {
        self.ghost = None;
        self.dirty = true;
    }

    fn in_pixels(&self, (w, h): (i32, i32)) -> (i32, i32) {
        ((w as f64 * self.k).round().max(1.0) as i32, (h as f64 * self.k).round().max(1.0) as i32)
    }

    /// Where the picture goes, in pixels. Exactly its own size when it is meant to be that.
    fn picture_rect(&self) -> (f64, f64, f64, f64) {
        let ((x, y, w, h), k) = (self.shown, self.k);
        let near = |to: i32, own: usize| if (to as f64 * k - own as f64).abs() < 1.5 { own as f64 } else { (to as f64 * k).round() };
        ((x as f64 * k).round(), (y as f64 * k).round(), near(w, self.crop.2), near(h, self.crop.3))
    }

    /// Draws the window if anything on it has changed.
    pub fn finish(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.dirty) {
            return Ok(());
        }
        let r = self.render();
        if r.is_err() {
            self.forget();
        }
        r
    }

    fn render(&mut self) -> Result<()> {
        let t = self.target()?;
        for s in self.sheets.iter_mut().flatten().chain(&mut self.ghost).filter(|s| s.bitmap.is_none()) {
            s.bitmap = Some(bitmap(&t, s.w, s.h, Some(&s.px), true)?);
        }
        let c = |s: u32| (ui::INK >> s & 255) as f32 / 255.0;
        unsafe {
            t.BeginDraw();
            t.Clear(Some(&D2D1_COLOR_F { r: c(16), g: c(8), b: c(0), a: 1.0 }));
            let (x, y, w, h) = self.picture_rect();
            if let Some(b) = &self.picture {
                let (cx, cy, cw, ch) = self.crop;
                let how = if (w, h) == (cw as f64, ch as f64) { D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_BITMAP_INTERPOLATION_MODE_LINEAR };
                t.DrawBitmap(b, Some(&rect(x, y, w, h)), 1.0, how, Some(&rect(cx as f64, cy as f64, cw as f64, ch as f64)));
            }
            if let Some((s, b)) = self.ghost.as_ref().and_then(|s| Some((s, s.bitmap.as_ref()?))) {
                let (gx, gy) = ((self.ghost_at.0 as f64 * self.k).round(), (self.ghost_at.1 as f64 * self.k).round());
                t.PushAxisAlignedClip(&rect(x, y, w, h), D2D1_ANTIALIAS_MODE_ALIASED);
                t.DrawBitmap(b, Some(&rect(gx, gy, s.at.0 as f64, s.at.1 as f64)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                t.PopAxisAlignedClip();
            }
            for (s, b) in self.sheets.iter().flatten().filter_map(|s| Some((s, s.bitmap.as_ref()?))) {
                t.DrawBitmap(b, Some(&rect(s.at.0 as f64, s.at.1 as f64, s.w as f64, s.h as f64)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
            }
            #[cfg(feature = "dev")]
            save(&t)?;
            t.EndDraw(None, None)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ pointer, keys, clipboard

    pub fn set_cursor(&mut self, want: Cursor, image: Option<Image>, _: u32) {
        let old = self.made.take();
        self.cursor = match want {
            Cursor::Arrow => unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
            Cursor::Remote => {
                self.made = image.and_then(|i| make_cursor(&i, self.in_pixels(i.size), self.k));
                self.made.map(|c| HCURSOR(c.0)).unwrap_or_default()
            }
            _ => HCURSOR::default(),
        };
        unsafe {
            SetCursor(Some(self.cursor).filter(|c| !c.is_invalid()));
            if let Some(o) = old {
                let _ = DestroyIcon(o);
            }
        }
    }

    pub fn lock(&mut self) -> Lock {
        let mut was = POINT::default();
        let _ = unsafe { GetCursorPos(&mut was) };
        self.free = Some((was, was));
        self.hold();
        Lock::Done
    }

    /// Keeps the free mouse in the middle of the window, also after the window or the monitors
    /// changed, and inside it however fast it is moved.
    fn hold(&mut self) {
        let Some((was, held)) = self.free else { return };
        let (mut r, mut from) = (RECT::default(), POINT::default());
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let _ = ClientToScreen(self.hwnd, &mut from);
        }
        let mid = POINT { x: from.x + r.right / 2, y: from.y + r.bottom / 2 };
        if (mid.x, mid.y) != (held.x, held.y) || held.x == was.x && held.y == was.y {
            let all = RECT { left: from.x, top: from.y, right: from.x + r.right, bottom: from.y + r.bottom };
            unsafe {
                let _ = SetCursorPos(mid.x, mid.y);
                let _ = ClipCursor(Some(&all));
            }
            self.free = Some((was, mid));
        }
    }
    pub fn unlock(&mut self, at: Option<(f64, f64)>) {
        if let Some((mut was, _)) = self.free.take() {
            if let Some((x, y)) = at {
                was = POINT { x: (x * self.k) as i32, y: (y * self.k) as i32 };
                let _ = unsafe { ClientToScreen(self.hwnd, &mut was) };
            }
            unsafe {
                let _ = ClipCursor(None);
                let _ = SetCursorPos(was.x, was.y);
            }
        }
    }

    pub fn window(&mut self, what: Do) {
        self.todo.push(what);
    }

    /// In full screen, keys such as Alt+Tab and the Windows key are caught before Windows acts on them.
    pub fn grab_keys(&mut self, on: bool) {
        if on && self.hook.is_none() {
            self.hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), GetModuleHandleW(None).ok().map(Into::into), 0) }.ok();
        } else if !on {
            if let Some(h) = self.hook.take() {
                let _ = unsafe { UnhookWindowsHookEx(h) };
            }
        }
    }

    pub fn copy(&mut self, text: String) {
        if let Err(e) = host::set_clipboard(&text) {
            eprintln!("clipboard: {e:#}");
        }
        self.clip = unsafe { GetClipboardSequenceNumber() };
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.grab_keys(false);
        self.unlock(None);
    }
}

/// The other computer's pointer as a Windows one, at the size it has in the picture.
fn make_cursor(i: &Image, (w, h): (i32, i32), k: f64) -> Option<HICON> {
    let (w, h) = (w.min(512), h.min(512));
    let head = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let px = scaled(i, w as usize, h as usize);
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &head, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        bits.cast::<u32>().copy_from_nonoverlapping(px.as_ptr(), px.len());
        let mask = CreateBitmap(w, h, 1, 1, None);
        let hot = |v: i32, most: i32| ((v as f64 * k).round() as i32).clamp(0, most - 1) as u32;
        let c = CreateIconIndirect(&ICONINFO { fIcon: false.into(), xHotspot: hot(i.hot.0, w), yHotspot: hot(i.hot.1, h), hbmMask: mask, hbmColor: color });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        c.ok()
    }
}

// ---------------------------------------------------------------- keys

/// The key's Linux code, which is what travels.
fn code(scan: u32, extended: bool) -> Option<u32> {
    let want = match (scan, extended) {
        // Pause and Num Lock share a scan code, told apart by the wrong flag.
        (0x45, false) => return Some(119),
        (0x45, true) => return Some(69),
        // Alt+Print Screen has a code of its own.
        (0x54, false) => return Some(99),
        (s, true) => 0xE000 | s as u16,
        (s, false) => s as u16,
    };
    (1..=255u16).find(|&k| scancode(k) == Some(want)).map(Into::into)
}

/// AltGr arrives as a left Ctrl that nobody pressed, then the right Alt.
unsafe fn is_part_of_altgr(vk: u32, extended: bool) -> bool {
    if vk != VK_CONTROL.0 as u32 || extended {
        return false;
    }
    let mut next = MSG::default();
    unsafe {
        let time = GetMessageTime() as u32;
        PeekMessageW(&mut next, None, WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE).as_bool()
            && matches!(next.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
            && next.wParam.0 == VK_MENU.0 as usize
            && next.lParam.0 >> 24 & 1 == 1
            && next.time == time
    }
}

unsafe extern "system" fn keyboard(n: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if n == HC_ACTION as i32 {
            let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
            let up = k.flags.contains(LLKHF_UP);
            let ours = APP.with(|a| a.try_borrow().ok().and_then(|a| a.as_ref().map(|a| (a.desk.hwnd, a.focus))));
            // Keys that programs type here, such as a password manager, come the normal way.
            if let Some((hwnd, true)) = ours.filter(|(h, _)| GetForegroundWindow() == *h && !k.flags.contains(LLKHF_INJECTED)) {
                // The Ctrl that comes with AltGr.
                if k.scanCode == 0x21D {
                    return LRESULT(1);
                }
                if let Some(c) = code(k.scanCode, k.flags.contains(LLKHF_EXTENDED)) {
                    CAUGHT.with_borrow_mut(|v| v.push((c, !up)));
                    let _ = PostMessageW(Some(hwnd), MSG_KEYS, WPARAM(0), LPARAM(0));
                    // A key that went down before this began goes up for Windows, too.
                    let known = HOOKED.with_borrow_mut(|h| if up { h.remove(&c) } else { h.insert(c); true });
                    if known {
                        return LRESULT(1);
                    }
                }
            }
        }
        CallNextHookEx(None, n, wp, lp)
    }
}

// ---------------------------------------------------------------- messages

unsafe extern "system" fn procedure(hwnd: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let otherwise = || unsafe { DefWindowProcW(hwnd, m, wp, lp) };
    let done = LRESULT(0);
    unsafe {
        match m {
            WM_NCCALCSIZE if wp.0 != 0 => {
                // No title bar and no borders: all of it is ours. A maximized window hangs over the
                // display's edges by its borders, which are taken off here.
                if IsZoomed(hwnd).as_bool() {
                    let r = &mut *(lp.0 as *mut RECT);
                    let dpi = GetDpiForWindow(hwnd);
                    let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    let (x, y) = (GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + pad, GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + pad);
                    (r.left, r.top, r.right, r.bottom) = (r.left + x, r.top + y, r.right - x, r.bottom - y);
                    let mut bar = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, ..Default::default() };
                    if SHAppBarMessage(ABM_GETSTATE, &mut bar) as u32 & ABS_AUTOHIDE != 0 {
                        // A taskbar that hides itself needs one line to come back from.
                        r.bottom -= 1;
                    }
                }
                done
            }
            WM_NCHITTEST => {
                let mut p = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut p);
                let e = with(|a| a.edge_at(p.x as f64 / a.desk.k, p.y as f64 / a.desk.k).filter(|_| a.desk.free.is_none())).flatten();
                LRESULT(e.map_or(HTCLIENT, edge_code) as isize)
            }
            // Without the -1 Windows draws its old frame over ours.
            WM_NCACTIVATE => DefWindowProcW(hwnd, m, wp, LPARAM(-1)),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                with(|a| a.desk.dirty = true);
                step(hwnd);
                done
            }
            WM_SIZE | WM_MOVE | WM_DISPLAYCHANGE | WM_TIMER | MSG_KEYS => {
                with(|a| a.desk.hold());
                step(hwnd);
                done
            }
            MSG_NEWS => {
                NEWS.store(false, Relaxed);
                step(hwnd);
                done
            }
            WM_DPICHANGED => {
                let r = *(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                done
            }
            WM_GETMINMAXINFO => {
                let k = GetDpiForWindow(hwnd).max(96) as i32;
                (*(lp.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 560 * k / 96, y: 420 * k / 96 };
                done
            }
            WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT => {
                if let Some(c) = with(|a| a.desk.cursor) {
                    SetCursor(Some(c).filter(|c| !c.is_invalid()));
                }
                LRESULT(1)
            }
            WM_MOUSEMOVE => {
                with(|a| {
                    a.pointer_at(lp);
                    a.pointer_frame();
                });
                done
            }
            WM_MOUSELEAVE => {
                with(|a| (a.inside, a.pressed_here) = (false, None));
                done
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let (b, down) = match m {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => (0, m == WM_LBUTTONDOWN),
                    WM_RBUTTONDOWN | WM_RBUTTONUP => (1, m == WM_RBUTTONDOWN),
                    WM_MBUTTONDOWN | WM_MBUTTONUP => (2, m == WM_MBUTTONDOWN),
                    _ => (2 + (wp.0 >> 16 & 3) as u8, m == WM_XBUTTONDOWN),
                };
                // Until all buttons are up again, movements outside the window count as well.
                if down {
                    SetCapture(hwnd);
                } else if wp.0 & 0x73 == 0 {
                    let _ = ReleaseCapture();
                }
                with(|a| {
                    if a.desk.free.is_none() {
                        a.pointer_at(lp);
                    }
                    a.button(b, down);
                });
                LRESULT(matches!(m, WM_XBUTTONDOWN | WM_XBUTTONUP) as isize)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let n = (wp.0 >> 16) as i16 as i32;
                with(|a| {
                    if m == WM_MOUSEWHEEL { a.wheel120.1 -= n } else { a.wheel120.0 += n }
                    a.pointer_frame();
                });
                done
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let (scan, extended, down) = ((lp.0 >> 16 & 0xff) as u32, lp.0 >> 24 & 1 == 1, matches!(m, WM_KEYDOWN | WM_SYSKEYDOWN));
                // In a window, Alt+F4 closes the window.
                if m == WM_SYSKEYDOWN && wp.0 == VK_F4.0 as usize {
                    return otherwise();
                }
                if is_part_of_altgr(wp.0 as u32, extended) {
                    return done;
                }
                if let Some(k) = code(scan, extended) {
                    with(|a| {
                        // Windows only tells when Print Screen is let go.
                        if k == 99 && !down {
                            a.press(k, true);
                        }
                        a.press(k, down);
                    });
                }
                done
            }
            WM_SETFOCUS => {
                with(|a| a.focus = true);
                done
            }
            WM_KILLFOCUS => {
                HOOKED.take();
                with(|a| {
                    a.focus = false;
                    a.held = None;
                    a.mods = [false; 6];
                    a.desk.down.clear();
                    a.client.send(to_host::RELEASE, &[]);
                });
                done
            }
            WM_DROPFILES => {
                let d = HDROP(wp.0 as _);
                let files = (0..DragQueryFileW(d, u32::MAX, None))
                    .map(|i| {
                        let mut b = vec![0u16; DragQueryFileW(d, i, None) as usize + 1];
                        let n = DragQueryFileW(d, i, Some(&mut b)) as usize;
                        std::path::PathBuf::from(<std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&b[..n]))
                    })
                    .collect();
                DragFinish(d);
                with(|a| {
                    if a.live() {
                        a.client.drop_files(files);
                    }
                });
                done
            }
            WM_CLOSE => {
                with(|a| a.closed = true);
                step(hwnd);
                done
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                done
            }
            _ => otherwise(),
        }
    }
}

// ---------------------------------------------------------------- sound

/// Plays what arrives until the sender goes away.
pub fn speaker() -> mpsc::SyncSender<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    std::thread::spawn(move || {
        if let Err(e) = play(&rx) {
            eprintln!("sound: {e:#}");
            // The output changed or is missing. The next sound tries again, but not at once.
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    tx
}

fn play(rx: &mpsc::Receiver<Vec<u8>>) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = e.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let f = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 192_000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 1_000_000, 0, &f, None)?;
        let (size, out): (u32, IAudioRenderClient) = (client.GetBufferSize()?, client.GetService()?);
        let mut going = false;
        for b in rx {
            let mut left = &b[..b.len() & !3];
            // After a pause a little is kept in hand, so that small delays are not heard.
            if client.GetCurrentPadding()? == 0 {
                let n = 960.min(size);
                out.GetBuffer(n)?;
                out.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
            while !left.is_empty() {
                let n = (size - client.GetCurrentPadding()?).min(left.len() as u32 / 4);
                if n > 0 {
                    out.GetBuffer(n)?.copy_from_nonoverlapping(left.as_ptr(), n as usize * 4);
                    out.ReleaseBuffer(n, 0)?;
                    left = &left[n as usize * 4..];
                }
                if !std::mem::replace(&mut going, true) {
                    client.Start()?;
                }
                if !left.is_empty() {
                    std::thread::sleep(Duration::from_millis(3));
                }
            }
        }
        client.Stop()?;
    }
    Ok(())
}

/// For the tests: a file dropped on the window, the way Explorer does it.
#[cfg(feature = "dev")]
pub fn drop_on(hwnd: HWND, file: &str) {
    use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::DROPFILES;
    let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let name: Vec<u16> = file.encode_utf16().chain([0, 0]).collect();
    unsafe {
        let Ok(m) = GlobalAlloc(GHND, size_of::<DROPFILES>() + name.len() * 2) else { return };
        let p = GlobalLock(m).cast::<u8>();
        p.cast::<DROPFILES>().write_unaligned(head);
        p.add(size_of::<DROPFILES>()).cast::<u16>().copy_from_nonoverlapping(name.as_ptr(), name.len());
        let _ = GlobalUnlock(m);
        let _ = PostMessageW(Some(hwnd), WM_DROPFILES, WPARAM(m.0 as usize), LPARAM(0));
    }
}

/// For the tests: where the next drawing is saved as well.
#[cfg(feature = "dev")]
pub static SAVE_TO: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Saves what was just drawn, read back from the graphics card.
#[cfg(feature = "dev")]
unsafe fn save(t: &ID2D1HwndRenderTarget) -> Result<()> {
    use windows::core::Interface;
    let Some(to) = SAVE_TO.lock().unwrap().take() else { return Ok(()) };
    unsafe {
        let size = t.GetPixelSize();
        let (w, h) = (size.width as i32, size.height as i32);
        let gdi: ID2D1GdiInteropRenderTarget = t.cast()?;
        let from = gdi.GetDC(D2D1_DC_INITIALIZE_MODE_COPY)?;
        let dc = CreateCompatibleDC(None);
        let head = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let b = CreateDIBSection(None, &head, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let old = SelectObject(dc, b.into());
        BitBlt(dc, 0, 0, w, h, Some(from), 0, 0, SRCCOPY)?;
        let _ = GdiFlush();
        let px: Vec<u32> = std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize).iter().map(|p| p | 0xff00_0000).collect();
        SelectObject(dc, old);
        let _ = DeleteObject(b.into());
        let _ = DeleteDC(dc);
        gdi.ReleaseDC(None)?;
        std::fs::write(to, crate::dev::png(w as usize, h as usize, &px))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_come_back_as_they_were_sent() {
        for k in 1..=255u16 {
            // These have one code on Windows and two on Linux, or arrive in their own way.
            if let Some(s) = scancode(k).filter(|_| !matches!(k, 69 | 84)) {
                assert_eq!(code(s as u32 & 0xff, s >= 0xE000), Some(k as u32), "key {k}");
            }
        }
        assert_eq!((code(0x45, false), code(0x45, true), code(0x37, true)), (Some(119), Some(69), Some(99)));
    }

    #[test]
    fn pointers_keep_their_pixels() {
        let i = Image { w: 2, h: 1, px: vec![0x8040_2010, 0xff01_0203], size: (2, 1), hot: (0, 0) };
        assert_eq!(scaled(&i, 2, 1), [0x8080_4020, 0xff01_0203]);
        assert_eq!(scaled(&i, 4, 2).len(), 8);
    }
}
