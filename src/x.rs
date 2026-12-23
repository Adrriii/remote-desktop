//! What the viewer and the host share on X11: the connection, memory shared with the display server,
//! and the clipboard.
use crate::codec::Rect;
use anyhow::{Context, Result, ensure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{self, SelectionEventMask};
use x11rb::protocol::xproto::*;
use x11rb::protocol::{Event, shm};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

pub type Conn = Arc<RustConnection>;

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        CLIPBOARD, TARGETS, INCR, UTF8_STRING, TIMESTAMP,
        TEXT_UTF8: b"text/plain;charset=utf-8",
        TEXT_PLAIN: b"text/plain",
        PASSWORD: b"x-kde-passwordManagerHint",
        RD_CLIP, RD_DROP,
        WM_PROTOCOLS, WM_DELETE_WINDOW, WM_CHANGE_STATE,
        _NET_WM_PING, _NET_WM_PID, _NET_WM_NAME, _NET_WM_ICON,
        _NET_WM_STATE, _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_MAXIMIZED_VERT, _NET_WM_STATE_MAXIMIZED_HORZ, _NET_WM_STATE_ABOVE,
        _NET_WM_MOVERESIZE, _NET_ACTIVE_WINDOW, _NET_CLIENT_LIST, _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_DIALOG,
        _MOTIF_WM_HINTS, EDID,
        XdndAware, XdndEnter, XdndPosition, XdndStatus, XdndLeave, XdndDrop, XdndFinished, XdndSelection, XdndTypeList, XdndActionCopy,
        FILES: b"text/uri-list",
    }
}

pub fn connect() -> Result<(Conn, Screen)> {
    let (c, n) = RustConnection::connect(None).context("There is no X11 display.")?;
    let screen = c.setup().roots.get(n).context("no screen")?.clone();
    Ok((Arc::new(c), screen))
}

/// Whether programs here run on X11 itself, not on the stand-in that Wayland desktops have for old
/// programs.
pub fn is_session() -> bool {
    let native = || -> Result<bool> {
        let (c, s) = connect()?;
        if c.query_extension(b"XWAYLAND")?.reply()?.present {
            return Ok(false);
        }
        // Older stand-ins only show it by the names of their monitors.
        let m = x11rb::protocol::randr::get_monitors(&*c, s.root, true)?.reply()?;
        let name = m.monitors.first().and_then(|m| c.get_atom_name(m.name).ok()?.reply().ok()).map(|r| r.name).unwrap_or_default();
        Ok(!name.starts_with(b"XWAYLAND"))
    };
    std::env::var_os("DISPLAY").is_some() && native().unwrap_or(false)
}

/// Waits until the display server or one of `others` has news. Says which.
pub fn wait(c: &RustConnection, others: &[BorrowedFd], time: Duration) -> Result<Vec<bool>> {
    let x = c.stream().as_fd();
    let mut fds: Vec<PollFd> = std::iter::once(x).chain(others.iter().copied()).map(|f| PollFd::from_borrowed_fd(f, PollFlags::IN)).collect();
    match poll(&mut fds, Some(&Timespec { tv_sec: time.as_secs() as i64, tv_nsec: time.subsec_nanos() as i64 })) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(fds.iter().map(|f| !f.revents().is_empty()).collect()),
        Err(e) => Err(e.into()),
    }
}

/// Pixels that this program and the display server both see.
pub struct Shared {
    conn: Conn,
    pub id: shm::Seg,
    map: *mut u32,
    len: usize,
}

unsafe impl Send for Shared {}

impl Shared {
    pub fn new(conn: &Conn, len: usize) -> Result<Self> {
        let v = shm::query_version(&**conn)?.reply()?;
        ensure!((v.major_version, v.minor_version) >= (1, 2), "shared memory is too old here");
        let fd = rustix::fs::memfd_create("remote-desktop", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, len as u64 * 4)?;
        let map = unsafe { mmap(std::ptr::null_mut(), len * 4, ProtFlags::READ | ProtFlags::WRITE, MapFlags::SHARED, &fd, 0)? };
        let id = conn.generate_id()?;
        let s = Shared { conn: conn.clone(), id, map: map.cast(), len };
        shm::attach_fd(&**conn, id, fd, false)?.check()?;
        Ok(s)
    }
    pub fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.map, self.len) }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = shm::detach(&*self.conn, self.id);
        let _ = unsafe { munmap(self.map.cast(), self.len * 4) };
    }
}

