//! Screen capture through DXGI Desktop Duplication.
use crate::codec::{Frame, Rect, TILE};
use crate::stream::{Got, Screen, Shape, Shot, Source};
use anyhow::{Context, Result};
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::Devices::Display::*;
use windows::core::{BOOL, Interface};

fn outputs() -> Result<Vec<(Screen, IDXGIAdapter1, IDXGIOutput1)>> {
    let mut all = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            a += 1;
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                o += 1;
                let d = output.GetDesc()?;
                if !d.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = d.DesktopCoordinates;
                all.push((
                    Screen {
                        id: String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').into(),
                        name: String::new(),
                        // Windows puts the main screen at the origin.
                        is_main: (r.left, r.top) == (0, 0),
                        x: r.left,
                        y: r.top,
                        w: (r.right - r.left) as usize,
                        h: (r.bottom - r.top) as usize,
                    },
                    adapter.clone(),
                    output.cast()?,
                ));
            }
        }
    }
    Ok(all)
}

pub fn screens() -> Result<Vec<Screen>> {
    let names = monitor_names();
    Ok(outputs()?
        .into_iter()
        .map(|(s, ..)| Screen { name: names.iter().find(|(id, _)| *id == s.id).map(|n| n.1.clone()).unwrap_or_default(), ..s })
        .collect())
}

/// Windows' name for each output, with the name its monitor reports.
fn monitor_names() -> Vec<(String, String)> {
    let text = |t: &[u16]| String::from_utf16_lossy(&t[..t.iter().position(|&c| c == 0).unwrap_or(t.len())]);
    unsafe {
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return vec![];
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
            return vec![];
        }
        paths[..np as usize]
            .iter()
            .filter_map(|p| {
                let mut s = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                s.header = DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, size: size_of_val(&s) as u32, adapterId: p.sourceInfo.adapterId, id: p.sourceInfo.id };
                let mut t = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
                t.header = DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, size: size_of_val(&t) as u32, adapterId: p.targetInfo.adapterId, id: p.targetInfo.id };
                let ok = DisplayConfigGetDeviceInfo(&mut s.header) == 0 && DisplayConfigGetDeviceInfo(&mut t.header) == 0;
                ok.then(|| (text(&s.viewGdiDeviceName), text(&t.monitorFriendlyDeviceName)))
            })
            .collect()
    }
}

pub fn layout() -> Vec<[i32; 4]> {
    unsafe extern "system" fn each(_: HMONITOR, _: HDC, r: *mut RECT, to: LPARAM) -> BOOL {
        unsafe {
            let r = &*r;
            (*(to.0 as *mut Vec<[i32; 4]>)).push([r.left, r.top, r.right, r.bottom]);
        }
        true.into()
    }
    let mut all: Vec<[i32; 4]> = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut all as isize)) };
    all
}

/// Screens stand upright in the desktop, but a turned one is captured the way its panel lies.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Turn {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Turn {
    /// Where a captured pixel belongs on a desktop screen of `w` by `h`.
    fn place(self, x: usize, y: usize, w: usize, h: usize) -> (usize, usize) {
        match self {
            Turn::None => (x, y),
            Turn::Quarter => (w - 1 - y, x),
            Turn::Half => (w - 1 - x, h - 1 - y),
            Turn::ThreeQuarters => (y, h - 1 - x),
        }
    }
}

/// Copies the changed tiles of a turned capture upright into the shot.
fn turn(raw: &Frame, changed: &mut [bool], t: Turn, shot: &mut Shot) {
    let (w, h, cols) = (shot.cur.w, shot.cur.h, shot.cur.cols());
    for i in 0..changed.len() {
        if !std::mem::take(&mut changed[i]) {
            continue;
        }
        let r = raw.tile_rect(i);
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let (dx, dy) = t.place(x, y, w, h);
                shot.cur.px[dy * w + dx] = raw.px[y * raw.w + x];
                shot.changed[dy / TILE * cols + dx / TILE] = true;
            }
        }
    }
}

pub struct Capture {
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    shot: Shot,
    /// The picture as captured, for turned screens only.
    raw: Option<(Turn, Frame, Vec<bool>)>,
    fresh: bool,
}

