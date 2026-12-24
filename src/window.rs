//! The app's small windows on Windows (drawn by `ui`) and its tray icon.
use crate::ui::{self, Action, Hits, PANEL_SIZE, Paint, Panel};
use crate::{agent, net, stream};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

pub const PIN_TIME: Duration = Duration::from_secs(120);
const MSG_CHANGED: u32 = WM_APP + 1;
const MSG_TRAY: u32 = WM_APP + 2;

/// A window handle other threads may post to.
#[derive(Clone, Copy)]
pub struct Handle(isize);

impl Handle {
    fn post(self, m: u32) {
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as _)), m, WPARAM(0), LPARAM(0)) };
    }
    pub fn close(self) {
        self.post(WM_APP + 3);
    }
    /// For what was asked for in the browser, which is in front then.
    pub fn to_front(self) {
        unsafe { crate::win::to_front(HWND(self.0 as _)) };
    }
}

/// What a panel shows. Changing it from any thread redraws the window.
#[derive(Clone)]
pub struct Shown(Arc<Mutex<(Panel, Option<Handle>)>>);

impl Shown {
    pub fn set(&self, p: Panel) {
        let mut s = self.0.lock().unwrap();
        s.0 = p;
        if let Some(h) = s.1 {
            h.post(MSG_CHANGED);
        }
    }
}

struct State {
    shown: Shown,
    hits: Hits,
    hover: Option<Action>,
    started: Instant,
    act: Box<dyn Fn(Action, &Shown) -> bool>,
}

/// Opens a panel on its own thread. `act` gets each button press and returns true to close.
pub fn open(panel: Panel, act: impl Fn(Action, &Shown) -> bool + Send + 'static) -> (Handle, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let t = std::thread::spawn(move || unsafe {
        let shown = Shown(Arc::new(Mutex::new((panel, None))));
        let state = Box::new(State { shown: shown.clone(), hits: vec![], hover: None, started: Instant::now(), act: Box::new(act) });
        let h = create(state);
        shown.0.lock().unwrap().1 = Some(h);
        let _ = tx.send(h);
        pump();
    });
    (rx.recv().unwrap_or(Handle(0)), t)
}

/// Shows a panel and waits until it is closed.
pub fn tell(p: &Panel) {
    let _ = open(p.clone(), |_, _| true).1.join();
}

unsafe fn pump() {
    let mut m = MSG::default();
    unsafe {
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

pub fn app_icon(size: i32) -> HICON {
    unsafe {
        let m = GetModuleHandleW(None).unwrap_or_default();
        LoadImageW(Some(m.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_SHARED).map(|h| HICON(h.0)).unwrap_or_default()
    }
}

unsafe fn create(state: Box<State>) -> Handle {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("remote-desktop-panel");
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(panel_proc),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: app_icon(32),
            hIconSm: app_icon(16),
            hbrBackground: CreateSolidBrush(COLORREF(0x1b1510)),
            lpszClassName: class,
            ..Default::default()
        });
        let (panel, dpi) = (state.shown.0.lock().unwrap().0.clone(), GetDpiForSystem());
        let style = WS_CAPTION | WS_SYSMENU;
        let ex = if matches!(panel, Panel::Pin(..)) { WS_EX_TOPMOST } else { WINDOW_EX_STYLE(0) };
        let k = dpi as f32 / 96.0;
        let mut r = RECT { left: 0, top: 0, right: (PANEL_SIZE.0 * k) as i32, bottom: (PANEL_SIZE.1 * k) as i32 };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2);
        let hwnd = CreateWindowExW(ex, class, &HSTRING::from(ui::title(&panel)), style, x, y, w, h, None, None, Some(module.into()), Some(Box::into_raw(state).cast())).unwrap_or_default();
        let dark = 1i32;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const dark).cast(), 4);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetTimer(Some(hwnd), 1, 33, None);
        Handle(hwnd.0 as isize)
    }
}