/// Draws pixels without shared memory, in pieces that every display server takes.
pub fn put(c: &RustConnection, to: Drawable, gc: Gcontext, depth: u8, (w, h): (usize, usize), px: &[u32]) -> Result<()> {
    if w == 0 || h == 0 {
        return Ok(());
    }
    let rows = (200_000 / (w * 4)).max(1);
    for (i, part) in px[..w * h].chunks(rows * w).enumerate() {
        let bytes: Vec<u8> = part.iter().flat_map(|p| p.to_le_bytes()).collect();
        c.put_image(ImageFormat::Z_PIXMAP, to, gc, w as u16, (part.len() / w) as u16, 0, (i * rows) as i16, 0, depth, &bytes)?;
    }
    Ok(())
}

/// Colours the way the rest of the program has them.
pub fn is_true_color(c: &RustConnection, s: &Screen) -> bool {
    let visual = s.allowed_depths.iter().flat_map(|d| &d.visuals).find(|v| v.visual_id == s.root_visual);
    let format = c.setup().pixmap_formats.iter().any(|f| f.depth == s.root_depth && f.bits_per_pixel == 32);
    s.root_depth == 24 && format && c.setup().image_byte_order == ImageOrder::LSB_FIRST && visual.is_some_and(|v| (v.red_mask, v.blue_mask) == (0xff_0000, 0xff))
}

/// The part that both have.
pub fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let (r, d) = ((a.x + a.w).min(b.x + b.w), (a.y + a.h).min(b.y + b.h));
    (r > x && d > y).then(|| Rect { x, y, w: r - x, h: d - y })
}

// ---------------------------------------------------------------- clipboard

/// Most text that is taken over, as elsewhere in the program.
const MOST: usize = 4 << 20;
/// Longer texts go in pieces.
const PIECE: usize = 200_000;

type Told = Box<dyn Fn(String) + Send>;

/// Keeps watch over the clipboard, in a thread and with a connection of its own.
pub struct Clip {
    conn: Conn,
    win: Window,
    atoms: Atoms,
    ours: Mutex<Arc<str>>,
    told: Mutex<Option<Told>>,
}

