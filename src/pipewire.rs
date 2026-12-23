//! Screen capture on Linux: reads the streams that the desktop hands out through its portal.
//! libpipewire is loaded when it is needed, so that opening other computers works without it.
use crate::codec::{Frame, TILE};
use crate::stream::{Got, Pointer, Shape, Shot, Source};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

type P = *mut c_void;

unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> P;
    fn dlsym(lib: P, name: *const c_char) -> P;
}

macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[allow(non_snake_case)]
        struct Api { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),* }
        impl Api {
            unsafe fn load(lib: P) -> Option<Self> {
                unsafe {
                    Some(Api { $($name: {
                        let f = dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                        if f.is_null() { return None }
                        std::mem::transmute::<P, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(f)
                    }),* })
                }
            }
        }
    };
}

library! {
    pw_init: fn(P, P);
    pw_thread_loop_new: fn(*const c_char, P) -> P;
    pw_thread_loop_get_loop: fn(P) -> P;
    pw_thread_loop_start: fn(P) -> c_int;
    pw_thread_loop_stop: fn(P);
    pw_thread_loop_lock: fn(P);
    pw_thread_loop_unlock: fn(P);
    pw_thread_loop_destroy: fn(P);
    pw_context_new: fn(P, P, usize) -> P;
    pw_context_destroy: fn(P);
    pw_context_connect_fd: fn(P, c_int, P, usize) -> P;
    pw_properties_new_string: fn(*const c_char) -> P;
    pw_stream_new: fn(P, *const c_char, P) -> P;
    pw_stream_destroy: fn(P);
    pw_stream_add_listener: fn(P, P, P, P);
    pw_stream_connect: fn(P, c_int, u32, u32, *mut *const Pod, u32) -> c_int;
    pw_stream_set_active: fn(P, bool) -> c_int;
    pw_stream_update_params: fn(P, *mut *const Pod, u32) -> c_int;
    pw_stream_dequeue_buffer: fn(P) -> *mut PwBuffer;
    pw_stream_queue_buffer: fn(P, *mut PwBuffer) -> c_int;
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = dlopen(c"libpipewire-0.3.so.0".as_ptr(), 2);
        let api = if lib.is_null() { None } else { Api::load(lib) }?;
        (api.pw_init)(std::ptr::null_mut(), std::ptr::null_mut());
        Some(api)
    })
    .as_ref()
    .context("This computer has no PipeWire, which showing its screen needs.")
}

// ---------------------------------------------------------------- C layouts

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct SpaMeta {
    kind: u32,
    size: u32,
    data: *mut u8,
}

