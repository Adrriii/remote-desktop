//! Developer tools, only in builds with `--features dev`: a stand-in PC that runs anywhere and
//! logs the input it gets, pictures of every screen of the interface, and the icon files.
use crate::codec::Frame;
use crate::net::{self, Door, PinDialog};
use crate::stream::{self, Got, Input, Machine, Screen, Session, Shape, Shot, Source};
use crate::ui::{self, Action, Icon, Options, Paint, Panel, Stage, Strip};
use anyhow::Result;
use std::net::{IpAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- PNG

/// 0xAARRGGBB, not premultiplied.
pub fn png(w: usize, h: usize, px: &[u32]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w * 4 + 1) * h);
    for row in px.chunks(w) {
        raw.push(0);
        raw.extend(row.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, (p >> 24) as u8]));
    }
    let table: Vec<u32> = (0..256u32).map(|n| (0..8).fold(n, |c, _| if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 })).collect();
    let crc = |b: &[u8]| !b.iter().fold(!0u32, |c, &x| table[((c ^ x as u32) & 255) as usize] ^ (c >> 8));
    let mut z = vec![0x78, 0x01];
    let mut parts = raw.chunks(65535).peekable();
    while let Some(c) = parts.next() {
        z.push(parts.peek().is_none() as u8);
        z.extend_from_slice(&(c.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), &x| {
        let a = (a + x as u32) % 65521;
        (a, (b + a) % 65521)
    });
    z.extend_from_slice(&(b << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let c = [kind, body].concat();
        out.extend_from_slice(&c);
        out.extend_from_slice(&crc(&c).to_be_bytes());
    };
    chunk(b"IHDR", &[&(w as u32).to_be_bytes()[..], &(h as u32).to_be_bytes(), &[8, 6, 0, 0, 0]].concat());
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn plain(p: &Paint) -> Vec<u32> {
    p.px.iter()
        .map(|&c| {
            let a = c >> 24;
            let u = |s: u32| if a == 0 { 0 } else { ((c >> s & 255) * 255 + a / 2) / a };
            a << 24 | u(16).min(255) << 16 | u(8).min(255) << 8 | u(0).min(255)
        })
        .collect()
}

fn save(p: &Paint, path: &Path) -> Result<()> {
    Ok(std::fs::write(path, png(p.w, p.h, &plain(p)))?)
}

// ---------------------------------------------------------------- icons and previews

pub fn icons(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut all = Vec::new();
    for s in [16usize, 20, 24, 32, 48, 64, 128, 256] {
        let mut p = Paint::new(s as f32, s as f32, 1.0);
        ui::mark(&mut p, 0.0, 0.0, s as f32);
        let b = png(p.w, p.h, &plain(&p));
        std::fs::write(dir.join(format!("icon-{s}.png")), &b)?;
        all.push((s, b));
    }
    let mut ico = [0u16, 1, all.len() as u16].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let mut at = 6 + 16 * all.len();
    for (s, b) in &all {
        ico.extend_from_slice(&[(*s % 256) as u8, (*s % 256) as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(b.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(at as u32).to_le_bytes());
        at += b.len();
    }
    ico.extend(all.iter().flat_map(|(_, b)| b.clone()));
    std::fs::write(dir.join("icon.ico"), ico)?;
    Ok(())
}

pub fn previews(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let stages = [
        ("finding", Stage::Finding(false), ""),
        ("not-found", Stage::Finding(true), "192.168.1.2"),
        ("connecting", Stage::Connecting("DESKTOP-PC".into(), false), ""),
        ("connecting-slow", Stage::Connecting("DESKTOP-PC".into(), true), ""),
        ("pin", Stage::Pin("DESKTOP-PC".into(), None), "428"),
        ("pin-wrong", Stage::Pin("A computer with a remarkably long name".into(), Some("That PIN was not right. Check your PC and try again.".into())), ""),
        ("lost", Stage::Lost("DESKTOP-PC".into()), ""),
        ("taken", Stage::Taken("Living room laptop".into()), ""),
        ("message", Stage::Message("This PC is showing a protected screen, such as an admin prompt or the lock screen.\nThe picture comes back when that closes.".into()), ""),
    ];
    for (n, s, typed) in &stages {
        let mut p = Paint::new(960.0, 600.0, 1.0);
        ui::stage(&mut p, s, typed, 0.3, false, Some(Action::Go));
        save(&p, &dir.join(format!("stage-{n}.png")))?;
    }
    for (n, screen, full, hover) in [("strip", 0, false, Action::Screen(1)), ("strip-full", 255, true, Action::Close)] {
        let mut p = Paint::new(960.0, ui::STRIP_HEIGHT + ui::STRIP_LABEL, 1.5);
        let s = Strip { host: "DESKTOP-PC".into(), screens: vec![("DELL U2720Q".into(), "3840 × 2160".into()), ("Display 2".into(), "1920 × 1080".into())], screen, full, maximized: true, options: Some(full) };
        ui::strip(&mut p, &s, Some(hover));
        save(&p, &dir.join(format!("{n}.png")))?;
    }
    let mut p = Paint::new(ui::OPTIONS_WIDTH, 980.0, 1.25);
    let facts = vec![("Shown within", "3.4 ms".into()), ("Pictures", "60 per second".into()), ("Data", "2.1 MB/s".into()), ("Quality", "pixel-exact".into())];
    ui::options(&mut p, &Options { host: "DESKTOP-PC".into(), fit: true, system_keys: true, clipboard: true, facts, ..Default::default() }, Some(Action::Upload));
    save(&p, &dir.join("options.png"))?;
    for (n, s) in [
        ("pin", Panel::Pin("laptop".into(), "192.168.1.42".into(), "428913".into(), 0.7)),
        ("install", Panel::Install),
        ("installing", Panel::Installing),
        ("installed", Panel::Installed),
        ("remove", Panel::Remove),
        ("failed", Panel::Failed("Another program is already using port 47820.".into())),
    ] {
        let mut p = Paint::new(ui::PANEL_SIZE.0, ui::PANEL_SIZE.1, 1.5);
        ui::panel(&mut p, &s, 0.3, Some(Action::Go));
        save(&p, &dir.join(format!("panel-{n}.png")))?;
    }
    let mut p = Paint::new(900.0, 200.0, 1.5);
    p.clear(ui::PANEL, 1.0);
    for (i, k) in [Icon::Screen, Icon::Sound, Icon::Muted, Icon::Keyboard, Icon::Full, Icon::Window, Icon::Numbers, Icon::Close, Icon::Upload, Icon::Download, Icon::Alert, Icon::AllScreens, Icon::Restore, Icon::Leave, Icon::Tick].iter().enumerate() {
        ui::icon(&mut p, *k, 40.0 + i as f32 * 60.0, 50.0, 40.0, ui::TEXT);
    }
    ui::arrow(&mut p);
    for (i, s) in [16.0, 24.0, 32.0, 64.0, 96.0].iter().enumerate() {
        ui::mark(&mut p, 20.0 + i as f32 * 110.0, 95.0, *s);
    }
    save(&p, &dir.join("icons.png"))
}

// ---------------------------------------------------------------- stand-in PC

struct Printed;
impl PinDialog for Printed {
    fn show(&self, name: &str, _: IpAddr, pin: &str) {
        println!("PIN {pin} for {name}");
    }
    fn hide(&self) {}
    fn refused(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct Demo {
    copied: std::sync::Mutex<Option<String>>,
    busy: AtomicBool,
}

struct Scene {
    shot: Shot,
    started: Instant,
    drawn: u64,
    busy: bool,
}

/// A desktop-like picture: flat areas, text and a photo-like part.
fn desktop(index: usize, w: usize, h: usize) -> Frame {
    let mut p = Paint::new(w as f32, h as f32, 1.0);
    p.clear([0x2b5a6b, 0x6b3f5a][index % 2], 1.0);
    p.fill(ui::area(80.0, 90.0, 900.0, 620.0), 8.0, 0xffffff, 1.0);
    p.text(ui::Face::Bold, 30.0, 110.0, 150.0, 0x202020, &format!("Screen {}", index + 1));
    for i in 0..18 {
        p.text(ui::Face::Regular, 15.0, 110.0, 190.0 + i as f32 * 26.0, 0x303030, &format!("{i:02}  The quick brown fox jumps over the lazy dog 0123456789 (sharp text)"));
    }
    let mut f = Frame::new(w, h);
    f.px = p.px.iter().map(|p| p & 0xff_ffff).collect();
    let mut s = 1u32;
    for y in 150..700.min(h) {
        for x in 1050..1700.min(w) {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = 128.0 + 90.0 * (x as f32 / 90.0).sin() * (y as f32 / 70.0).cos();
            let c = (v + (s >> 29) as f32).clamp(0.0, 255.0) as u32;
            f.px[y * w + x] = c << 16 | (c * 4 / 5) << 8 | (255 - c);
        }
    }
    f
}

impl Source for Scene {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }
    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        let tick = self.started.elapsed().as_millis() as u64 / 16;
        if !self.shot.ready {
            self.shot.ready = true;
            self.shot.changed.fill(true);
            return Ok(Got::Update);
        }
        if tick == self.drawn {
            std::thread::sleep(Duration::from_millis(wait_ms.min(4) as u64));
            return Ok(Got::Nothing);
        }
        self.drawn = tick;
        // A bouncing block, and with `busy` a large moving photo, exercise motion and settling.
        let (w, cols) = (self.shot.cur.w, self.shot.cur.cols());
        let moving = !self.busy && tick % 180 < 90 || self.busy;
        if moving {
            let size = if self.busy { 700 } else { 48 };
            let (x0, y0) = (100 + (tick * 5 % 600) as usize, 740.min(self.shot.cur.h - 200));
            for y in y0..(y0 + size.min(160)) {
                for x in x0..(x0 + size).min(w) {
                    let v = (x as u64 * 7 + y as u64 * 13 + tick * 11) as u32;
                    self.shot.cur.px[y * w + x] = if self.busy { v.wrapping_mul(2654435761) >> 8 } else { 0xff7d4d };
                    self.shot.changed[y / 64 * cols + x / 64] = true;
                }
            }
        }
        Ok(Got::Update)
    }
}

impl Machine for Demo {
    fn screens(&self) -> Result<Vec<Screen>> {
        // A file with a number in it switches screens on and off while running.
        let n = std::fs::read_to_string(net::data_dir().join("demo-screens")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(2);
        let all = [(true, 0, 0, 1920, 1080), (false, 1920, 60, 1280, 1024), (false, -1080, -300, 1080, 1920)];
        Ok(all[..n].iter().enumerate().map(|(i, &(is_main, x, y, w, h))| Screen { id: i.to_string(), name: if i == 0 { "DEMO 24".into() } else { String::new() }, is_main, x, y, w, h }).collect())
    }
    fn layout(&self) -> Vec<[i32; 4]> {
        self.screens().unwrap_or_default().iter().map(|s| [s.x, s.y, s.w as i32, s.h as i32]).collect()
    }
    fn pick_files(&self) {
        println!("PICK");
        let p = net::data_dir().join("from the PC.txt");
        let _ = std::fs::write(&p, "a file from the PC");
        let _ = stream::queue_files(&[p.to_string_lossy().into_owned()]);
    }
    fn open(&self, s: &Screen) -> Result<Box<dyn Source>> {
        let index: usize = s.id.parse()?;
        let mut shot = Shot::new(s.w, s.h);
        shot.cur = desktop(index, s.w, s.h);
        let mut a = Paint::new(24.0, 24.0, 1.0);
        for i in 0..14 {
            a.line(2.0, 2.0 + i as f32, 2.0 + i as f32 * 0.7, 2.0 + i as f32, 1.5, 0xffffff);
        }
        shot.pointer.shape = Shape { w: 24, h: 24, hot_x: 1, hot_y: 1, px: plain(&a) };
        shot.shape_changed = true;
        Ok(Box::new(Scene { shot, started: Instant::now(), drawn: 0, busy: self.busy.load(Relaxed) }))
    }
    fn input(&self, i: Input) {
        println!("INPUT {i:?}");
    }
    fn set_clipboard(&self, text: &str) {
        println!("CLIPBOARD {text:?}");
        *self.copied.lock().unwrap() = Some(text.into());
    }
    fn watch_clipboard(&self, s: &Session) {
        // Something is copied on the PC two seconds in.
        std::thread::sleep(Duration::from_secs(2));
        s.out.urgent(net::both::CLIPBOARD, "copied on the PC: é\nsecond line".into());
        while s.live() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn sound(&self, s: &Session) {
        let mut said = false;
        while s.live() {
            let on = s.audio.load(Relaxed);
            if on != said {
                println!("SOUND {on}");
                said = on;
            }
            if on {
                s.out.urgent(net::to_viewer::AUDIO, vec![0; 1920]);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn log(&self, text: &str) {
        println!("{text}");
    }
    fn connected(&self, name: Option<&str>) {
        println!("CONNECTED {name:?}");
    }
    fn received(&self, file: &Path) {
        println!("RECEIVED {}", file.display());
    }
}

pub fn demo_host(busy: bool) -> Result<()> {
    let l = TcpListener::bind(("0.0.0.0", net::host_port()))?;
    std::thread::spawn(net::answer_discovery);
    println!("READY");
    stream::serve(l, Door::new(Box::new(Printed)), Arc::new(Demo { busy: AtomicBool::new(busy), ..Default::default() }))
}