unsafe extern "system" fn panel_proc(hwnd: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if m == WM_NCCREATE {
            let c = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, c.lpCreateParams as isize);
            return DefWindowProcW(hwnd, m, wp, lp);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, m, wp, lp);
        }
        let k = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let at = || ((lp.0 as i16) as f32 / k, ((lp.0 >> 16) as i16) as f32 / k);
        let press = |a: Action| {
            let s = &*ptr;
            if (s.act)(a, &s.shown) {
                let _ = DestroyWindow(hwnd);
            }
        };
        match m {
            WM_PAINT => {
                let s = &mut *ptr;
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let mut p = Paint::new(PANEL_SIZE.0, PANEL_SIZE.1, k);
                let mut panel = s.shown.0.lock().unwrap().0.clone();
                if let Panel::Pin(.., left) = &mut panel {
                    *left = 1.0 - s.started.elapsed().as_secs_f32() / PIN_TIME.as_secs_f32();
                }
                s.hits = ui::panel(&mut p, &panel, s.started.elapsed().as_secs_f32(), s.hover);
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut b = BITMAPINFO::default();
                b.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: p.w as i32, biHeight: -(p.h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() };
                SetDIBitsToDevice(dc, 0, 0, p.w as u32, p.h as u32, 0, 0, 0, p.h as u32, p.px.as_ptr().cast(), &b, DIB_RGB_COLORS);
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_TIMER => {
                let s = &*ptr;
                let panel = s.shown.0.lock().unwrap().0.clone();
                if matches!(panel, Panel::Pin(..)) && s.started.elapsed() > PIN_TIME {
                    let _ = DestroyWindow(hwnd);
                } else if matches!(panel, Panel::Pin(..) | Panel::Installing) {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            MSG_CHANGED => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                let (s, (x, y)) = (&mut *ptr, at());
                let h = ui::hit(&s.hits, x, y);
                if h != s.hover {
                    s.hover = h;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = at();
                if let Some(a) = ui::hit(&(*ptr).hits, x, y) {
                    press(a);
                }
                return LRESULT(0);
            }
            WM_KEYDOWN => {
                let hits = &(*ptr).hits;
                if wp.0 == VK_ESCAPE.0 as usize {
                    press(Action::Close);
                } else if wp.0 == VK_RETURN.0 as usize && matches!((*ptr).shown.0.lock().unwrap().0, Panel::Pin(..)) == false {
                    if let Some(a) = hits.first().map(|h| h.1) {
                        press(a);
                    }
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                // Not while files are being put in place.
                let busy = matches!((*ptr).shown.0.lock().unwrap().0, Panel::Installing);
                if !busy {
                    press(Action::Close);
                }
                return LRESULT(0);
            }
            m if m == WM_APP + 3 => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
                PostQuitMessage(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, m, wp, lp)
    }
}

// ---------------------------------------------------------------- tray icon

struct Tray {
    window: Option<Handle>,
    connected: Option<String>,
    /// Waiting to be shown as a notification.
    news: Vec<(String, String)>,
}
static TRAY: Mutex<Tray> = Mutex::new(Tray { window: None, connected: None, news: vec![] });

pub fn connected(name: Option<&str>) {
    let mut t = TRAY.lock().unwrap();
    if t.connected.as_deref() == name {
        return;
    }
    // Only the tray icon tells; nothing appears on the screen that is being shared.
    t.connected = name.map(Into::into);
    if let Some(w) = t.window {
        w.post(MSG_CHANGED);
    }
}

pub fn news(title: String, text: String) {
    let mut t = TRAY.lock().unwrap();
    t.news.push((title, text));
    if let Some(w) = t.window {
        w.post(MSG_CHANGED);
    }
}

fn copy_to(to: &mut [u16], s: &str) {
    let n = to.len() - 1;
    for (o, c) in to[..n].iter_mut().zip(s.encode_utf16().chain(std::iter::repeat(0))) {
        *o = c;
    }
}

unsafe fn update_tray(hwnd: HWND, add: bool) {
    if net::trial() {
        return;
    }
    unsafe {
        let mut n = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP, uCallbackMessage: MSG_TRAY, hIcon: app_icon(GetSystemMetrics(SM_CXSMICON)), ..Default::default() };
        let (tip, news) = {
            let mut t = TRAY.lock().unwrap();
            (t.connected.as_ref().map_or("remote-desktop: ready".into(), |c| format!("remote-desktop: {c} is connected")), std::mem::take(&mut t.news))
        };
        copy_to(&mut n.szTip, &tip);
        if add {
            let _ = Shell_NotifyIconW(NIM_ADD, &n);
        } else {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &n);
        }
        if let Some((title, text)) = news.last() {
            n.uFlags |= NIF_INFO;
            n.dwInfoFlags = NIIF_NONE;
            copy_to(&mut n.szInfoTitle, title);
            copy_to(&mut n.szInfo, text);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &n);
        }
    }
}

pub fn browse(url: &str) {
    unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL) };
}

/// Tells something from a program without a tray icon: shows one for as long as the message.
pub fn tell_briefly(text: &str) {
    unsafe {
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("remote-desktop"), WS_POPUP, 0, 0, 0, 0, None, None, None, None).unwrap_or_default();
        let mut n = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: h, uID: 2, uFlags: NIF_ICON | NIF_TIP | NIF_INFO, hIcon: app_icon(GetSystemMetrics(SM_CXSMICON)), dwInfoFlags: NIIF_NONE, ..Default::default() };
        copy_to(&mut n.szTip, "remote-desktop");
        copy_to(&mut n.szInfoTitle, "remote-desktop");
        copy_to(&mut n.szInfo, text);
        let _ = Shell_NotifyIconW(NIM_ADD, &n);
        std::thread::sleep(Duration::from_secs(6));
        let _ = Shell_NotifyIconW(NIM_DELETE, &n);
        let _ = DestroyWindow(h);
    }
}

/// Asks which files to send to the viewer. One question at a time.
pub fn pick_files() {
    static ASKING: Mutex<()> = Mutex::new(());
    std::thread::spawn(|| {
        let Ok(_one) = ASKING.try_lock() else { return };
        let files = choose_files("Send files to the connected device");
        if !files.is_empty() {
            if let Err(e) = stream::queue_files(&files) {
                news("Nothing was sent".into(), e.to_string());
            }
        }
    });
}