#[repr(C)]
struct SpaData {
    kind: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut u8,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct Events {
    version: u32,
    destroy: Option<unsafe extern "C" fn(P)>,
    state_changed: Option<unsafe extern "C" fn(P, c_int, c_int, *const c_char)>,
    control_info: P,
    io_changed: P,
    param_changed: Option<unsafe extern "C" fn(P, u32, *const Pod)>,
    add_buffer: P,
    remove_buffer: Option<unsafe extern "C" fn(P, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(P)>,
    drained: P,
    command: P,
    trigger_done: P,
}

static EVENTS: Shared = Shared(Events {
    version: 2,
    destroy: None,
    state_changed: Some(on_state),
    control_info: std::ptr::null_mut(),
    io_changed: std::ptr::null_mut(),
    param_changed: Some(on_param),
    add_buffer: std::ptr::null_mut(),
    remove_buffer: Some(on_remove),
    process: Some(on_process),
    drained: std::ptr::null_mut(),
    command: std::ptr::null_mut(),
    trigger_done: std::ptr::null_mut(),
});
struct Shared(Events);
unsafe impl Sync for Shared {}

// ---------------------------------------------------------------- parameters ("pods")

#[repr(C)]
struct Pod {
    size: u32,
    kind: u32,
}

const ID: u32 = 3;
const INT: u32 = 4;
const RECTANGLE: u32 = 10;
const FRACTION: u32 = 11;
const OBJECT: u32 = 15;
const CHOICE: u32 = 19;
const RANGE: u32 = 1;
const ENUM: u32 = 3;
const FLAGS: u32 = 4;

/// A parameter object under construction, in 8-byte steps as its format asks.
struct Object(Vec<u8>);

impl Object {
    fn new(kind: u32, id: u32) -> Self {
        Object([0, OBJECT, kind, id].iter().flat_map(|v| v.to_le_bytes()).collect())
    }
    fn property(mut self, key: u32, value: &[u8]) -> Self {
        self.0.extend([key, 0].iter().flat_map(|v| v.to_le_bytes()));
        self.0.extend_from_slice(value);
        self.0.resize(self.0.len().div_ceil(8) * 8, 0);
        self
    }
    /// In aligned memory, with its size filled in.
    fn done(mut self) -> Vec<u64> {
        let n = self.0.len() as u32 - 8;
        self.0[..4].copy_from_slice(&n.to_le_bytes());
        self.0.chunks_exact(8).map(|c| u64::from_ne_bytes(c.try_into().unwrap())).collect()
    }
}

fn value(kind: u32, v: &[u32]) -> Vec<u8> {
    [v.len() as u32 * 4, kind].iter().chain(v).flat_map(|v| v.to_le_bytes()).collect()
}

/// The first of `values` is the preferred one.
fn choice(how: u32, kind: u32, values: &[&[u32]]) -> Vec<u8> {
    let each = values[0].len() as u32 * 4;
    let head = [16 + each * values.len() as u32, CHOICE, how, 0, each, kind];
    head.iter().chain(values.iter().copied().flatten()).flat_map(|v| v.to_le_bytes()).collect()
}

const BGRX: u32 = 8;
const RGBX: u32 = 7;
const RGBA: u32 = 11;
const BGRA: u32 = 12;

fn wanted_format() -> Vec<u64> {
    Object::new(0x40003, 3)
        .property(1, &value(ID, &[2])) // video
        .property(2, &value(ID, &[1])) // raw
        .property(0x20001, &choice(ENUM, ID, &[&[BGRX], &[BGRX], &[BGRA], &[RGBX], &[RGBA]]))
        .property(0x20003, &choice(RANGE, RECTANGLE, &[&[1920, 1080], &[1, 1], &[16384, 16384]]))
        .property(0x20004, &choice(RANGE, FRACTION, &[&[0, 1], &[0, 1], &[1000, 1]]))
        .done()
}

/// Largest pointer image taken; the size PipeWire reserves for it with each picture.
const POINTER_SIDE: u32 = 1024; // GNOME always sends room for 384
fn cursor_size(side: u32) -> u32 {
    28 + 20 + side * side * 4
}

fn wanted_buffers() -> [Vec<u64>; 2] {
    let memory = 1 << 1 | 1 << 2; // plain or shared, never on the graphics card
    let sizes = [cursor_size(64), cursor_size(1), cursor_size(POINTER_SIDE)];
    [
        Object::new(0x40004, 5).property(6, &choice(FLAGS, INT, &[&[memory]])).done(),
        Object::new(0x40005, 6).property(1, &value(ID, &[5])).property(2, &choice(RANGE, INT, &[&[sizes[0]], &[sizes[1]], &[sizes[2]]])).done(),
    ]
}

/// Pixel format, width and height out of an agreed format.
fn read_format(pod: &[u32]) -> Option<(u32, usize, usize)> {
    let end = 2 + *pod.first()? as usize / 4;
    let (mut at, mut format, mut size) = (4, None, None);
    while at + 4 <= end.min(pod.len()) {
        let (key, n, kind) = (pod[at], pod[at + 2] as usize / 4, pod[at + 3]);
        let mut v = pod.get(at + 4..at + 4 + n)?;
        let mut kind = kind;
        if kind == CHOICE {
            kind = *v.get(3)?;
            v = &v[4..];
        }
        match (key, kind) {
            (0x20001, ID) => format = v.first().copied(),
            (0x20003, RECTANGLE) => size = Some((*v.first()? as usize, *v.get(1)? as usize)),
            _ => {}
        }
        at += 4 + n.div_ceil(2) * 2;
    }
    let (w, h) = size?;
    Some((format?, w, h))
}

// ---------------------------------------------------------------- one stream

/// Only touched while the loop's lock is held; its own callbacks run with it held.
struct Inside {
    stream: P,
    format: u32,
    size: (usize, usize),
    /// The newest picture, kept from the desktop until it was read.
    latest: *mut PwBuffer,
    pointer: Pointer,
    shape_new: bool,
    lost: Option<String>,
    /// Counts what arrived; the waiting side has its own copy.
    news: Arc<(Mutex<u64>, Condvar)>,
}

impl Inside {
    fn tell(&self) {
        *self.news.0.lock().unwrap() += 1;
        self.news.1.notify_all();
    }
}

unsafe extern "C" fn on_state(data: P, _: c_int, now: c_int, error: *const c_char) {
    unsafe {
        let i = &mut *data.cast::<Inside>();
        if now < 0 || now == 0 {
            let why = if error.is_null() { "the desktop ended it".into() } else { CStr::from_ptr(error).to_string_lossy().into_owned() };
            i.lost = Some(why);
            i.tell();
        }
    }
}

unsafe extern "C" fn on_param(data: P, id: u32, pod: *const Pod) {
    if id != 4 || pod.is_null() {
        return;
    }
    unsafe {
        let i = &mut *data.cast::<Inside>();
        let all = std::slice::from_raw_parts(pod.cast::<u32>(), 2 + (*pod).size as usize / 4);
        let Some((format, w, h)) = read_format(all) else { return };
        (i.format, i.size) = (format, (w, h));
        let params = wanted_buffers();
        let mut list: Vec<*const Pod> = params.iter().map(|p| p.as_ptr().cast()).collect();
        if let Ok(a) = api() {
            (a.pw_stream_update_params)(i.stream, list.as_mut_ptr(), list.len() as u32);
        }
        i.tell();
    }
}

unsafe extern "C" fn on_remove(data: P, b: *mut PwBuffer) {
    unsafe {
        let i = &mut *data.cast::<Inside>();
        if i.latest == b {
            i.latest = std::ptr::null_mut();
        }
    }
}

unsafe extern "C" fn on_process(data: P) {
    unsafe {
        let i = &mut *data.cast::<Inside>();
        let Ok(a) = api() else { return };
        loop {
            let b = (a.pw_stream_dequeue_buffer)(i.stream);
            if b.is_null() {
                break;
            }
            let s = &*(*b).buffer;
            for m in (0..s.n_metas as usize).map(|n| &*s.metas.add(n)).filter(|m| m.kind == 5 && m.size >= 28 && !m.data.is_null()) {
                read_pointer(std::slice::from_raw_parts(m.data, m.size as usize), i);
            }
            let has_picture = s.n_datas > 0 && {
                let d = &*s.datas;
                !d.data.is_null() && !d.chunk.is_null() && (*d.chunk).size > 0 && (*d.chunk).flags & 1 == 0
            };
            let done = if has_picture { std::mem::replace(&mut i.latest, b) } else { b };
            if !done.is_null() {
                (a.pw_stream_queue_buffer)(i.stream, done);
            }
        }
        i.tell();
    }
}

/// The pointer travels beside the picture: whether it is on this screen, where, and sometimes its image.
fn read_pointer(m: &[u8], i: &mut Inside) {
    let n = |at: usize| m.get(at..at + 4).map_or(0, |b| i32::from_le_bytes(b.try_into().unwrap()));
    // Without an id the desktop says nothing about it, or that it is elsewhere.
    i.pointer.visible = n(0) != 0;
    if !i.pointer.visible {
        return;
    }
    let (hot_x, hot_y, bitmap) = (n(16), n(20), n(24) as usize);
    if bitmap >= 28 && bitmap + 20 <= m.len() {
        let (format, w, h, stride, start) = (n(bitmap) as u32, n(bitmap + 4) as usize, n(bitmap + 8) as usize, n(bitmap + 12) as usize, bitmap + n(bitmap + 16) as usize);
        if (1..=POINTER_SIDE as usize).contains(&w) && (1..=POINTER_SIDE as usize).contains(&h) && stride >= w * 4 && start + stride * (h - 1) + w * 4 <= m.len() {
            let px = (0..h)
                .flat_map(|y| m[start + y * stride..][..w * 4].chunks_exact(4))
                .map(|c| straight(if matches!(format, RGBX | RGBA) { [c[2], c[1], c[0], c[3]] } else { [c[0], c[1], c[2], c[3]] }))
                .collect();
            let s = Shape { w, h, hot_x, hot_y, px };
            if s != i.pointer.shape {
                (i.pointer.shape, i.shape_new) = (s, true);
            }
        }
    }
    // Viewers place the image, not its hot spot.
    (i.pointer.x, i.pointer.y) = (n(8) - i.pointer.shape.hot_x, n(12) - i.pointer.shape.hot_y);
}

/// Desktops multiply colours with their opacity; viewers expect them apart.
fn straight([b, g, r, a]: [u8; 4]) -> u32 {
    let c = |v: u8| if a == 0 { 0 } else { ((v as u32 * 255 + a as u32 / 2) / a as u32).min(255) };
    (a as u32) << 24 | c(r) << 16 | c(g) << 8 | c(b)
}

/// A screen that the desktop shares with us, for as long as the session lasts.
pub struct Stream {
    lp: P,
    context: P,
    inside: Box<Inside>,
    _hook: Box<[u64; 6]>,
    news: Arc<(Mutex<u64>, Condvar)>,
}
unsafe impl Send for Stream {}

impl Stream {
    /// `fd` is the connection the portal opened, `node` the screen on it.
    pub fn open(fd: OwnedFd, node: u32) -> Result<Self> {
        let a = api()?;
        let news: Arc<(Mutex<u64>, Condvar)> = Arc::default();
        unsafe {
            let null = std::ptr::null_mut;
            let lp = (a.pw_thread_loop_new)(c"remote-desktop".as_ptr(), null());
            ensure!(!lp.is_null(), "PipeWire did not start");
            let context = (a.pw_context_new)((a.pw_thread_loop_get_loop)(lp), null(), 0);
            let inside = Box::new(Inside { stream: null(), format: 0, size: (0, 0), latest: std::ptr::null_mut(), pointer: Pointer::default(), shape_new: false, lost: None, news: news.clone() });
            // From here on dropping it cleans up.
            let mut s = Stream { lp, context, inside, _hook: Box::new([0; 6]), news };
            ensure!(!context.is_null(), "PipeWire did not start");
            let core = (a.pw_context_connect_fd)(context, fd.into_raw_fd(), null(), 0);
            ensure!(!core.is_null(), "PipeWire refused the connection");
            let p = (a.pw_properties_new_string)(c"media.type=Video media.category=Capture media.role=Screen".as_ptr());
            s.inside.stream = (a.pw_stream_new)(core, c"remote-desktop".as_ptr(), p);
            ensure!(!s.inside.stream.is_null(), "PipeWire refused the stream");
            let data: P = (&raw mut *s.inside).cast();
            (a.pw_stream_add_listener)(s.inside.stream, s._hook.as_mut_ptr().cast(), (&raw const EVENTS.0).cast_mut().cast(), data);
            let f = wanted_format();
            let mut list = [f.as_ptr().cast::<Pod>()];
            // Connect by itself, and have the pictures mapped.
            let r = (a.pw_stream_connect)(s.inside.stream, 0, node, 1 | 4, list.as_mut_ptr(), 1);
            ensure!(r >= 0, "PipeWire refused the screen ({r})");
            ensure!((a.pw_thread_loop_start)(lp) == 0, "PipeWire did not start");
            Ok(s)
        }
    }

    fn locked<T>(&mut self, f: impl FnOnce(&Api, &mut Inside) -> T) -> Result<T> {
        let a = api()?;
        unsafe {
            (a.pw_thread_loop_lock)(self.lp);
            let r = f(a, &mut self.inside);
            (a.pw_thread_loop_unlock)(self.lp);
            Ok(r)
        }
    }

    /// Width and height in pixels, once the desktop has said.
    pub fn size(&mut self) -> Result<(usize, usize)> {
        let (size, lost) = self.locked(|_, i| (i.size, i.lost.clone()))?;
        if let Some(e) = lost {
            bail!("The desktop stopped sharing its screen: {e}");
        }
        Ok(size)
    }

    pub fn wait_for_size(&mut self, most: Duration) -> Result<(usize, usize)> {
        let end = Instant::now() + most;
        loop {
            let s = self.size()?;
            if s.0 > 0 {
                return Ok(s);
            }
            ensure!(Instant::now() < end, "The desktop does not send its picture.");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A screen nobody looks at costs nothing.
    pub fn set_active(&mut self, on: bool) -> Result<()> {
        self.locked(|a, i| unsafe {
            (a.pw_stream_set_active)(i.stream, on);
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let Ok(a) = api() else { return };
        unsafe {
            (a.pw_thread_loop_stop)(self.lp);
            if !self.inside.stream.is_null() {
                (a.pw_stream_destroy)(self.inside.stream);
            }
            if !self.context.is_null() {
                (a.pw_context_destroy)(self.context);
            }
            (a.pw_thread_loop_destroy)(self.lp);
        }
    }
}

// ---------------------------------------------------------------- the picture

/// Looks at a stream for as long as somebody watches that screen.
pub struct Watch {
    stream: Arc<Mutex<Stream>>,
    news: Arc<(Mutex<u64>, Condvar)>,
    seen: u64,
    shot: Shot,
}

impl Watch {
    pub fn new(stream: Arc<Mutex<Stream>>) -> Result<Self> {
        let mut s = stream.lock().unwrap();
        s.set_active(true)?;
        let (w, h) = s.wait_for_size(Duration::from_secs(3))?;
        let mut shot = Shot::new(w, h);
        shot.shape_changed = true;
        shot.pointer.shape = s.locked(|_, i| i.pointer.shape.clone())?;
        let news = s.news.clone();
        drop(s);
        Ok(Watch { stream, news, seen: 0, shot })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.stream.lock().unwrap().set_active(false);
    }
}

impl Source for Watch {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        {
            let g = self.news.0.lock().unwrap();
            let (g, _) = self.news.1.wait_timeout_while(g, Duration::from_millis(wait_ms as u64), |n| *n == self.seen).unwrap();
            if *g == self.seen {
                return Ok(Got::Nothing);
            }
            self.seen = *g;
        }
        let shot = &mut self.shot;
        self.stream.lock().unwrap().locked(|a, i| {
            if i.lost.is_some() || i.size != (shot.cur.w, shot.cur.h) {
                return Got::Lost;
            }
            if std::mem::take(&mut i.shape_new) {
                shot.pointer.shape = i.pointer.shape.clone();
                shot.shape_changed = true;
            }
            (shot.pointer.visible, shot.pointer.x, shot.pointer.y) = (i.pointer.visible, i.pointer.x, i.pointer.y);
            let b = std::mem::replace(&mut i.latest, std::ptr::null_mut());
            if !b.is_null() {
                unsafe {
                    read_picture(&*(*(*b).buffer).datas, i.format, shot);
                    (a.pw_stream_queue_buffer)(i.stream, b);
                }
            }
            Got::Update
        })
    }
}

/// Copies what differs from the last picture and marks its tiles.
unsafe fn read_picture(d: &SpaData, format: u32, shot: &mut Shot) {
    let c = unsafe { &*d.chunk };
    let (w, h, cols) = (shot.cur.w, shot.cur.h, shot.cur.cols());
    let (stride, start) = (c.stride.max(0) as usize, c.offset as usize);
    if stride < w * 4 || start + stride * (h - 1) + w * 4 > d.maxsize as usize {
        return;
    }
    let all = unsafe { std::slice::from_raw_parts(d.data, d.maxsize as usize) };
    let swap = matches!(format, RGBX | RGBA);
    let Frame { px, .. } = &mut shot.cur;
    px.par_chunks_mut(w * TILE).zip(shot.changed.par_chunks_mut(cols)).enumerate().for_each(|(row, (px, changed))| {
        for (y, to) in px.chunks_mut(w).enumerate() {
            let from = &all[start + (row * TILE + y) * stride..][..w * 4];
            for ((to, from), changed) in to.chunks_mut(TILE).zip(from.chunks(TILE * 4)).zip(changed.iter_mut()) {
                let mut diff = 0;
                for (d, s) in to.iter_mut().zip(from.chunks_exact(4)) {
                    let s = u32::from_le_bytes(s.try_into().unwrap()) & 0xff_ffff;
                    let s = if swap { s.swap_bytes() >> 8 } else { s };
                    diff |= *d ^ s;
                    *d = s;
                }
                *changed |= diff != 0;
            }
        }
    });
    shot.ready = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_read_back() {
        let words = |v: Vec<u64>| -> Vec<u32> { v.iter().flat_map(|v| [*v as u32, (*v >> 32) as u32]).collect() };
        assert_eq!(read_format(&words(wanted_format())), Some((BGRX, 1920, 1080)));
        let plain = Object::new(0x40003, 4).property(1, &value(ID, &[2])).property(0x20001, &value(ID, &[RGBA])).property(0x20003, &value(RECTANGLE, &[2560, 1440])).done();
        assert_eq!(read_format(&words(plain)), Some((RGBA, 2560, 1440)));
        assert_eq!(read_format(&[]), None);
        // The outer sizes are the ones that the library checks.
        let b = words(wanted_buffers()[1].clone());
        assert_eq!((b[0] as usize + 8, b[1], b[2], b[3]), (b.len() * 4, OBJECT, 0x40005, 6));
    }

    #[test]
    fn pointer_colours_are_separated() {
        assert_eq!(straight([0, 0, 0, 0]), 0);
        assert_eq!(straight([64, 128, 0, 128]), 0x8000_ff80);
        assert_eq!(straight([1, 2, 3, 255]), 0xff03_0201);
    }
}