impl Capture {
    pub fn open(s: &Screen) -> Result<Self> {
        let (now, adapter, output) = outputs()?.into_iter().find(|(o, ..)| o.id == s.id).context("this screen is gone")?;
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
            let (device, ctx) = (device.context("no device")?, ctx.context("no context")?);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                go_first(windows::Win32::System::Threading::GetCurrentProcess());
            });
            if let Ok(d) = device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>() {
                let _ = d.SetGPUThreadPriority(7);
            }
            let dup = output.DuplicateOutput(&device).context("Windows refused to capture this screen")?;
            let t = match dup.GetDesc().Rotation {
                DXGI_MODE_ROTATION_ROTATE90 => Turn::Quarter,
                DXGI_MODE_ROTATION_ROTATE180 => Turn::Half,
                DXGI_MODE_ROTATION_ROTATE270 => Turn::ThreeQuarters,
                _ => Turn::None,
            };
            let (w, h) = if matches!(t, Turn::Quarter | Turn::ThreeQuarters) { (now.h, now.w) } else { (now.w, now.h) };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            Ok(Capture { ctx, dup, staging: staging.context("no texture")?, shot: Shot::new(now.w, now.h), raw: (t != Turn::None).then(|| (t, Frame::new(w, h), vec![false; Frame::new(w, h).tiles()])), fresh: true })
        }
    }
}

impl Source for Capture {
    fn shot(&mut self) -> &mut Shot {
        &mut self.shot
    }

    fn next(&mut self, wait_ms: u32) -> Result<Got> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            match self.dup.AcquireNextFrame(wait_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Got::Nothing),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => return Ok(Got::Lost),
                Err(e) => return Err(e.into()),
            }
            let r = self.read(&info, res);
            let _ = self.dup.ReleaseFrame();
            r.map(|()| Got::Update)
        }
    }
}

impl Capture {
    unsafe fn read(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, res: Option<IDXGIResource>) -> Result<()> {
        unsafe {
            if info.LastMouseUpdateTime != 0 {
                self.shot.pointer.visible = info.PointerPosition.Visible.as_bool();
                if self.shot.pointer.visible {
                    self.shot.pointer.x = info.PointerPosition.Position.x;
                    self.shot.pointer.y = info.PointerPosition.Position.y;
                }
            }
            if info.PointerShapeBufferSize > 0 {
                let mut buf = vec![0u8; info.PointerShapeBufferSize as usize];
                let (mut need, mut si) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
                self.dup.GetFramePointerShape(buf.len() as u32, buf.as_mut_ptr().cast(), &mut need, &mut si)?;
                let s = shape(&buf, &si);
                if s != self.shot.pointer.shape {
                    self.shot.pointer.shape = s;
                    self.shot.shape_changed = true;
                }
            }
            if info.LastPresentTime == 0 {
                return Ok(());
            }
            let (cur, changed) = match &mut self.raw {
                Some((_, f, c)) => (f, c),
                None => (&mut self.shot.cur, &mut self.shot.changed),
            };
            let mut rects: Vec<RECT> = Vec::new();
            if self.fresh {
                rects.push(RECT { left: 0, top: 0, right: cur.w as i32, bottom: cur.h as i32 });
                self.fresh = false;
                self.shot.ready = true;
            } else if info.TotalMetadataBufferSize > 0 {
                let cap = info.TotalMetadataBufferSize as usize;
                let mut need = 0u32;
                let mut moves = vec![DXGI_OUTDUPL_MOVE_RECT::default(); cap / size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1];
                self.dup.GetFrameMoveRects((moves.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32, moves.as_mut_ptr(), &mut need)?;
                rects.extend(moves[..need as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>()].iter().map(|m| m.DestinationRect));
                let mut dirty = vec![RECT::default(); cap / size_of::<RECT>() + 1];
                self.dup.GetFrameDirtyRects((dirty.len() * size_of::<RECT>()) as u32, dirty.as_mut_ptr(), &mut need)?;
                rects.extend_from_slice(&dirty[..need as usize / size_of::<RECT>()]);
            }
            if rects.is_empty() {
                return Ok(());
            }
            let tex: ID3D11Texture2D = res.context("no frame")?.cast()?;
            // Whole tiles are copied, so each is compared and stored once.
            let cols = cur.cols();
            let mut touched = vec![false; cur.tiles()];
            for r in &rects {
                let (x0, y0) = (r.left.max(0) as usize / TILE, r.top.max(0) as usize / TILE);
                let (x1, y1) = ((r.right.max(0) as usize).min(cur.w).div_ceil(TILE), (r.bottom.max(0) as usize).min(cur.h).div_ceil(TILE));
                for y in y0..y1 {
                    touched[y * cols + x0..y * cols + x1.max(x0)].fill(true);
                }
            }
            let mut runs: Vec<(usize, Rect)> = Vec::new();
            for y in 0..cur.rows() {
                let mut x = 0;
                while x < cols {
                    let first = y * cols + x;
                    let n = touched[first..(y + 1) * cols].iter().take_while(|&&t| t).count();
                    if n > 0 {
                        let (a, b) = (cur.tile_rect(first), cur.tile_rect(first + n - 1));
                        runs.push((first, Rect { w: b.x + b.w - a.x, ..a }));
                    }
                    x += n + 1;
                }
            }
            for (_, r) in &runs {
                let b = D3D11_BOX { left: r.x as u32, top: r.y as u32, front: 0, right: (r.x + r.w) as u32, bottom: (r.y + r.h) as u32, back: 1 };
                self.ctx.CopySubresourceRegion(&self.staging, 0, r.x as u32, r.y as u32, 0, &tex, 0, Some(&b));
            }
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            for (first, r) in &runs {
                for y in r.y..r.y + r.h {
                    let src = std::slice::from_raw_parts(map.pData.cast::<u8>().add(y * map.RowPitch as usize).cast::<u32>().add(r.x), r.w);
                    let dst = &mut cur.px[y * cur.w + r.x..][..r.w];
                    for (k, (d, s)) in dst.chunks_mut(TILE).zip(src.chunks(TILE)).enumerate() {
                        let mut diff = 0;
                        for (d, s) in d.iter_mut().zip(s) {
                            let s = s & 0xff_ffff;
                            diff |= *d ^ s;
                            *d = s;
                        }
                        changed[first + k] |= diff != 0;
                    }
                }
            }
            self.ctx.Unmap(&self.staging, 0);
            if let Some((t, f, c)) = &mut self.raw {
                turn(f, c, *t, &mut self.shot);
            }
            Ok(())
        }
    }
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: windows::Win32::Foundation::HANDLE, class: i32) -> i32;
}