pub fn choose_files(title: &str) -> Vec<String> {
    // Owned by a topmost window of our own, so that it opens in front of whatever is there.
    let owner = unsafe { CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("STATIC"), w!("remote-desktop"), WS_POPUP, 0, 0, 0, 0, None, None, None, None) }.unwrap_or_default();
    let files = ask_files(owner, title);
    let _ = unsafe { DestroyWindow(owner) };
    files
}

fn ask_files(owner: HWND, title: &str) -> Vec<String> {
    let title = HSTRING::from(title);
    let mut buf = vec![0u16; 64 << 10];
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_ALLOWMULTISELECT | OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut o) }.as_bool() {
        return vec![];
    }
    // One full path, or a folder followed by names.
    let parts: Vec<String> = buf.split(|&c| c == 0).take_while(|p| !p.is_empty()).map(String::from_utf16_lossy).collect();
    match &parts[..] {
        [one] => vec![one.clone()],
        [dir, names @ ..] => names.iter().map(|n| format!("{}\\{n}", dir.trim_end_matches('\\'))).collect(),
        [] => vec![],
    }
}

unsafe fn menu(hwnd: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let who = TRAY.lock().unwrap().connected.clone();
        // Those of the account are removed on the page, for all its devices.
        let mut peers = net::guests();
        peers.retain(|p| !crate::account::is_member(&p.id));
        let item = |m: HMENU, id: usize, text: &str, on: bool| {
            let _ = AppendMenuW(m, if on { MF_STRING } else { MF_STRING | MF_GRAYED }, id, &HSTRING::from(text.replace('&', "&&")));
        };
        let line = || {
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        };
        item(m, 0, &who.as_ref().map_or("Ready to connect".into(), |w| format!("{w} is connected")), false);
        line();
        item(m, 1, "Send files to the connected device...", who.is_some());
        item(m, 2, "Disconnect", who.is_some());
        if let Ok(sub) = CreatePopupMenu() {
            for (i, p) in peers.iter().enumerate() {
                item(sub, 100 + i, &p.name, true);
            }
            let _ = AppendMenuW(m, if peers.is_empty() { MF_POPUP | MF_GRAYED } else { MF_POPUP }, sub.0 as usize, w!("Remove a paired device"));
        }
        line();
        item(m, 3, "My devices", true);
        item(m, 4, "Quit", true);
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Without this the menu stays open when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None).0 as usize;
        let _ = DestroyMenu(m);
        match chosen {
            1 => pick_files(),
            2 => {
                if let Some(s) = stream::current() {
                    s.dismiss();
                }
            }
            3 => {
                browse(agent::SITE);
            }
            4 => {
                let _ = DestroyWindow(hwnd);
            }
            n if n >= 100 && n - 100 < peers.len() => {
                let p = &peers[n - 100];
                let ask = format!("Remove {}?\n\nIt will need a new PIN to connect again.", p.name);
                if MessageBoxW(Some(hwnd), &HSTRING::from(ask), w!("remote-desktop"), MB_OKCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND) == IDOK {
                    if let Err(e) = net::forget_peer(&p.id, true) {
                        news("Could not remove it".into(), e.to_string());
                    }
                    if let Some(s) = stream::current().filter(|s| s.id == p.id) {
                        s.end();
                    }
                }
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    static RESTARTED: Mutex<u32> = Mutex::new(0);
    unsafe {
        match m {
            WM_CREATE => {
                *RESTARTED.lock().unwrap() = RegisterWindowMessageW(w!("TaskbarCreated"));
                update_tray(hwnd, true);
            }
            MSG_CHANGED => update_tray(hwnd, false),
            MSG_TRAY if matches!(lp.0 as u32, WM_LBUTTONUP | WM_RBUTTONUP) => menu(hwnd),
            WM_DESTROY => {
                let n = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
                let _ = Shell_NotifyIconW(NIM_DELETE, &n);
                PostQuitMessage(0);
            }
            // Explorer restarted and lost its icons.
            m if m >= 0xC000 && m == *RESTARTED.lock().unwrap() => update_tray(hwnd, true),
            _ => return DefWindowProcW(hwnd, m, wp, lp),
        }
        LRESULT(0)
    }
}

/// Runs the tray icon until Quit is chosen or `quit` is called.
pub fn run_tray() {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("remote-desktop-tray");
        RegisterClassExW(&WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(tray_proc), hInstance: module.into(), lpszClassName: class, ..Default::default() });
        // A normal hidden window, since message-only ones miss the taskbar's restart message.
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("remote-desktop"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(module.into()), None).unwrap_or_default();
        {
            let mut t = TRAY.lock().unwrap();
            t.window = Some(Handle(h.0 as isize));
        }
        Handle(h.0 as isize).post(MSG_CHANGED);
        pump();
    }
}

pub fn quit() {
    if let Some(w) = TRAY.lock().unwrap().window {
        w.post(WM_CLOSE);
    }
}
