//! Screens as the graphics driver shows them. This works on every desktop, on sign-in screens and lock
//! screens alike, as nothing has to be asked of the desktop. Only the system itself may do it, so it
//! runs in the service.
use crate::codec::TILE;
use crate::stream::{Got, Screen, Shape, Shot, Source};
use anyhow::{Context, Result, bail, ensure};
use drm::Device as _;
use drm::buffer::{DrmFourcc, DrmModifier, Handle as Buffer};
use drm::control::{Device as _, connector, crtc, framebuffer, plane};
use rayon::prelude::*;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub struct Card(File, String);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl drm::control::Device for Card {}

fn cards() -> Vec<Card> {
    let mut all: Vec<Card> = Vec::new();
    for e in std::fs::read_dir("/dev/dri").into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") {
            continue;
        }
        let Ok(f) = File::options().read(true).write(true).open(e.path()) else { continue };
        let c = Card(f, name);
        // Whoever opens it first while no desktop runs would be in charge of it, and keep the desktop out.
        let _ = c.release_master_lock();
        let _ = c.set_client_capability(drm::ClientCapability::UniversalPlanes, true);
        let _ = c.set_client_capability(drm::ClientCapability::Atomic, true);
        // Without this the cards of virtual machines keep quiet about their pointer.
        let _ = c.set_client_capability(drm::ClientCapability::CursorPlaneHotspot, true);
        all.push(c);
    }
    all.sort_by(|a, b| a.1.cmp(&b.1));
    all
}

/// A property of something, by its name.
fn property<T: drm::control::ResourceHandle>(c: &Card, of: T, name: &str) -> Option<u64> {
    let all = c.get_properties(of).ok()?;
    all.iter().find(|(p, _)| c.get_property(**p).is_ok_and(|i| i.name().to_bytes() == name.as_bytes())).map(|(_, v)| *v)
}

fn connected(c: &Card) -> Vec<(connector::Info, crtc::Handle, crtc::Info)> {
    let Ok(r) = c.resource_handles() else { return vec![] };
    r.connectors()
        .iter()
        .filter_map(|&h| {
            let i = c.get_connector(h, false).ok().filter(|i| i.state() == connector::State::Connected)?;
            let on = c.get_encoder(i.current_encoder()?).ok()?.crtc()?;
            let info = c.get_crtc(on).ok().filter(|i| i.mode().is_some())?;
            Some((i, on, info))
        })
        .collect()
}

/// Such as "HDMI-A-1", as desktops call it too.
fn connector_name(i: &connector::Info) -> String {
    format!("{}-{}", i.interface().as_str(), i.interface_id())
}

/// Where a desktop put a screen, in units of its own, by connector.
#[derive(Clone, PartialEq, Debug)]
pub struct Place {
    pub connector: String,
    pub units: [i32; 4],
    pub is_main: bool,
}

/// The driver does not know where the screens are: only somebody in the session can tell. Until then
/// they are taken to be side by side, as desktops do on their own.
static PLACES: Mutex<Vec<Place>> = Mutex::new(Vec::new());
pub fn set_places(p: Vec<Place>) {
    *PLACES.lock().unwrap() = p;
}

/// A screen in pixels, and as the desktop measures it.
#[derive(Clone)]
pub struct Placed {
    pub screen: Screen,
    pub units: [i32; 4],
}