/// Lets a program's work on the graphics card and the processor go before that of others. It is little,
/// but would otherwise wait for a game or a video on another screen to finish each of its pictures.
/// What Windows grants depends on who asks.
pub fn go_first(process: windows::Win32::Foundation::HANDLE) -> (bool, bool) {
    use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, SetPriorityClass};
    const HIGH: i32 = 4;
    unsafe { (SetPriorityClass(process, ABOVE_NORMAL_PRIORITY_CLASS).is_ok(), D3DKMTSetProcessSchedulingPriorityClass(process, HIGH) >= 0) }
}

/// How long fetching and packing a picture takes, alone and next to a busy program, for a few seconds.
#[cfg(feature = "dev")]
pub fn measure(args: &[&str]) -> Result<()> {
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    let (_, adapter, _) = outputs()?.into_iter().next().context("no screen")?;
    let (mut device, mut ctx) = (None, None);
    let texture = |d: &ID3D11Device, w: u32, h: u32, staging: bool| -> Result<ID3D11Texture2D> {
        let mut t = None;
        let (usage, cpu) = if staging { (D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32) } else { (D3D11_USAGE_DEFAULT, 0) };
        let desc = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: usage, CPUAccessFlags: cpu, ..Default::default() };
        unsafe { d.CreateTexture2D(&desc, None, Some(&mut t))? };
        t.context("no texture")
    };
    unsafe {
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
        let (device, ctx) = (device.context("no device")?, ctx.context("no context")?);
        if args.get(1) == Some(&"load") {
            // Like a game: always a few pictures ahead of the card, and busy on every core.
            let end = Instant::now() + Duration::from_millis(2300);
            for _ in 0..if args.contains(&"card") { 0 } else { std::thread::available_parallelism()?.get() } {
                std::thread::spawn(|| loop {
                    std::hint::spin_loop()
                });
            }
            let (a, b, small, read) = (texture(&device, 4096, 4096, false)?, texture(&device, 4096, 4096, false)?, texture(&device, 64, 64, false)?, [(); 3].map(|_| texture(&device, 64, 64, true)));
            let read = read.into_iter().collect::<Result<Vec<_>>>()?;
            let mut n = 0;
            while Instant::now() < end {
                for _ in 0..12 {
                    ctx.CopyResource(&a, &b);
                    ctx.Flush();
                }
                ctx.CopyResource(&read[n % 3], &small);
                ctx.Flush();
                n += 1;
                if n >= 3 {
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    ctx.Map(&read[n % 3], 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                    ctx.Unmap(&read[n % 3], 0);
                }
            }
            println!("      (the load drew {n} pictures)");
            std::process::exit(0);
        }
        let (from, to) = (texture(&device, 1920, 1200, false)?, texture(&device, 1920, 1200, true)?);
        let mut f = Frame::new(1920, 1200);
        for (i, p) in f.px.iter_mut().enumerate() {
            *p = if i / 1920 % 20 < 12 && i % 9 < 4 { 0x202020 } else { 0xf4f4f4 };
        }
        for (what, load, first) in [("alone", false, false), ("busy, as it is now", true, false), ("busy, going first", true, true)] {
            if first {
                let r = go_first(windows::Win32::System::Threading::GetCurrentProcess());
                println!("allowed: processor {}, graphics card {}, its own queue {:?}", r.0, r.1, device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7).is_ok());
            }
            let other = if load { Some(std::process::Command::new(std::env::current_exe()?).args(["measure", "load"]).args(&args[1..]).spawn()?) } else { None };
            std::thread::sleep(Duration::from_millis(600));
            let (mut fetch, mut pack) = (vec![], vec![]);
            let end = Instant::now() + Duration::from_millis(1400);
            while Instant::now() < end {
                let t = Instant::now();
                ctx.CopyResource(&to, &from);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&to, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                ctx.Unmap(&to, 0);
                fetch.push(t.elapsed().as_secs_f64() * 1e3);
                let t = Instant::now();
                crate::stream::pack_all(&f);
                pack.push(t.elapsed().as_secs_f64() * 1e3);
                std::thread::sleep(Duration::from_millis(8));
            }
            for (n, v) in [("fetch", &mut fetch), ("pack", &mut pack)] {
                v.sort_by(f64::total_cmp);
                println!("{what:>20}: {n:5} middle {:5.1} ms, slow {:5.1} ms, worst {:5.1} ms ({})", v[v.len() / 2], v[v.len() * 95 / 100], v[v.len() - 1], v.len());
            }
            if let Some(mut o) = other {
                o.wait()?;
            }
        }
    }
    Ok(())
}

