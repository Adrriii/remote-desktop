//! The look of the app on both machines: drawing, icons and every screen, toolbar and dialog.
//! Pure functions from state to pixels, in logical units times a scale, so they stay sharp on
//! any display and can be rendered to files for review.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub const INK: u32 = 0x10151b;
pub const PANEL: u32 = 0x1a212a;
pub const RAISED: u32 = 0x26303b;
pub const LINE: u32 = 0x35414e;
pub const TEXT: u32 = 0xf1f4f7;
pub const SOFT: u32 = 0xa3b0bd;
pub const ACCENT: u32 = 0xff7d4d;
pub const ON_ACCENT: u32 = 0x24100a;
pub const GOOD: u32 = 0x45d18f;
pub const BAD: u32 = 0xff8a80;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Face {
    Regular,
    Bold,
}

fn font(f: Face) -> &'static fontdue::Font {
    static FONTS: OnceLock<[fontdue::Font; 2]> = OnceLock::new();
    let all = FONTS.get_or_init(|| {
        let load = |b: &[u8]| fontdue::Font::from_bytes(b, fontdue::FontSettings { scale: 40.0, ..Default::default() }).expect("built-in font");
        [load(include_bytes!("../assets/Inter-Regular.otf")), load(include_bytes!("../assets/Inter-SemiBold.otf"))]
    });
    &all[f as usize]
}

type Glyph = std::sync::Arc<(fontdue::Metrics, Vec<u8>)>;

fn glyph(f: Face, c: char, size: f32) -> Glyph {
    static CACHE: OnceLock<Mutex<HashMap<(Face, char, u32), Glyph>>> = OnceLock::new();
    let mut m = CACHE.get_or_init(Default::default).lock().unwrap();
    m.entry((f, c, size.to_bits())).or_insert_with(|| std::sync::Arc::new(font(f).rasterize(c, size))).clone()
}