pub fn placed() -> Vec<Placed> {
    let places = PLACES.lock().unwrap().clone();
    let mut found = Vec::new();
    for c in cards() {
        for (i, _, on) in connected(&c) {
            let (w, h) = on.mode().map(|m| m.size()).unwrap_or_default();
            let name = connector_name(&i);
            let edid = property(&c, i.handle(), "EDID").and_then(|b| c.get_property_blob(b).ok()).unwrap_or_default();
            let place = places.iter().find(|p| p.connector == name).cloned();
            let called = crate::xhost::product(&edid).unwrap_or_else(|| name.clone());
            found.push((Screen { id: format!("{} {name}", c.1), name: called, is_main: false, x: 0, y: 0, w: w as usize, h: h as usize }, place, on.position()));
        }
    }
    // Only if they are known of all: a guess next to a fact may overlap.
    let known = found.iter().all(|f| f.1.is_some());
    let mut x = 0;
    let units: Vec<[i32; 4]> = found
        .iter()
        .map(|(s, p, shared)| {
            let (w, h) = (s.w as i32, s.h as i32);
            // One picture for all screens has a place in it for each, as on X11.
            let u = if known { p.as_ref().unwrap().units } else if *shared != (0, 0) { [shared.0 as i32, shared.1 as i32, w, h] } else { [x, 0, w, h] };
            x = x.max(u[0] + u[2]);
            u
        })
        .collect();
    let at = crate::linux::arrange(&found.iter().zip(&units).map(|(f, u)| ((u[0], u[1]), (u[2], u[3]), (f.0.w, f.0.h))).collect::<Vec<_>>());
    let main = found.iter().position(|f| known && f.1.as_ref().unwrap().is_main).or_else(|| (0..at.len()).min_by_key(|&i| at[i]));
    found.into_iter().zip(units).zip(at).enumerate().map(|(i, (((s, ..), units), at))| Placed { screen: Screen { x: at.0, y: at.1, is_main: Some(i) == main, ..s }, units }).collect()
}

pub fn screens() -> Vec<Screen> {
    placed().into_iter().map(|p| p.screen).collect()
}

/// Where the driver shows the pointer, for as long as somebody looks.
#[derive(Default)]
pub struct Shown {
    pub now: Option<(i32, i32)>,
    /// By when it has got to where it was last put, and where that turned out to be.
    due: Option<Instant>,
    arrived: Option<(i32, i32)>,
}
pub static POINTER: Mutex<Shown> = Mutex::new(Shown { now: None, due: None, arrived: None });

impl Shown {
    fn see(&mut self, at: (i32, i32), when: Instant) {
        if self.now != Some(at) {
            if self.arrived.is_none() && self.due.is_some_and(|d| when > d) {
                self.arrived = self.now;
            }
            self.now = Some(at);
        }
    }
    /// It is being put somewhere, which takes the desktop a moment to show.
    pub fn sent(&mut self, when: Instant) {
        (self.due, self.arrived) = (Some(when + ARRIVES), None);
    }
    /// How far this computer's own mouse has moved it since. Only a distance, as cards do not say
    /// which point of the picture is the tip.
    pub fn moved_since(&self) -> (i32, i32) {
        self.arrived.zip(self.now).map_or((0, 0), |(a, n)| (n.0 - a.0, n.1 - a.1))
    }
}
pub const ARRIVES: Duration = Duration::from_millis(60);

// ---------------------------------------------------------------- one screen

pub struct Capture {
    card: Card,
    crtc: crtc::Handle,
    /// Where this screen is on the whole desktop.
    at: (i32, i32),
    size: (u16, u16),
    picture: plane::Handle,
    pointer: Option<plane::Handle>,
    reader: Reader,
    shot: Shot,
    last: Option<framebuffer::Handle>,
    last_pointer: Option<framebuffer::Handle>,
    looked: Instant,
}

/// Desktops show a new buffer for every change. One that draws into the same buffer is noticed later.
const ANYWAY: Duration = Duration::from_millis(100);

impl Capture {
    pub fn open(id: &str) -> Result<Self> {
        let at = screens().iter().find(|s| s.id == id).map(|s| (s.x, s.y)).context("this screen is gone")?;
        let (card, connector) = id.split_once(' ').context("no such screen")?;
        let card = cards().into_iter().find(|c| c.1 == card).context("this screen is gone")?;
        let (_, crtc, info) = connected(&card).into_iter().find(|(i, ..)| connector_name(i) == connector).context("this screen is gone")?;
        let size = info.mode().context("this screen is off")?.size();
        let of = |kind: u64| {
            card.plane_handles().ok()?.into_iter().find(|&p| {
                let here = card.get_plane(p).is_ok_and(|i| i.crtc() == Some(crtc) || kind == 2 && i.crtc().is_none() && card.resource_handles().is_ok_and(|r| r.filter_crtcs(i.possible_crtcs()).contains(&crtc)));
                here && property(&card, p, "type") == Some(kind)
            })
        };
        let (picture, pointer) = (of(1).context("nothing is shown there")?, of(2));
        let shot = Shot::new(size.0 as usize, size.1 as usize);
        Ok(Capture { crtc, at, size, picture, pointer, reader: Reader::default(), shot, last: None, last_pointer: None, looked: Instant::now(), card })
    }