fn shape(buf: &[u8], si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> Shape {
    let (w, pitch) = (si.Width as usize, si.Pitch as usize);
    let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let masked = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
    let h = if mono { si.Height as usize / 2 } else { si.Height as usize };
    let mut px = vec![0u32; w * h];
    for y in 0..h {
        for x in 0..w {
            px[y * w + x] = if mono {
                let bit = |row: usize| buf[row * pitch + x / 8] >> (7 - x % 8) & 1;
                match (bit(y), bit(y + h)) {
                    (0, 0) => 0xff00_0000,
                    (0, _) => 0xffff_ffff,
                    (_, 0) => 0,
                    _ => 0xff80_8080, // "invert the screen": shown as grey
                }
            } else {
                let p = u32::from_le_bytes(buf[y * pitch + x * 4..][..4].try_into().unwrap());
                match (masked, p >> 24) {
                    (false, _) => p,
                    (true, 0) => p | 0xff00_0000,
                    (true, _) if p & 0xff_ffff == 0 => 0,
                    _ => 0xff80_8080,
                }
            };
        }
    }
    Shape { w, h, hot_x: si.HotSpot.x, hot_y: si.HotSpot.y, px }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turned_screens_come_out_upright() {
        // A 2 by 3 desktop screen, read off a 3 by 2 panel.
        let upright = [1, 2, 3, 4, 5, 6];
        for (t, w, raw) in [(Turn::Quarter, 3, [2, 4, 6, 1, 3, 5]), (Turn::Half, 2, [6, 5, 4, 3, 2, 1]), (Turn::ThreeQuarters, 3, [5, 3, 1, 6, 4, 2])] {
            let mut s = Shot::new(2, 3);
            turn(&Frame { w, h: 6 / w, px: raw.to_vec() }, &mut [true], t, &mut s);
            assert_eq!(s.cur.px, upright, "{t:?}");
        }
    }
}