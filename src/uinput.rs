//! A mouse and a keyboard that exist only in software. The system treats them like ones that are
//! plugged in, so they work on every desktop, on sign-in screens and on lock screens.
use crate::kms;
use crate::stream::Input;
use anyhow::{Context, Result, ensure};
use std::ffi::{c_int, c_ulong};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

const KEY: u16 = 1;
const REL: u16 = 2;
const ABS: u16 = 3;
/// How finely places on the desktop are told apart.
const FINE: i32 = 65535;

fn request(n: u32, size: usize) -> c_ulong {
    (if size == 0 { 0 } else { 1 << 30 | (size as c_ulong) << 16 }) | (b'U' as c_ulong) << 8 | n as c_ulong
}

struct Device(File);

impl Device {
    fn new(name: &str, keys: impl Iterator<Item = u16>, rel: &[u16], abs: &[u16]) -> Result<Self> {
        let f = File::options().write(true).open("/dev/uinput").context("This system has no virtual keyboards (uinput).")?;
        let fd = f.as_raw_fd();
        let set = |n: u32, v: u16| unsafe { ioctl(fd, request(n, 4), v as c_int) } == 0;
        let mut ok = set(100, KEY);
        for k in keys {
            ok &= set(101, k);
        }
        ok &= rel.is_empty() || set(100, REL);
        ok &= rel.iter().all(|&r| set(102, r));
        ok &= abs.is_empty() || set(100, ABS);
        for &a in abs {
            // The axis, then its value, least, most, fuzz, flat and resolution.
            let mut b = [0i32; 7];
            (b[0], b[3]) = (a as i32, FINE);
            ok &= set(103, a) && unsafe { ioctl(fd, request(4, 28), b.as_ptr()) } == 0;
        }
        // Bus, maker, product and version, then the name.
        let mut b = [0u8; 92];
        b[0] = 6; // virtual
        b[2..8].copy_from_slice(&[0x44, 0x52, 1, 0, 1, 0]);
        b[8..8 + name.len()].copy_from_slice(name.as_bytes());
        ok &= unsafe { ioctl(fd, request(3, 92), b.as_ptr()) } == 0 && unsafe { ioctl(fd, request(1, 0)) } == 0;
        ensure!(ok, "The virtual {name} was refused: {}", std::io::Error::last_os_error());
        Ok(Device(f))
    }

    /// Several changes that belong together.
    fn send(&self, all: &[(u16, u16, i32)]) {
        let mut b = Vec::with_capacity(24 * (all.len() + 1));
        for (kind, code, v) in all.iter().chain([&(0, 0, 0)]) {
            b.extend([0; 16]); // the system fills in the time
            b.extend(kind.to_ne_bytes());
            b.extend(code.to_ne_bytes());
            b.extend(v.to_ne_bytes());
        }
        let _ = (&self.0).write_all(&b);
    }
}

/// Where the pointer was last put, and when.
#[derive(Default)]
struct Pointer {
    at: Option<(i32, i32)>,
    when: Option<Instant>,
}

pub struct Desk {
    keyboard: Device,
    place: Device,
    motion: Device,
    pointer: Mutex<Pointer>,
    /// Parts of wheel notches.
    wheel: Mutex<(i32, i32)>,
    held: Mutex<Vec<u16>>,
    screens: Mutex<(Option<Instant>, Vec<kms::Placed>)>,
}

const BUTTONS: std::ops::Range<u16> = 0x110..0x115;

impl Desk {
    pub fn new() -> Result<Self> {
        Ok(Desk {
            keyboard: Device::new("remote-desktop keyboard", 1..248, &[], &[])?,
            // Both kinds of wheel steps: whole notches, and finer ones.
            place: Device::new("remote-desktop pointer", BUTTONS, &[6, 8, 11, 12], &[0, 1])?,
            motion: Device::new("remote-desktop mouse", BUTTONS, &[0, 1], &[])?,
            pointer: Mutex::default(),
            wheel: Mutex::default(),
            held: Mutex::default(),
            screens: Mutex::default(),
        })
    }