    fn look(&mut self) -> Result<Got> {
        let info = self.card.get_crtc(self.crtc)?;
        if info.mode().map(|m| m.size()) != Some(self.size) {
            return Ok(Got::Lost);
        }
        let p = self.card.get_plane(self.picture)?;
        // Another session is just coming up.
        let Some(fb) = p.framebuffer().filter(|_| p.crtc() == Some(self.crtc)) else { return Ok(Got::Nothing) };
        let mut news = self.look_at_pointer().unwrap_or(false);
        if self.last != Some(fb) || self.looked.elapsed() > ANYWAY {
            let part = |n: &str| property(&self.card, self.picture, n).map_or(0, |v| (v >> 16) as usize);
            let at = if self.last.is_none() || info.position() != (0, 0) { (part("SRC_X"), part("SRC_Y")) } else { (0, 0) };
            let (w, h) = (self.shot.cur.w, self.shot.cur.h);
            // It may be gone again already, then there is a newer one.
            let Ok(px) = self.reader.read(&self.card, fb, at, (w, h)) else {
                ensure!(self.shot.ready || self.looked.elapsed() < Duration::from_secs(3), "The picture of this graphics card cannot be read. {}", self.reader.why);
                return Ok(Got::Nothing);
            };
            (self.last, self.looked) = (Some(fb), Instant::now());
            news |= compare(px, &mut self.shot) || !self.shot.ready;
            self.shot.ready = true;
        }
        Ok(if news { Got::Update } else { Got::Nothing })
    }

    fn look_at_pointer(&mut self) -> Result<bool> {
        let Some(plane) = self.pointer else { return Ok(false) };
        let i = self.card.get_plane(plane)?;
        let on = i.crtc() == Some(self.crtc);
        let Some(fb) = i.framebuffer().filter(|_| on) else {
            return Ok(std::mem::take(&mut self.shot.pointer.visible));
        };
        let at = |n: &str| property(&self.card, plane, n).unwrap_or(0) as i64 as i32;
        let now = (true, at("CRTC_X"), at("CRTC_Y"));
        let p = &mut self.shot.pointer;
        let mut news = (p.visible, p.x, p.y) != now;
        (p.visible, p.x, p.y) = now;
        POINTER.lock().unwrap().see((self.at.0 + now.1 + p.shape.hot_x, self.at.1 + now.2 + p.shape.hot_y), Instant::now());
        if self.last_pointer != Some(fb) {
            let i = self.card.get_planar_framebuffer(fb)?;
            let (w, h) = (i.size().0 as usize, i.size().1 as usize);
            drop_buffers(&self.card, &i.buffers());
            let px = self.reader.read_with_alpha(&self.card, fb, (w, h))?;
            let hot = |n: &str, most: usize| property(&self.card, plane, n).map_or(0, |v| v as i32).clamp(0, most as i32);
            let shape = Shape { w, h, hot_x: hot("HOTSPOT_X", w), hot_y: hot("HOTSPOT_Y", h), px: px.iter().map(|p| crate::xhost::straight(*p)).collect() };
            self.last_pointer = Some(fb);
            if shape != p.shape {
                (p.shape, self.shot.shape_changed, news) = (shape, true, true);
            }
        }
        Ok(news)
    }
}

impl Source for Capture {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        let end = Instant::now() + Duration::from_millis(wait_ms as u64);
        loop {
            match self.look()? {
                Got::Nothing if Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
                r => return Ok(r),
            }
        }
    }
}