impl Clip {
    pub fn start() -> Result<Arc<Self>> {
        let (conn, s) = connect()?;
        let atoms = Atoms::new(&*conn)?.reply()?;
        xfixes::query_version(&*conn, 5, 0)?.reply()?;
        let win = conn.generate_id()?;
        conn.create_window(COPY_DEPTH_FROM_PARENT, win, s.root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
        let news = SelectionEventMask::SET_SELECTION_OWNER;
        xfixes::select_selection_input(&*conn, win, atoms.CLIPBOARD, news)?;
        conn.flush()?;
        let c = Arc::new(Clip { conn, win, atoms, ours: Mutex::new("".into()), told: Mutex::default() });
        let me = c.clone();
        std::thread::spawn(move || {
            if let Err(e) = me.run() {
                crate::net::log(&format!("clipboard: {e:#}"));
            }
        });
        Ok(c)
    }

    /// Makes `text` what programs here paste.
    pub fn copy(&self, text: &str) -> Result<()> {
        *self.ours.lock().unwrap() = text.into();
        self.conn.set_selection_owner(self.win, self.atoms.CLIPBOARD, CURRENT_TIME)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Calls `f` with what is on the clipboard now, and with every text that is copied from now on.
    pub fn when_copied(&self, f: impl Fn(String) + Send + 'static) {
        *self.told.lock().unwrap() = Some(Box::new(f));
        let _ = self.ask(self.atoms.TARGETS).and_then(|_| Ok(self.conn.flush()?));
    }

    fn ask(&self, kind: Atom) -> Result<()> {
        self.conn.convert_selection(self.win, self.atoms.CLIPBOARD, kind, self.atoms.RD_CLIP, CURRENT_TIME)?;
        Ok(())
    }

    /// Takes what a program has put in our hands.
    fn take(&self) -> Result<(Atom, u8, Vec<u8>)> {
        let r = self.conn.get_property(true, self.win, self.atoms.RD_CLIP, AtomEnum::ANY, 0, (MOST / 4) as u32)?.reply()?;
        Ok((r.type_, r.format, r.value))
    }

    fn tell(&self, text: &[u8]) {
        let t = String::from_utf8_lossy(text).into_owned();
        if let Some(f) = self.told.lock().unwrap().as_ref().filter(|_| !t.is_empty()) {
            f(t);
        }
    }

    fn run(&self) -> Result<()> {
        let a = &self.atoms;
        // A long text coming in, and long texts going out: what is left of each.
        let mut coming: Option<Vec<u8>> = None;
        let mut going: HashMap<(Window, Atom), (Arc<str>, usize, Atom)> = HashMap::new();
        loop {
            match self.conn.wait_for_event()? {
                Event::XfixesSelectionNotify(e) if e.owner != self.win && e.owner != NONE => {
                    coming = None;
                    self.ask(a.TARGETS)?;
                }
                Event::SelectionNotify(e) if e.property != NONE && e.target == a.TARGETS => {
                    let (_, format, v) = self.take()?;
                    let kinds: Vec<Atom> = if format == 32 { v.chunks_exact(4).map(|b| u32::from_ne_bytes(b.try_into().unwrap())).collect() } else { vec![] };
                    // Password managers mark what should not leave the machine.
                    if !kinds.contains(&a.PASSWORD) {
                        if let Some(k) = [a.UTF8_STRING, a.TEXT_UTF8, a.TEXT_PLAIN].into_iter().find(|k| kinds.contains(k)) {
                            self.ask(k)?;
                        }
                    }
                }
                Event::SelectionNotify(e) if e.property != NONE => {
                    let (kind, _, v) = self.take()?;
                    if kind == a.INCR { coming = Some(vec![]) } else { self.tell(&v) }
                }
                Event::PropertyNotify(e) if e.window == self.win && e.atom == a.RD_CLIP && e.state == Property::NEW_VALUE => {
                    if let Some(all) = &mut coming {
                        let (_, _, v) = self.take()?;
                        all.extend_from_slice(&v);
                        if v.is_empty() || all.len() > MOST {
                            let all = coming.take().unwrap_or_default();
                            if all.len() <= MOST {
                                self.tell(&all);
                            }
                        }
                    }
                }
                Event::PropertyNotify(e) if e.state == Property::DELETE => {
                    if let Some((text, at, kind)) = going.get_mut(&(e.window, e.atom)) {
                        let end = (*at + PIECE).min(text.len());
                        // An empty piece says that it is over.
                        self.conn.change_property8(PropMode::REPLACE, e.window, e.atom, *kind, &text.as_bytes()[*at..end])?;
                        let over = *at == text.len();
                        *at = end;
                        if over {
                            going.remove(&(e.window, e.atom));
                        }
                    }
                }
                Event::SelectionRequest(e) => {
                    let text = self.ours.lock().unwrap().clone();
                    // Very old programs leave the place to us.
                    let to = if e.property == NONE { e.target } else { e.property };
                    let known = [a.UTF8_STRING, a.TEXT_UTF8, a.TEXT_PLAIN];
                    let mut done = true;
                    if e.target == a.TARGETS {
                        self.conn.change_property32(PropMode::REPLACE, e.requestor, to, AtomEnum::ATOM, &[a.TARGETS, known[0], known[1], known[2]])?;
                    } else if !known.contains(&e.target) {
                        done = false;
                    } else if text.len() > PIECE {
                        self.conn.change_window_attributes(e.requestor, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
                        self.conn.change_property32(PropMode::REPLACE, e.requestor, to, a.INCR, &[text.len() as u32])?;
                        going.insert((e.requestor, to), (text, 0, e.target));
                    } else {
                        self.conn.change_property8(PropMode::REPLACE, e.requestor, to, e.target, text.as_bytes())?;
                    }
                    let answer = SelectionNotifyEvent { response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: e.time, requestor: e.requestor, selection: e.selection, target: e.target, property: if done { to } else { NONE } };
                    self.conn.send_event(false, e.requestor, EventMask::NO_EVENT, answer)?;
                }
                _ => {}
            }
            self.conn.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        let o = overlap(r(0, 0, 10, 10), r(5, 8, 20, 20)).unwrap();
        assert_eq!((o.x, o.y, o.w, o.h), (5, 8, 5, 2));
        assert!(overlap(r(0, 0, 5, 5), r(5, 0, 5, 5)).is_none());
    }
}
