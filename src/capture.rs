//! Screen capture through DXGI Desktop Duplication.
use crate::codec::{Frame, Rect, TILE};
use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
use windows::core::{Interface, PCWSTR};

#[derive(Clone, Debug)]
pub struct Screen {
    pub is_virtual: bool,
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
}

fn is_virtual(device: &[u16; 32]) -> bool {
    let mut i = 0;
    let mut d = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    while unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut d, 0) }.as_bool() {
        if d.DeviceName == *device {
            let s = String::from_utf16_lossy(&d.DeviceString);
            return s.contains("Virtual") || s.contains("Indirect");
        }
        i += 1;
    }
    false
}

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
                let r = d.DesktopCoordinates;
                all.push((
                    Screen {
                        is_virtual: is_virtual(&d.DeviceName),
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
    // The virtual screen comes first: it is what the laptop shows by default.
    all.sort_by_key(|(s, ..)| (!s.is_virtual, s.x, s.y));
    Ok(all)
}

pub fn screens() -> Result<Vec<Screen>> {
    Ok(outputs()?.into_iter().map(|(s, ..)| s).collect())
}

/// Pointer image: 0xAARRGGBB, not premultiplied.
#[derive(Clone, Default, PartialEq)]
pub struct Shape {
    pub w: usize,
    pub h: usize,
    pub hot_x: i32,
    pub hot_y: i32,
    pub px: Vec<u32>,
}

#[derive(Clone, Default)]
pub struct Pointer {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub shape: Shape,
}

pub struct Capture {
    pub screen: Screen,
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    /// Latest screen content.
    pub cur: Frame,
    /// Tiles whose content changed since the flag was last cleared.
    pub changed: Vec<bool>,
    pub pointer: Pointer,
    pub shape_changed: bool,
    fresh: bool,
}

#[derive(PartialEq, Debug)]
pub enum Got {
    Nothing,
    Update,
    /// Resolution change, screen removed or secure desktop: open the capture again.
    Lost,
}

impl Capture {
    pub fn open(index: usize) -> Result<Self> {
        let mut all = outputs()?;
        if index >= all.len() {
            bail!("screen {index} is not there");
        }
        let (screen, adapter, output) = all.swap_remove(index);
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
            let (device, ctx) = (device.context("no device")?, ctx.context("no context")?);
            let dup = output.DuplicateOutput(&device).context("Windows refused to capture this screen")?;
            let d = dup.GetDesc();
            if d.Rotation.0 > 1 {
                bail!("rotated screens are not supported");
            }
            let (w, h) = (d.ModeDesc.Width as usize, d.ModeDesc.Height as usize);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let cur = Frame::new(w, h);
            let changed = vec![true; cur.tiles()];
            Ok(Capture { screen, ctx, dup, staging: staging.context("no texture")?, cur, changed, pointer: Pointer::default(), shape_changed: false, fresh: true })
        }
    }

    /// False until the first full picture has arrived.
    pub fn ready(&self) -> bool {
        !self.fresh
    }

    pub fn next(&mut self, wait_ms: u32) -> Result<Got> {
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

    unsafe fn read(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, res: Option<IDXGIResource>) -> Result<()> {
        unsafe {
            if info.LastMouseUpdateTime != 0 {
                self.pointer.visible = info.PointerPosition.Visible.as_bool();
                if self.pointer.visible {
                    self.pointer.x = info.PointerPosition.Position.x;
                    self.pointer.y = info.PointerPosition.Position.y;
                }
            }
            if info.PointerShapeBufferSize > 0 {
                let mut buf = vec![0u8; info.PointerShapeBufferSize as usize];
                let (mut need, mut si) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
                self.dup.GetFramePointerShape(buf.len() as u32, buf.as_mut_ptr().cast(), &mut need, &mut si)?;
                let s = shape(&buf, &si);
                if s != self.pointer.shape {
                    self.pointer.shape = s;
                    self.shape_changed = true;
                }
            }
            if info.LastPresentTime == 0 {
                return Ok(());
            }
            let mut rects: Vec<RECT> = Vec::new();
            if self.fresh {
                rects.push(RECT { left: 0, top: 0, right: self.cur.w as i32, bottom: self.cur.h as i32 });
                self.fresh = false;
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
            let cols = self.cur.cols();
            let mut touched = vec![false; self.cur.tiles()];
            for r in &rects {
                let (x0, y0) = (r.left.max(0) as usize / TILE, r.top.max(0) as usize / TILE);
                let (x1, y1) = ((r.right.max(0) as usize).min(self.cur.w).div_ceil(TILE), (r.bottom.max(0) as usize).min(self.cur.h).div_ceil(TILE));
                for y in y0..y1 {
                    touched[y * cols + x0..y * cols + x1.max(x0)].fill(true);
                }
            }
            let mut runs: Vec<(usize, Rect)> = Vec::new();
            for y in 0..self.cur.rows() {
                let mut x = 0;
                while x < cols {
                    let first = y * cols + x;
                    let n = touched[first..(y + 1) * cols].iter().take_while(|&&t| t).count();
                    if n > 0 {
                        let (a, b) = (self.cur.tile_rect(first), self.cur.tile_rect(first + n - 1));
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
                    let dst = &mut self.cur.px[y * self.cur.w + r.x..][..r.w];
                    for (k, (d, s)) in dst.chunks_mut(TILE).zip(src.chunks(TILE)).enumerate() {
                        let mut diff = 0;
                        for (d, s) in d.iter_mut().zip(s) {
                            let s = s & 0xff_ffff;
                            diff |= *d ^ s;
                            *d = s;
                        }
                        self.changed[first + k] |= diff != 0;
                    }
                }
            }
            self.ctx.Unmap(&self.staging, 0);
            Ok(())
        }
    }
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