/// Premultiplied ARGB pixels with drawing in logical units.
pub struct Paint {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
    pub k: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

pub fn area(x: f32, y: f32, w: f32, h: f32) -> Area {
    Area { x, y, w, h }
}

impl Paint {
    /// `w` and `h` in logical units.
    pub fn new(w: f32, h: f32, k: f32) -> Self {
        let (pw, ph) = (((w * k).round() as usize).max(1), ((h * k).round() as usize).max(1));
        Paint { w: pw, h: ph, px: vec![0; pw * ph], k }
    }
    pub fn width(&self) -> f32 {
        self.w as f32 / self.k
    }
    pub fn height(&self) -> f32 {
        self.h as f32 / self.k
    }
    pub fn clear(&mut self, color: u32, alpha: f32) {
        let a = (alpha * 255.0).round() as u32;
        let c = |s: u32| ((color >> s & 255) * a + 127) / 255 << s;
        self.px.fill(a << 24 | c(16) | c(8) | c(0));
    }
    #[inline]
    fn blend(&mut self, x: usize, y: usize, color: u32, alpha: f32) {
        let a = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        if a == 0 {
            return;
        }
        let d = &mut self.px[y * self.w + x];
        let mix = |s: u32, top: u32| ((top * a + (*d >> s & 255) * (255 - a) + 127) / 255) << s;
        *d = mix(24, 255) | mix(16, color >> 16 & 255) | mix(8, color >> 8 & 255) | mix(0, color & 255);
    }
    /// Fills where `dist` (in device pixels, negative inside) says, with smooth edges.
    fn shape(&mut self, b: Area, color: u32, alpha: f32, dist: impl Fn(f32, f32) -> f32) {
        let k = self.k;
        let (x0, y0) = (((b.x * k - 1.0).max(0.0)) as usize, ((b.y * k - 1.0).max(0.0)) as usize);
        let (x1, y1) = ((((b.x + b.w) * k + 2.0).max(0.0) as usize).min(self.w), (((b.y + b.h) * k + 2.0).max(0.0) as usize).min(self.h));
        for y in y0..y1 {
            for x in x0..x1 {
                let d = dist(x as f32 + 0.5, y as f32 + 0.5);
                if d < 0.5 {
                    self.blend(x, y, color, alpha * (0.5 - d).min(1.0));
                }
            }
        }
    }
    pub fn fill(&mut self, b: Area, r: f32, color: u32, alpha: f32) {
        let d = rounded(b, r, self.k);
        self.shape(b, color, alpha, d);
    }
    pub fn outline(&mut self, b: Area, r: f32, width: f32, color: u32) {
        let (d, t) = (rounded(b, r, self.k), width * self.k);
        self.shape(b, color, 1.0, move |x, y| (d(x, y) + t / 2.0).abs() - t / 2.0);
    }
    /// Soft shadow under a raised panel.
    pub fn shadow(&mut self, b: Area, r: f32, size: f32) {
        let d = rounded(area(b.x, b.y + size * 0.25, b.w, b.h), r, self.k);
        let s = size * self.k;
        let grown = area(b.x - size, b.y - size, b.w + size * 2.0, b.h + size * 2.5);
        self.shape(grown, 0, 1.0, move |x, y| {
            let q = (1.0 - d(x, y) / s).clamp(0.0, 1.0);
            0.5 - q * q * 0.35
        });
    }
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: u32) {
        let (k, r) = (self.k, width * self.k / 2.0);
        let b = area(x0.min(x1) - width, y0.min(y1) - width, (x1 - x0).abs() + width * 2.0, (y1 - y0).abs() + width * 2.0);
        let (ax, ay, bx, by) = (x0 * k, y0 * k, x1 * k, y1 * k);
        self.shape(b, color, 1.0, move |x, y| {
            let (px, py, dx, dy) = (x - ax, y - ay, bx - ax, by - ay);
            let t = ((px * dx + py * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
            ((px - dx * t).powi(2) + (py - dy * t).powi(2)).sqrt() - r
        });
    }
    pub fn dot(&mut self, x: f32, y: f32, r: f32, color: u32, alpha: f32) {
        let k = self.k;
        self.shape(area(x - r, y - r, r * 2.0, r * 2.0), color, alpha, move |a, b| ((a - x * k).powi(2) + (b - y * k).powi(2)).sqrt() - r * k);
    }
    /// Part of a circle, angles in turns, clockwise from the top.
    pub fn arc(&mut self, x: f32, y: f32, r: f32, width: f32, from: f32, len: f32, color: u32) {
        let (k, t) = (self.k, width * self.k / 2.0);
        let (cx, cy, rr) = (x * k, y * k, r * k);
        let tip = |a: f32| {
            let a = a * std::f32::consts::TAU;
            (cx + rr * a.sin(), cy - rr * a.cos())
        };
        let (s, e) = (tip(from), tip(from + len));
        let g = r + width;
        self.shape(area(x - g, y - g, g * 2.0, g * 2.0), color, 1.0, move |a, b| {
            let turn = ((a - cx).atan2(cy - b) / std::f32::consts::TAU - from).rem_euclid(1.0);
            let d = if turn <= len { (((a - cx).powi(2) + (b - cy).powi(2)).sqrt() - rr).abs() } else { ((a - s.0).hypot(b - s.1)).min((a - e.0).hypot(b - e.1)) };
            d - t
        });
    }
    pub fn measure(&self, f: Face, size: f32, s: &str) -> f32 {
        s.chars().map(|c| glyph(f, c, size * self.k).0.advance_width).sum::<f32>() / self.k
    }
    /// Draws one line with its baseline at `y`; returns its width.
    pub fn text(&mut self, f: Face, size: f32, x: f32, y: f32, color: u32, s: &str) -> f32 {
        let (mut at, base) = (x * self.k, (y * self.k).round() as i32);
        for c in s.chars() {
            let g = glyph(f, c, size * self.k);
            let (m, cover) = (&g.0, &g.1);
            let (gx, gy) = (at.round() as i32 + m.xmin, base - m.height as i32 - m.ymin);
            for row in 0..m.height {
                for col in 0..m.width {
                    let (px, py) = (gx + col as i32, gy + row as i32);
                    if px >= 0 && py >= 0 && (px as usize) < self.w && (py as usize) < self.h {
                        self.blend(px as usize, py as usize, color, cover[row * m.width + col] as f32 / 255.0);
                    }
                }
            }
            at += m.advance_width;
        }
        at / self.k - x
    }
    pub fn centered(&mut self, f: Face, size: f32, cx: f32, y: f32, color: u32, s: &str) {
        let w = self.measure(f, size, s);
        self.text(f, size, cx - w / 2.0, y, color, s);
    }
    /// Shortens with an ellipsis to fit.
    pub fn clip(&self, f: Face, size: f32, s: &str, width: f32) -> String {
        if self.measure(f, size, s) <= width {
            return s.into();
        }
        let mut t: String = s.into();
        while t.pop().is_some() && self.measure(f, size, &t) + self.measure(f, size, "…") > width {}
        t.trim_end().to_owned() + "…"
    }
    pub fn wrap(&self, f: Face, size: f32, s: &str, width: f32) -> Vec<String> {
        let mut out = Vec::new();
        for part in s.lines() {
            let mut line = String::new();
            for word in part.split(' ') {
                let next = if line.is_empty() { word.to_owned() } else { format!("{line} {word}") };
                if !line.is_empty() && self.measure(f, size, &next) > width {
                    out.push(std::mem::replace(&mut line, word.to_owned()));
                } else {
                    line = next;
                }
            }
            out.push(line);
        }
        out
    }
    /// Centred paragraph; returns the y below it.
    fn paragraph(&mut self, f: Face, size: f32, cx: f32, mut y: f32, color: u32, s: &str, width: f32) -> f32 {
        for l in self.wrap(f, size, s, width) {
            self.centered(f, size, cx, y, color, &l);
            y += (size * 1.5).round();
        }
        y
    }
    pub fn button(&mut self, b: Area, label: &str, primary: bool, hover: bool) {
        if primary {
            self.fill(b, 8.0, ACCENT, 1.0);
            if hover {
                self.fill(b, 8.0, 0xffffff, 0.14);
            }
        } else {
            self.fill(b, 8.0, if hover { LINE } else { RAISED }, 1.0);
        }
        self.centered(Face::Bold, 14.0, b.x + b.w / 2.0, b.y + b.h / 2.0 + 5.0, if primary { ON_ACCENT } else { TEXT }, label);
    }
}

fn rounded(b: Area, r: f32, k: f32) -> impl Fn(f32, f32) -> f32 + Copy {
    let (cx, cy, hw, hh) = ((b.x + b.w / 2.0) * k, (b.y + b.h / 2.0) * k, b.w * k / 2.0, b.h * k / 2.0);
    let r = (r * k).min(hw).min(hh);
    move |x, y| {
        let (qx, qy) = ((x - cx).abs() - hw + r, (y - cy).abs() - hh + r);
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
    }
}

// ---------------------------------------------------------------- icons

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Icon {
    Screen,
    Sound,
    Muted,
    Keyboard,
    Full,
    Window,
    Numbers,
    Close,
    Upload,
    Download,
    Alert,
    AllScreens,
    Minimize,
    Maximize,
    Restore,
    Menu,
    Tick,
    Leave,
}

/// Drawn on a 24-unit grid around the centre.
pub fn icon(p: &mut Paint, i: Icon, cx: f32, cy: f32, size: f32, color: u32) {
    let u = size / 24.0;
    let w = 1.8 * u;
    let x = |v: f32| cx + (v - 12.0) * u;
    let y = |v: f32| cy + (v - 12.0) * u;
    let path = |p: &mut Paint, pts: &[(f32, f32)]| {
        for s in pts.windows(2) {
            p.line(x(s[0].0), y(s[0].1), x(s[1].0), y(s[1].1), w, color);
        }
    };
    match i {
        Icon::Screen => {
            p.outline(area(x(2.5), y(4.0), 19.0 * u, 13.0 * u), 2.0 * u, w, color);
            path(p, &[(8.0, 20.5), (16.0, 20.5)]);
        }
        Icon::Sound | Icon::Muted => {
            path(p, &[(3.5, 9.5), (6.5, 9.5), (11.0, 5.5), (11.0, 18.5), (6.5, 14.5), (3.5, 14.5), (3.5, 9.5)]);
            if i == Icon::Sound {
                p.arc(x(12.5), y(12.0), 3.6 * u, w, 0.12, 0.26, color);
                p.arc(x(12.5), y(12.0), 7.4 * u, w, 0.12, 0.26, color);
            } else {
                path(p, &[(15.5, 9.5), (20.5, 14.5)]);
                path(p, &[(20.5, 9.5), (15.5, 14.5)]);
            }
        }
        Icon::Keyboard => {
            p.outline(area(x(2.0), y(6.0), 20.0 * u, 12.5 * u), 2.0 * u, w, color);
            for k in [6.0, 10.0, 14.0, 18.0] {
                p.dot(x(k), y(10.0), 1.1 * u, color, 1.0);
            }
            path(p, &[(8.0, 14.7), (16.0, 14.7)]);
        }
        Icon::Full => {
            for (a, b, c) in [((4.0, 9.0), (4.0, 4.0), (9.0, 4.0)), ((15.0, 4.0), (20.0, 4.0), (20.0, 9.0)), ((20.0, 15.0), (20.0, 20.0), (15.0, 20.0)), ((9.0, 20.0), (4.0, 20.0), (4.0, 15.0))] {
                path(p, &[a, b, c]);
            }
        }
        Icon::Window => {
            for (a, b, c) in [((4.0, 9.0), (9.0, 9.0), (9.0, 4.0)), ((15.0, 4.0), (15.0, 9.0), (20.0, 9.0)), ((20.0, 15.0), (15.0, 15.0), (15.0, 20.0)), ((9.0, 20.0), (9.0, 15.0), (4.0, 15.0))] {
                path(p, &[a, b, c]);
            }
        }
        Icon::Numbers => {
            path(p, &[(5.0, 19.0), (5.0, 13.0)]);
            path(p, &[(12.0, 19.0), (12.0, 5.0)]);
            path(p, &[(19.0, 19.0), (19.0, 10.0)]);
        }
        Icon::Close => {
            path(p, &[(6.0, 6.0), (18.0, 18.0)]);
            path(p, &[(18.0, 6.0), (6.0, 18.0)]);
        }
        Icon::Upload | Icon::Download => {
            path(p, &[(4.0, 15.5), (4.0, 20.0), (20.0, 20.0), (20.0, 15.5)]);
            path(p, &[(12.0, 4.0), (12.0, 15.5)]);
            path(p, if i == Icon::Upload { &[(7.5, 8.5), (12.0, 4.0), (16.5, 8.5)] } else { &[(7.5, 11.0), (12.0, 15.5), (16.5, 11.0)] });
        }
        Icon::AllScreens => {
            p.outline(area(x(7.0), y(7.5), 14.5 * u, 12.0 * u), 1.5 * u, w, color);
            path(p, &[(3.0, 15.5), (3.0, 4.0), (17.5, 4.0)]);
        }
        Icon::Minimize => path(p, &[(6.0, 12.0), (18.0, 12.0)]),
        Icon::Maximize => p.outline(area(x(6.0), y(6.0), 12.0 * u, 12.0 * u), 1.5 * u, w, color),
        Icon::Restore => {
            p.outline(area(x(5.0), y(8.5), 10.5 * u, 10.5 * u), 1.5 * u, w, color);
            path(p, &[(9.0, 5.0), (19.0, 5.0), (19.0, 15.0)]);
        }
        // Two sliders.
        Icon::Menu => {
            path(p, &[(4.0, 8.0), (20.0, 8.0)]);
            path(p, &[(4.0, 16.0), (20.0, 16.0)]);
            p.dot(x(15.0), y(8.0), 3.0 * u, color, 1.0);
            p.dot(x(9.0), y(16.0), 3.0 * u, color, 1.0);
        }
        Icon::Tick => path(p, &[(6.0, 12.5), (10.2, 16.5), (18.0, 8.0)]),
        Icon::Leave => {
            p.outline(area(x(2.5), y(4.5), 19.0 * u, 13.0 * u), 2.0 * u, w, color);
            path(p, &[(8.0, 20.5), (16.0, 20.5)]);
            path(p, &[(3.5, 2.5), (20.5, 21.5)]);
        }
        Icon::Alert => {
            p.arc(cx, cy, 9.0 * u, w, 0.0, 0.9999, color);
            path(p, &[(12.0, 7.5), (12.0, 12.8)]);
            p.dot(x(12.0), y(16.2), 1.2 * u, color, 1.0);
        }
    }
}

/// The viewer's pointer over the interface, tip at 1, 1. Fits in 16 by 24 units.
pub fn arrow(p: &mut Paint) {
    const SHAPE: [(f32, f32); 7] = [(1.0, 1.0), (1.0, 18.0), (5.0, 14.2), (7.8, 20.6), (10.6, 19.4), (7.9, 13.2), (13.2, 13.2)];
    let k = p.k;
    let dist = move |x: f32, y: f32| {
        let (mut d, mut inside) = (f32::MAX, false);
        for i in 0..SHAPE.len() {
            let ((ax, ay), (bx, by)) = (SHAPE[i], SHAPE[(i + 1) % SHAPE.len()]);
            let (ax, ay, bx, by) = (ax * k, ay * k, bx * k, by * k);
            let (dx, dy) = (bx - ax, by - ay);
            let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            d = d.min((x - ax - dx * t).hypot(y - ay - dy * t));
            if (ay > y) != (by > y) && x < dx * (y - ay) / dy + ax {
                inside = !inside;
            }
        }
        if inside { -d } else { d }
    };
    let all = area(0.0, 0.0, 16.0, 24.0);
    p.shape(all, 0x000000, 1.0, move |x, y| dist(x, y) - 1.1 * k);
    p.shape(all, 0xffffff, 1.0, dist);
}

/// The app's mark: a screen with another device's in front of it.
pub fn mark(p: &mut Paint, x: f32, y: f32, size: f32) {
    let u = size / 64.0;
    let a = |l: f32, t: f32, w: f32, h: f32| area(x + l * u, y + t * u, w * u, h * u);
    p.fill(a(2.0, 2.0, 60.0, 60.0), 14.0 * u, 0x1e2731, 1.0);
    p.outline(a(2.0, 2.0, 60.0, 60.0), 14.0 * u, 1.2 * u, 0x3a4754);
    p.fill(a(11.0, 14.0, 34.0, 24.0), 4.0 * u, 0xdfe6ec, 1.0);
    p.fill(a(14.5, 17.5, 27.0, 17.0), 1.8 * u, 0x2c3743, 1.0);
    // Cut-out, so the two shapes stay apart at 16 pixels.
    p.fill(a(25.5, 26.5, 31.0, 24.5), 5.0 * u, 0x1e2731, 1.0);
    p.fill(a(28.5, 29.5, 25.0, 18.5), 3.5 * u, ACCENT, 1.0);
}

// ---------------------------------------------------------------- viewer: full-screen states

/// What the viewer is doing.
#[derive(Clone, PartialEq, Debug)]
pub enum Stage {
    /// Looking for a device; `true` once that takes long enough to offer typing its address.
    Finding(bool),
    /// Reaching a known one; `true` once that takes unusually long.
    Connecting(String, bool),
    Waking(String),
    /// Waiting for the PIN: its name, and what went wrong last time.
    Pin(String, Option<String>),
    Pairing,
    /// Nobody has allowed new devices there yet.
    LetIn,
    Refused(String),
    Lost(String),
    /// Shown on another device, named here.
    Taken(String),
    /// It explains why there is no picture.
    Message(String),
    Live,
}

impl Stage {
    /// Whether an address can be typed.
    pub fn asks_address(&self) -> bool {
        matches!(self, Stage::Finding(true) | Stage::Connecting(_, true))
    }
    pub fn moves(&self) -> bool {
        matches!(self, Stage::Finding(_) | Stage::Connecting(..) | Stage::Waking(_) | Stage::Pairing | Stage::Lost(_))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Screen(u8),
    Minimize,
    Maximize,
    Close,
    /// Opens and closes the options.
    Options,
    Full,
    Fit,
    SystemKeys,
    FreeMouse,
    PrintScreen,
    Attention,
    KeepTabs,
    Upload,
    Download,
    Clipboard,
    Sound,
    /// The main button of a full-screen state.
    Go,
}

pub type Hits = Vec<(Area, Action)>;

/// Draws a full-screen state. `typed` is the PIN or address so far, `t` seconds for motion.
pub fn stage(p: &mut Paint, s: &Stage, typed: &str, t: f32, over_picture: bool, hover: Option<Action>) -> Hits {
    p.clear(INK, if over_picture { 0.82 } else { 1.0 });
    let (w, h) = (p.width(), p.height());
    let cx = w / 2.0;
    let mut hits = Vec::new();
    let mut y = h / 2.0 - 130.0;
    let text_width = (w - 48.0).min(460.0);
    let (title, body): (String, String) = match s {
        Stage::Finding(false) => ("Looking for your devices".into(), "Searching your network for remote-desktop.".into()),
        Stage::Finding(true) => ("No device found yet".into(), "Check that it is switched on and that remote-desktop is installed on it. On another network, both have to be signed in to your account. Still searching.".into()),
        Stage::Connecting(name, false) => (p.clip(Face::Bold, 26.0, name, text_width), "Connecting…".into()),
        Stage::Waking(name) => (format!("Waking {}", p.clip(Face::Bold, 26.0, name, text_width - 110.0)), "It seems to be asleep. This can take a minute.".into()),
        Stage::Connecting(name, true) => (format!("{} is not answering", p.clip(Face::Bold, 26.0, name, text_width - 180.0)), "Check that it is switched on, awake and connected to the internet. Still trying.".into()),
        Stage::Pin(name, _) => (format!("Connect to {}", p.clip(Face::Bold, 26.0, name, text_width - 140.0)), "Type the 6-digit PIN shown on its screen. It is only needed once: after that, both computers can open each other.".into()),
        Stage::Pairing => ("Pairing".into(), "Exchanging keys.".into()),
        Stage::LetIn => ("Let this device in first".into(), format!("On the computer you want to open, go to {} and click \u{201c}Let a new device in\u{201d}. This continues by itself, and is only needed once.", crate::agent::SITE.trim_start_matches("https://"))),
        Stage::Refused(e) => ("The connection was not accepted".into(), e.clone()),
        Stage::Lost(name) => ("Reconnecting".into(), format!("The connection to {name} was interrupted. It resumes by itself.")),
        Stage::Taken(by) => ("In use on another device".into(), format!("{by} has it open now.")),
        Stage::Message(m) => ("No picture right now".into(), m.clone()),
        Stage::Live => return hits,
    };
    match s {
        _ if s.moves() => {
            mark(p, cx - 30.0, y - 30.0, 60.0);
            p.arc(cx, y, 50.0, 3.0, 0.0, 0.9999, RAISED);
            p.arc(cx, y, 50.0, 3.0, (t * 0.7).fract(), 0.22, ACCENT);
        }
        Stage::Refused(_) | Stage::Message(_) => icon(p, Icon::Alert, cx, y, 64.0, ACCENT),
        _ => mark(p, cx - 36.0, y - 36.0, 72.0),
    }
    y += 96.0;
    y = p.paragraph(Face::Bold, 26.0, cx, y, TEXT, &title, text_width) + 0.0;
    y = p.paragraph(Face::Regular, 16.0, cx, y - 3.0, SOFT, &body, text_width) + 14.0;

    let mut main_button = None;
    match s {
        Stage::Pin(_, error) => {
            let (bw, bh, gap) = (46.0, 58.0, 8.0);
            let mut x = cx - (6.0 * bw + 5.0 * gap + 12.0) / 2.0;
            for i in 0..6 {
                let b = area(x, y, bw, bh);
                p.fill(b, 9.0, PANEL, 1.0);
                let now = i == typed.len();
                p.outline(b, 9.0, if now { 2.0 } else { 1.0 }, if error.is_some() && typed.is_empty() { BAD } else if now { ACCENT } else { LINE });
                if let Some(c) = typed.chars().nth(i) {
                    p.centered(Face::Bold, 28.0, x + bw / 2.0, y + 39.0, TEXT, &c.to_string());
                } else if now && t.fract() < 0.55 {
                    p.fill(area(x + bw / 2.0 - 1.0, y + 17.0, 2.0, 24.0), 1.0, ACCENT, 1.0);
                }
                x += bw + gap + if i == 2 { 12.0 } else { 0.0 };
            }
            y += bh + 32.0;
            if let Some(e) = error {
                p.centered(Face::Regular, 15.0, cx, y, BAD, e);
            }
            y += 14.0;
        }
        _ if s.asks_address() => {
            let b = area(cx - 160.0, y, 320.0, 44.0);
            p.fill(b, 8.0, PANEL, 1.0);
            p.outline(b, 8.0, 1.0, if typed.is_empty() { LINE } else { ACCENT });
            if typed.is_empty() {
                p.text(Face::Regular, 15.0, b.x + 14.0, y + 27.5, SOFT, "Or type its address, like 192.168.1.20");
            } else {
                let end = p.text(Face::Regular, 15.0, b.x + 14.0, y + 27.5, TEXT, typed);
                if t.fract() < 0.55 {
                    p.fill(area(b.x + 15.0 + end, y + 12.0, 2.0, 20.0), 1.0, ACCENT, 1.0);
                }
                main_button = Some("Connect");
            }
            y += 60.0;
        }
        Stage::Taken(_) => main_button = Some("Show it here"),
        _ => {}
    }
    let mut x = cx;
    let count = 1 + main_button.is_some() as usize;
    let bw = 132.0;
    x -= (count as f32 * bw + (count - 1) as f32 * 10.0) / 2.0;
    y += 8.0;
    for (label, action, primary) in main_button.map(|l| (l, Action::Go, true)).into_iter().chain([("Close", Action::Close, false)]) {
        let b = area(x, y, bw, 42.0);
        p.button(b, label, primary, hover == Some(action));
        hits.push((b, action));
        x += bw + 10.0;
    }
    hits
}

// ---------------------------------------------------------------- viewer: around the picture

/// The tab strip above the picture: one tab per screen of the other computer, all of them on the left.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Strip {
    pub host: String,
    /// Name and size of each screen.
    pub screens: Vec<(String, String)>,
    /// Index into `screens`, or 255 for all of them.
    pub screen: u8,
    pub full: bool,
    pub maximized: bool,
    /// There is a session to have options for, and whether they are open.
    pub options: Option<bool>,
}

pub const STRIP_HEIGHT: f32 = 38.0;
/// Room below the strip for a label.
pub const STRIP_LABEL: f32 = 36.0;

pub fn strip(p: &mut Paint, s: &Strip, hover: Option<Action>) -> Hits {
    let (w, h) = (p.width(), STRIP_HEIGHT);
    p.fill(area(0.0, 0.0, w, h), 0.0, INK, 1.0);
    let mut hits: Hits = Vec::new();
    let mut label: Option<(f32, String)> = None;
    let mut x = 0.0;
    if s.screens.len() > 1 {
        let (b, a) = (area(0.0, 0.0, 48.0, h), Action::Screen(255));
        let on = s.screen == 255;
        if on || hover == Some(a) {
            p.fill(b, 0.0, if on { RAISED } else { PANEL }, 1.0);
        }
        icon(p, Icon::AllScreens, 24.0, h / 2.0, 19.0, if on { ACCENT } else { TEXT });
        if hover == Some(a) {
            label = Some((24.0, "All screens".into()));
        }
        hits.push((b, a));
        x = 49.0;
    }
    let right = w - if s.full { 44.0 } else { 3.0 * 44.0 } - if s.options.is_some() { 44.0 } else { 0.0 };
    let each = ((right - x - 40.0) / s.screens.len().max(1) as f32).clamp(44.0, 220.0);
    for (i, (name, size)) in s.screens.iter().enumerate() {
        let short = p.clip(Face::Bold, 13.5, name, each - 56.0);
        let tw = p.measure(Face::Bold, 13.5, &short) + 56.0;
        let (b, a, on) = (area(x, 0.0, tw, h), Action::Screen(i as u8), s.screen == i as u8);
        if x + tw > right {
            break;
        }
        if on || hover == Some(a) {
            p.fill(b, 0.0, if on { RAISED } else { PANEL }, 1.0);
        }
        if on {
            p.fill(area(x, h - 2.0, tw, 2.0), 0.0, ACCENT, 1.0);
        }
        icon(p, Icon::Screen, x + 23.0, h / 2.0, 17.0, if on { ACCENT } else { SOFT });
        p.text(Face::Bold, 13.5, x + 40.0, h / 2.0 + 5.0, if on { TEXT } else { SOFT }, &short);
        if hover == Some(a) {
            label = Some((x + tw / 2.0, format!("{name}, {size}")));
        }
        hits.push((b, a));
        x += tw + 1.0;
    }
    let title = p.clip(Face::Regular, 13.0, &s.host, right - x - 24.0);
    let tw = p.measure(Face::Regular, 13.0, &title);
    if right - x > tw + 24.0 {
        p.text(Face::Regular, 13.0, right - tw - 12.0, h / 2.0 + 4.5, SOFT, &title);
    }
    let buttons = [(Icon::Menu, Action::Options), (Icon::Minimize, Action::Minimize), (if s.maximized { Icon::Restore } else { Icon::Maximize }, Action::Maximize), (Icon::Close, Action::Close)];
    let mut x = right;
    for (i, a) in buttons.into_iter().filter(|b| if b.1 == Action::Options { s.options.is_some() } else { !s.full || b.1 == Action::Close }) {
        let b = area(x, 0.0, 44.0, h);
        if hover == Some(a) {
            p.fill(b, 0.0, if a == Action::Close { 0xb3402f } else { RAISED }, 1.0);
        }
        icon(p, i, x + b.w / 2.0, h / 2.0, 17.0, if a == Action::Options && s.options == Some(true) { ACCENT } else { TEXT });
        hits.push((b, a));
        x += b.w;
    }
    if let Some((cx, text)) = label {
        let tw = p.measure(Face::Regular, 13.0, &text) + 20.0;
        let t = area((cx - tw / 2.0).clamp(6.0, (w - tw - 6.0).max(6.0)), h + 4.0, tw, 28.0);
        p.fill(t, 6.0, INK, 0.97);
        p.outline(t, 6.0, 1.0, LINE);
        p.text(Face::Regular, 13.0, t.x + 10.0, t.y + 18.5, TEXT, &text);
    }
    hits
}

/// The options at the right edge.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Options {
    pub host: String,
    pub full: bool,
    pub fit: bool,
    pub system_keys: bool,
    pub free_mouse: bool,
    pub keep_tabs: bool,
    pub clipboard: bool,
    pub sound: bool,
    /// What the connection is doing.
    pub facts: Vec<(&'static str, String)>,
    pub scroll: f32,
}

pub const OPTIONS_WIDTH: f32 = 320.0;

/// Draws the options and also returns how tall they are in full.
pub fn options(p: &mut Paint, o: &Options, hover: Option<Action>) -> (Hits, f32) {
    let (w, view) = (p.width(), p.height());
    p.clear(PANEL, 1.0);
    p.fill(area(0.0, 0.0, 1.0, view), 0.0, LINE, 1.0);
    let mut hits: Hits = Vec::new();
    let left = 20.0;
    let mut y = 16.0 - o.scroll;
    let name = p.clip(Face::Bold, 16.0, &o.host, w - 80.0);
    p.text(Face::Bold, 16.0, left, y + 20.0, TEXT, &name);
    let c = area(w - 50.0, y - 4.0, 36.0, 36.0);
    if hover == Some(Action::Options) {
        p.fill(c, 8.0, RAISED, 1.0);
    }
    icon(p, Icon::Close, c.x + 18.0, c.y + 18.0, 18.0, TEXT);
    hits.push((c, Action::Options));
    y += 46.0;

    let half = (w - left * 2.0 - 10.0) / 2.0;
    let full = if o.full { (Icon::Window, "Exit full screen") } else { (Icon::Full, "Full screen") };
    for (i, (ic, label, a)) in [(Icon::Leave, "Disconnect", Action::Close), (full.0, full.1, Action::Full)].into_iter().enumerate() {
        let b = area(left + i as f32 * (half + 10.0), y, half, 64.0);
        p.fill(b, 8.0, if hover == Some(a) { LINE } else { RAISED }, 1.0);
        icon(p, ic, b.x + half / 2.0, y + 23.0, 21.0, TEXT);
        p.centered(Face::Bold, 13.0, b.x + half / 2.0, y + 51.0, TEXT, label);
        hits.push((b, a));
    }
    y += 82.0;

    let section = |p: &mut Paint, y: &mut f32, title: &str| {
        p.fill(area(0.0, *y, w, 1.0), 0.0, LINE, 1.0);
        p.text(Face::Regular, 12.5, left, *y + 26.0, SOFT, title);
        *y += 40.0;
    };
    let check = |p: &mut Paint, hits: &mut Hits, y: &mut f32, on: bool, a: Action, title: &str, text: &str| {
        let lines = p.wrap(Face::Regular, 12.5, text, w - left - 34.0 - 18.0);
        let all = area(left - 8.0, *y - 4.0, w - left * 2.0 + 16.0, 24.0 + lines.len() as f32 * 17.0 + 8.0);
        if hover == Some(a) {
            p.fill(all, 8.0, RAISED, 0.6);
        }
        let b = area(left, *y + 2.0, 18.0, 18.0);
        if on {
            p.fill(b, 4.0, ACCENT, 1.0);
            icon(p, Icon::Tick, b.x + 9.0, b.y + 9.0, 17.0, ON_ACCENT);
        } else {
            p.outline(b, 4.0, 1.6, SOFT);
        }
        p.text(Face::Bold, 14.0, left + 32.0, *y + 16.0, TEXT, title);
        let mut ly = *y + 34.0;
        for l in &lines {
            p.text(Face::Regular, 12.5, left + 32.0, ly, SOFT, l);
            ly += 17.0;
        }
        hits.push((all, a));
        *y += all.h + 6.0;
    };
    let press = |p: &mut Paint, hits: &mut Hits, b: Area, a: Action, ic: Icon, label: &str| {
        p.fill(b, 8.0, if hover == Some(a) { LINE } else { RAISED }, 1.0);
        let tw = p.measure(Face::Bold, 13.0, label) + 26.0;
        icon(p, ic, b.x + (b.w - tw) / 2.0 + 9.0, b.y + b.h / 2.0, 17.0, TEXT);
        p.text(Face::Bold, 13.0, b.x + (b.w - tw) / 2.0 + 26.0, b.y + b.h / 2.0 + 4.5, TEXT, label);
        hits.push((b, a));
    };

    section(p, &mut y, "Picture");
    check(p, &mut hits, &mut y, o.fit, Action::Fit, "Scale to fit", "Keeps the whole screen visible. Off shows its real size, and it follows the pointer.");
    check(p, &mut hits, &mut y, o.keep_tabs, Action::KeepTabs, "Keep tabs in full screen", "Off gives the picture the whole display. Rest the pointer at the top edge to see the tabs.");
    y += 6.0;
    section(p, &mut y, "Mouse and keyboard");
    check(p, &mut hits, &mut y, o.free_mouse, Action::FreeMouse, "Free mouse", "The mouse crosses to the other computer's other monitors. Ctrl+Alt brings it back here, and so does resting it at the top edge in full screen.");
    check(p, &mut hits, &mut y, o.system_keys, Action::SystemKeys, "Send system keys", "In full screen, shortcuts such as Alt+Tab go to the other computer.");
    press(p, &mut hits, area(left, y, half, 36.0), Action::Attention, Icon::Keyboard, "Ctrl+Alt+Del");
    press(p, &mut hits, area(left + half + 10.0, y, half, 36.0), Action::PrintScreen, Icon::Keyboard, "Print Screen");
    y += 52.0;
    section(p, &mut y, "Files and clipboard");
    press(p, &mut hits, area(left, y, half, 36.0), Action::Upload, Icon::Upload, "Upload file");
    press(p, &mut hits, area(left + half + 10.0, y, half, 36.0), Action::Download, Icon::Download, "Download file");
    y += 52.0;
    check(p, &mut hits, &mut y, o.clipboard, Action::Clipboard, "Synchronize clipboard", "Shares copied text between both computers.");
    y += 6.0;
    section(p, &mut y, "Sound");
    check(p, &mut hits, &mut y, o.sound, Action::Sound, "Play its sound here", "It also keeps playing on the other computer.");
    y += 6.0;
    section(p, &mut y, "Connection");
    for (k, v) in &o.facts {
        p.text(Face::Regular, 13.0, left, y + 10.0, SOFT, k);
        let vw = p.measure(Face::Bold, 13.0, v);
        p.text(Face::Bold, 13.0, w - left - vw, y + 10.0, TEXT, v);
        y += 23.0;
    }
    let total = y + o.scroll + 12.0;
    if total > view + 1.0 {
        let len = (view * view / total).max(40.0);
        p.fill(area(w - 7.0, (view - len) * (o.scroll / (total - view)).clamp(0.0, 1.0), 4.0, len), 2.0, SOFT, 0.6);
    }
    (hits, total)
}

/// Width a notice needs, with its shadow.
pub fn notice_width(p: &Paint, text: &str, room: f32) -> f32 {
    p.measure(Face::Regular, 14.0, &p.clip(Face::Regular, 14.0, text, room - 32.0)) + 32.0 + 24.0
}
pub const NOTICE_HEIGHT: f32 = 66.0;

pub fn notice(p: &mut Paint, text: &str) {
    let b = area(12.0, 10.0, p.width() - 24.0, 38.0);
    let text = p.clip(Face::Regular, 14.0, text, b.w - 30.0);
    p.shadow(b, 10.0, 12.0);
    p.fill(b, 10.0, PANEL, 0.97);
    p.outline(b, 10.0, 1.0, LINE);
    p.text(Face::Regular, 14.0, b.x + 16.0, b.y + 24.0, TEXT, &text);
}

// ---------------------------------------------------------------- small windows

/// The app's own small windows, all 440 by 340 units.
#[derive(Clone, PartialEq, Debug)]
pub enum Panel {
    /// Name of the other device, address, PIN, share of its time left.
    Pin(String, String, String, f32),
    Install,
    Installing,
    Installed,
    Remove,
    Removed,
    Failed(String),
}

pub const PANEL_SIZE: (f32, f32) = (440.0, 340.0);

/// Buttons are `Go` for the main one and `Close` for the other.
pub fn panel(p: &mut Paint, s: &Panel, t: f32, hover: Option<Action>) -> Hits {
    p.clear(INK, 1.0);
    let (w, h) = (p.width(), p.height());
    let cx = w / 2.0;
    let mut buttons: Vec<(&str, Action, bool)> = vec![];
    match s {
        Panel::Pin(name, from, pin, left) => {
            let name = p.clip(Face::Bold, 20.0, name, w - 60.0);
            p.centered(Face::Bold, 20.0, cx, 50.0, TEXT, &name);
            p.centered(Face::Regular, 14.0, cx, 74.0, SOFT, &format!("wants to control this computer, from {from}"));
            let (bw, gap) = (48.0, 8.0);
            let mut x = cx - (6.0 * bw + 5.0 * gap + 14.0) / 2.0;
            for (i, c) in pin.chars().enumerate() {
                p.fill(area(x, 104.0, bw, 64.0), 10.0, PANEL, 1.0);
                p.outline(area(x, 104.0, bw, 64.0), 10.0, 1.0, LINE);
                p.centered(Face::Bold, 34.0, x + bw / 2.0, 148.0, TEXT, &c.to_string());
                x += bw + gap + if i == 2 { 14.0 } else { 0.0 };
            }
            p.fill(area(cx - 172.0, 186.0, 344.0, 4.0), 2.0, RAISED, 1.0);
            p.fill(area(cx - 172.0, 186.0, 344.0 * left.clamp(0.02, 1.0), 4.0), 2.0, ACCENT, 1.0);
            p.centered(Face::Regular, 14.0, cx, 222.0, TEXT, "Type this PIN on the other device.");
            p.centered(Face::Regular, 14.0, cx, 244.0, SOFT, "Both can then open each other. Not you? Refuse.");
            buttons.push(("Refuse", Action::Close, false));
        }
        Panel::Installing => {
            mark(p, cx - 30.0, 84.0, 60.0);
            p.arc(cx, 114.0, 50.0, 3.0, 0.0, 0.9999, RAISED);
            p.arc(cx, 114.0, 50.0, 3.0, (t * 0.7).fract(), 0.22, ACCENT);
            p.centered(Face::Bold, 20.0, cx, 212.0, TEXT, "Installing");
            p.paragraph(Face::Regular, 14.0, cx, 238.0, SOFT, "Windows asks once for your permission.", 340.0);
        }
        _ => {
            let (title, body): (&str, String) = match s {
                Panel::Install => ("Install remote-desktop", "Open this computer from your other devices, and them from here. It starts with the computer, so they can also open the sign-in screen and answer administrator prompts.".into()),
                Panel::Installed => ("This computer is ready", "Your devices are listed at remote.adri-web.dev. Sign in there and this one is among them.".into()),
                Panel::Remove => ("Remove remote-desktop?", "Your other devices will no longer be able to open this computer, nor it them.".into()),
                Panel::Removed => ("remote-desktop is removed", "You can install it again at any time from remote.adri-web.dev.".into()),
                Panel::Failed(e) => ("That did not work", e.clone()),
                _ => unreachable!(),
            };
            if matches!(s, Panel::Failed(_)) { icon(p, Icon::Alert, cx, 80.0, 60.0, ACCENT) } else { mark(p, cx - 36.0, 44.0, 72.0) }
            p.centered(Face::Bold, 22.0, cx, 156.0, TEXT, title);
            p.paragraph(Face::Regular, 14.0, cx, 184.0, SOFT, &body, 350.0);
            match s {
                Panel::Install => buttons.extend([("Install", Action::Go, true), ("Cancel", Action::Close, false)]),
                Panel::Remove => buttons.extend([("Remove", Action::Go, true), ("Keep it", Action::Close, false)]),
                _ => buttons.push(("Done", Action::Close, true)),
            }
        }
    }
    let bw = 132.0;
    let mut x = cx - (buttons.len() as f32 * bw + (buttons.len().max(1) - 1) as f32 * 10.0) / 2.0;
    let mut hits = Vec::new();
    for (label, a, primary) in buttons {
        let b = area(x, h - 66.0, bw, 42.0);
        p.button(b, label, primary, hover == Some(a));
        hits.push((b, a));
        x += bw + 10.0;
    }
    hits
}

pub fn title(p: &Panel) -> String {
    match p {
        // Also how a screen reader announces the PIN.
        Panel::Pin(name, _, pin, _) => format!("PIN {} {} for {name}", &pin[..3], &pin[3..]),
        _ => "remote-desktop".into(),
    }
}

pub fn hit(hits: &Hits, x: f32, y: f32) -> Option<Action> {
    hits.iter().find(|(a, _)| a.has(x, y)).map(|(_, a)| *a)
}