/// Takes a new picture over and marks the tiles that differ.
fn compare(px: &[u32], shot: &mut Shot) -> bool {
    let (w, cols) = (shot.cur.w, shot.cur.cols());
    let rows = shot.cur.px.par_chunks_mut(w * TILE).zip(shot.changed.par_chunks_mut(cols));
    rows.zip(px.par_chunks(w * TILE)).map(|((to, changed), from)| {
        let mut any = false;
        for (to, from) in to.chunks_mut(w).zip(from.chunks(w)) {
            for ((to, from), changed) in to.chunks_mut(TILE).zip(from.chunks(TILE)).zip(&mut *changed) {
                let mut diff = 0;
                for (d, s) in to.iter_mut().zip(from) {
                    let s = s & 0xff_ffff;
                    diff |= *d ^ s;
                    *d = s;
                }
                *changed |= diff != 0;
                any |= diff != 0;
            }
        }
        any
    }).reduce(|| false, |a, b| a | b)
}

// ---------------------------------------------------------------- reading what is shown

fn drop_buffers(c: &Card, all: &[Option<Buffer>; 4]) {
    let mut done = Vec::new();
    for b in all.iter().flatten() {
        // The same one may hold several parts of the picture.
        if !done.contains(b) {
            let _ = c.close_buffer(*b);
            done.push(*b);
        }
    }
}

/// A shown buffer, ready to be read by others than the driver.
pub struct Plane {
    pub fd: OwnedFd,
    pub pitch: u32,
    pub offset: u32,
}
pub struct Planes {
    pub size: (u32, u32),
    pub format: DrmFourcc,
    pub modifier: Option<u64>,
    pub parts: Vec<Plane>,
}

fn export(c: &Card, fb: framebuffer::Handle) -> Result<Planes> {
    let i = c.get_planar_framebuffer(fb)?;
    let b = i.buffers();
    let parts = b.iter().enumerate().filter_map(|(n, b)| Some((n, (*b)?))).map(|(n, b)| Ok(Plane { fd: c.buffer_to_prime_fd(b, 0o2000000)?, pitch: i.pitches()[n], offset: i.offsets()[n] })).collect::<Result<Vec<_>>>();
    drop_buffers(c, &b);
    let modifier = i.modifier().map(u64::from).filter(|m| *m != u64::from(DrmModifier::Invalid));
    Ok(Planes { size: i.size(), format: i.pixel_format(), modifier, parts: parts? })
}

/// A graphics driver that crashes takes the service with it. It leaves a note then, and the service does
/// without that driver until the computer starts again, maybe with a better one.
struct Attempt;
static PROVEN: AtomicBool = AtomicBool::new(false);
impl Attempt {
    fn note() -> std::path::PathBuf {
        crate::net::data_dir().join("drawing")
    }
    fn start() -> Result<Option<Self>> {
        if PROVEN.load(Relaxed) {
            return Ok(None);
        }
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        ensure!(boot.is_empty() || std::fs::read_to_string(Self::note()).ok().as_ref() != Some(&boot), "The graphics driver crashed.");
        let _ = std::fs::write(Self::note(), boot);
        Ok(Some(Attempt))
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(Self::note());
    }
}

#[derive(Default)]
struct Reader {
    gl: Option<crate::egl::Gl>,
    tried: bool,
    px: Vec<u32>,
    why: String,
}

impl Reader {
    fn read(&mut self, c: &Card, fb: framebuffer::Handle, at: (usize, usize), size: (usize, usize)) -> Result<&[u32]> {
        self.any(c, fb, at, size)
    }
    fn read_with_alpha(&mut self, c: &Card, fb: framebuffer::Handle, size: (usize, usize)) -> Result<Vec<u32>> {
        self.any(c, fb, (0, 0), size).map(<[u32]>::to_vec)
    }
    /// With the graphics card, which knows all its own formats and hands over the picture quickly.
    /// Without one that can, straight from memory, if it lies there line by line.
    fn any(&mut self, c: &Card, fb: framebuffer::Handle, at: (usize, usize), size: (usize, usize)) -> Result<&[u32]> {
        let p = export(c, fb)?;
        ensure!(at.0 + size.0 <= p.size.0 as usize && at.1 + size.1 <= p.size.1 as usize, "smaller than the screen");
        self.px.resize(size.0 * size.1, 0);
        let mut attempt = None;
        if !std::mem::replace(&mut self.tried, true) {
            match Attempt::start().and_then(|a| {
                attempt = a;
                crate::egl::Gl::new(&c.1)
            }) {
                Ok(g) => self.gl = Some(g),
                Err(e) => self.why = format!("{e:#}"),
            }
        }
        if let Some(g) = &mut self.gl {
            let r = g.read(&p, at, size, &mut self.px);
            drop(attempt);
            match r {
                Ok(()) => {
                    PROVEN.store(true, Relaxed);
                    return Ok(&self.px);
                }
                Err(e) => self.why = format!("{e:#}"),
            }
        }
        from_memory(&p, at, size, &mut self.px).inspect_err(|e| self.why = format!("{} {e:#}", self.why))?;
        Ok(&self.px)
    }
}