    /// The screens, looked up again now and then, as this is asked with every movement.
    fn screens(&self) -> Vec<kms::Placed> {
        let mut s = self.screens.lock().unwrap();
        if s.0.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            *s = (Some(Instant::now()), kms::placed());
        }
        s.1.clone()
    }

    /// Any movement switches screens on again.
    pub fn wake(&self) {
        for d in [1, -1] {
            self.motion.send(&[(REL, 0, d)]);
        }
        *self.screens.lock().unwrap() = Default::default();
    }

    fn put(&self, p: &mut Pointer, (x, y): (i32, i32)) {
        *p = Pointer { at: Some((x, y)), when: Some(Instant::now()) };
        kms::POINTER.lock().unwrap().sent(Instant::now());
        if let Some((x, y)) = on_the_desktop(&self.screens(), x, y) {
            self.place.send(&[(ABS, 0, x), (ABS, 1, y)]);
        }
    }

    pub fn input(&self, i: Input) {
        match i {
            Input::Move(x, y) => {
                self.put(&mut self.pointer.lock().unwrap(), (x, y));
            }
            // As a place and not as a distance, which the desktop would speed up in its own way.
            Input::Nudge(dx, dy) => {
                let mut p = self.pointer.lock().unwrap();
                // This computer's own mouse may have moved it since.
                if p.when.is_none_or(|t| t.elapsed() > kms::ARRIVES) {
                    let shown = kms::POINTER.lock().unwrap();
                    let by = shown.moved_since();
                    p.at = p.at.map(|a| (a.0 + by.0, a.1 + by.1)).or(shown.now);
                }
                let Some(at) = p.at else { return self.motion.send(&[(REL, 0, dx), (REL, 1, dy)]) };
                let to = onto_a_screen(&self.screens(), at.0 + dx, at.1 + dy);
                self.put(&mut p, to);
            }
            Input::Button(b, down) => self.place.send(&[(KEY, BUTTONS.start + b.min(4) as u16, down as i32)]),
            Input::Wheel(x, y) => {
                let mut left = self.wheel.lock().unwrap();
                let all = (left.0 + x, left.1 + y);
                *left = (all.0 % 120, all.1 % 120);
                let steps = [(REL, 12, x), (REL, 6, all.0 / 120), (REL, 11, y), (REL, 8, all.1 / 120)];
                self.place.send(&steps.into_iter().filter(|s| s.2 != 0).collect::<Vec<_>>());
            }
            // Programs here repeat held keys by themselves.
            Input::Key(k, down) => {
                let mut held = self.held.lock().unwrap();
                let was = held.contains(&k);
                if (1..248).contains(&k) && was != down {
                    if down { held.push(k) } else { held.retain(|h| *h != k) }
                    self.keyboard.send(&[(KEY, k, down as i32)]);
                }
            }
        }
    }

    /// Nothing stays pressed when whoever pressed it is gone.
    pub fn let_go(&self) {
        for k in std::mem::take(&mut *self.held.lock().unwrap()) {
            self.keyboard.send(&[(KEY, k, 0)]);
        }
        self.place.send(&BUTTONS.map(|b| (KEY, b, 0)).collect::<Vec<_>>());
    }
}

/// A pixel as a place on the whole desktop, which desktops measure in units of their own.
fn on_the_desktop(all: &[kms::Placed], x: i32, y: i32) -> Option<(i32, i32)> {
    let (s, u) = all.iter().map(|p| (&p.screen, p.units)).find(|(s, _)| (s.x..s.x + s.w as i32).contains(&x) && (s.y..s.y + s.h as i32).contains(&y))?;
    let (left, top) = (all.iter().map(|p| p.units[0]).min()?, all.iter().map(|p| p.units[1]).min()?);
    let (right, bottom) = (all.iter().map(|p| p.units[0] + p.units[2]).max()?, all.iter().map(|p| p.units[1] + p.units[3]).max()?);
    // The middle of the pixel, so that rounding never ends up on the one next to it.
    let part = |at: i32, from: i32, n: usize, start: i32, len: i32, low: i32, high: i32| {
        let unit = start as f64 + (at - from) as f64 * len as f64 / n as f64 + 0.5 * len as f64 / n as f64;
        ((unit - low as f64) / (high - low).max(1) as f64 * (FINE as f64 + 1.0)).floor().clamp(0.0, FINE as f64) as i32
    };
    Some((part(x, s.x, s.w, u[0], u[2], left, right), part(y, s.y, s.h, u[1], u[3], top, bottom)))
}

/// The nearest pixel that is on a screen.
fn onto_a_screen(all: &[kms::Placed], x: i32, y: i32) -> (i32, i32) {
    let near = |s: &crate::stream::Screen| (x.clamp(s.x, s.x + s.w as i32 - 1), y.clamp(s.y, s.y + s.h as i32 - 1));
    all.iter().map(|p| near(&p.screen)).min_by_key(|n| (n.0 - x).pow(2) as i64 + (n.1 - y).pow(2) as i64).unwrap_or((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::Screen;

    fn placed(x: i32, w: usize, h: usize, units: [i32; 4]) -> kms::Placed {
        kms::Placed { screen: Screen { id: String::new(), name: String::new(), is_main: false, x, y: 0, w, h }, units }
    }

    #[test]
    fn every_pixel_is_reached() {
        // One screen at twice the size, and an ordinary one next to it.
        let all = [placed(0, 3840, 2160, [0, 0, 1920, 1080]), placed(3840, 1920, 1080, [1920, 0, 1920, 1080])];
        for x in 0..5760 {
            let (fx, _) = on_the_desktop(&all, x, 7).unwrap();
            let unit = fx as f64 / 65536.0 * 3840.0;
            let back = if unit < 1920.0 { unit * 2.0 } else { 3840.0 + unit - 1920.0 };
            assert!((back - x as f64).abs() < 1.0, "{x} became {back}");
        }
        assert_eq!(on_the_desktop(&all, 4000, 1500), None);
        assert_eq!(onto_a_screen(&all, 4000, 1500), (3839, 1500));
        assert_eq!(onto_a_screen(&all, 9000, -4), (5759, 0));
    }

    #[test]
    fn requests_have_the_numbers_of_the_system() {
        assert_eq!([request(1, 0), request(3, 92), request(4, 28), request(100, 4)], [0x5501, 0x405c5503, 0x401c5504, 0x40045564]);
    }
}