/// Tells the driver that memory is read, so that it is up to date.
fn sync(fd: &OwnedFd, end: bool) {
    // DMA_BUF_IOCTL_SYNC with DMA_BUF_SYNC_READ, and DMA_BUF_SYNC_END for the end.
    const SYNC: rustix::ioctl::Opcode = rustix::ioctl::opcode::write::<u64>(b'b', 0);
    let _ = unsafe { rustix::ioctl::ioctl(fd, rustix::ioctl::Setter::<SYNC, u64>::new(1 | (end as u64) << 2)) };
}

fn from_memory(p: &Planes, at: (usize, usize), size: (usize, usize), out: &mut [u32]) -> Result<()> {
    use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
    ensure!(p.modifier.unwrap_or(0) == u64::from(DrmModifier::Linear), "It is in a format of its own.");
    let f = p.parts.first().context("nothing shown")?;
    let bytes = match p.format {
        DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 | DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 | DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 => 4,
        DrmFourcc::Rgb565 => 2,
        f => bail!("It is in a format of its own ({f})."),
    };
    let len = f.offset as usize + f.pitch as usize * p.size.1 as usize;
    ensure!((at.0 + size.0) * bytes <= f.pitch as usize, "odd format");
    unsafe {
        let m = mmap(std::ptr::null_mut(), len, ProtFlags::READ, MapFlags::SHARED, &f.fd, 0)?;
        sync(&f.fd, false);
        let all = std::slice::from_raw_parts(m.cast::<u8>(), len);
        out.par_chunks_mut(size.0).enumerate().for_each(|(y, row)| {
            let from = &all[f.offset as usize + (at.1 + y) * f.pitch as usize + at.0 * bytes..][..size.0 * bytes];
            if bytes == 2 {
                for (d, s) in row.iter_mut().zip(from.chunks_exact(2)) {
                    let v = u16::from_le_bytes([s[0], s[1]]) as u32;
                    let (r, g, b) = (v >> 11, v >> 5 & 63, v & 31);
                    *d = (r << 3 | r >> 2) << 16 | (g << 2 | g >> 4) << 8 | b << 3 | b >> 2;
                }
                return;
            }
            for (d, s) in row.iter_mut().zip(from.chunks_exact(4)) {
                *d = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
            }
            match p.format {
                DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 => row.iter_mut().for_each(|v| *v = *v & 0xff00_ff00 | *v >> 16 & 0xff | (*v & 0xff) << 16),
                DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 => row.iter_mut().for_each(|v| *v = (*v >> 22 & 0xff) << 16 | (*v >> 12 & 0xff) << 8 | *v >> 2 & 0xff),
                _ => {}
            }
        });
        sync(&f.fd, true);
        munmap(m, len)?;
    }
    let _ = f.fd.as_raw_fd();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_own_mouse_counts() {
        let (t, ms) = (Instant::now(), Duration::from_millis);
        let mut s = Shown::default();
        s.see((10, 10), t);
        s.sent(t);
        // On its way there, then there.
        s.see((300, 200), t + ms(20));
        s.see((500, 400), t + ms(40));
        assert_eq!(s.moved_since(), (0, 0));
        // Its own mouse, a while later and in several steps.
        s.see((510, 395), t + ms(900));
        s.see((530, 380), t + ms(916));
        assert_eq!(s.moved_since(), (30, -20));
        s.sent(t + ms(2000));
        assert_eq!(s.moved_since(), (0, 0));
    }
}
