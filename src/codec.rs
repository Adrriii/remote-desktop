//! Screen-tuned codec. The screen is a grid of 64x64 tiles; only changed tiles are sent.
//! Everything is pixel-exact except JPEG runs, which the host uses for heavy motion and
//! replaces with exact pixels as soon as the area settles or the link has room.
use anyhow::{Result, bail, ensure};

pub const TILE: usize = 64;

/// Pixels are 0x00RRGGBB, row-major, no padding.
#[derive(Clone)]
pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
}

impl Frame {
    pub fn new(w: usize, h: usize) -> Self {
        Frame { w, h, px: vec![0; w * h] }
    }
    pub fn cols(&self) -> usize {
        self.w.div_ceil(TILE)
    }
    pub fn rows(&self) -> usize {
        self.h.div_ceil(TILE)
    }
    pub fn tiles(&self) -> usize {
        self.cols() * self.rows()
    }
    /// x, y, width, height of a tile in pixels.
    pub fn tile_rect(&self, i: usize) -> Rect {
        let (x, y) = (i % self.cols() * TILE, i / self.cols() * TILE);
        Rect { x, y, w: TILE.min(self.w - x), h: TILE.min(self.h - y) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

const EXACT: u8 = 0;
const JPEG: u8 = 1;
/// As exact as `EXACT`, but smaller and slower to make: for connections over the internet.
const SMALL: u8 = 2;

const SOLID: u8 = 0;
const PALETTE: u8 = 1;
const RGB_LEFT: u8 = 2;
const RGB_UP: u8 = 3;

fn index_bits(colors: usize) -> usize {
    match colors {
        0..=2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        _ => 8,
    }
}

/// Up to 256 distinct colours of a tile with the index of each pixel, or None if there are more.
fn palettize(f: &Frame, r: Rect, idx: &mut Vec<u8>) -> Option<Vec<u32>> {
    let mut table = [(u32::MAX, 0u8); 1024];
    let mut colors: Vec<u32> = Vec::with_capacity(32);
    idx.clear();
    let (mut last, mut last_i) = (u32::MAX, 0u8);
    for y in r.y..r.y + r.h {
        for &p in &f.px[y * f.w + r.x..][..r.w] {
            if p != last {
                let mut s = (p.wrapping_mul(0x9E37_79B1) >> 22) as usize;
                loop {
                    if table[s].0 == p {
                        break;
                    }
                    if table[s].0 == u32::MAX {
                        if colors.len() == 256 {
                            return None;
                        }
                        table[s] = (p, colors.len() as u8);
                        colors.push(p);
                        break;
                    }
                    s = (s + 1) & 1023;
                }
                last = p;
                last_i = table[s].1;
            }
            idx.push(last_i);
        }
    }
    Some(colors)
}

/// True when a tile has too many colours to be text or interface, so JPEG may stand in for it.
pub fn is_photo(f: &Frame, i: usize) -> bool {
    palettize(f, f.tile_rect(i), &mut Vec::with_capacity(TILE * TILE)).is_none()
}

fn put_tile(f: &Frame, i: usize, idx: &mut Vec<u8>, out: &mut Vec<u8>) {
    let r = f.tile_rect(i);
    out.extend_from_slice(&(i as u16).to_le_bytes());
    if let Some(colors) = palettize(f, r, idx) {
        if colors.len() == 1 {
            out.push(SOLID);
            out.extend_from_slice(&colors[0].to_le_bytes()[..3]);
            return;
        }
        out.push(PALETTE);
        out.push((colors.len() - 1) as u8);
        for c in &colors {
            out.extend_from_slice(&c.to_le_bytes()[..3]);
        }
        let bits = index_bits(colors.len());
        let per = 8 / bits;
        for chunk in idx.chunks(per) {
            out.push(chunk.iter().enumerate().fold(0, |b, (k, &v)| b | v << (k * bits)));
        }
        return;
    }
    // Many colours: predict from the left or upper neighbour, green subtracted from red and blue.
    let n = r.w * r.h;
    let mut sg = [[0u8; TILE * TILE]; 3];
    for y in 0..r.h {
        for (x, &p) in f.px[(r.y + y) * f.w + r.x..][..r.w].iter().enumerate() {
            let [b, g, red, _] = p.to_le_bytes();
            let k = y * r.w + x;
            sg[0][k] = b.wrapping_sub(g);
            sg[1][k] = g;
            sg[2][k] = red.wrapping_sub(g);
        }
    }
    let cost = |d: usize| -> u32 { (d..n).map(|k| (sg[1][k].wrapping_sub(sg[1][k - d]) as i8).unsigned_abs() as u32).sum() };
    let (tag, d) = if cost(1) < cost(r.w) { (RGB_LEFT, 1) } else { (RGB_UP, r.w) };
    out.push(tag);
    for plane in &sg {
        out.extend_from_slice(&plane[..d]);
        out.extend((d..n).map(|k| plane[k].wrapping_sub(plane[k - d])));
    }
}

/// Encodes tiles exactly; `small` spends more time to send less.
pub fn encode_exact(f: &Frame, tiles: &[usize], small: bool) -> Vec<u8> {
    let mut raw = Vec::with_capacity(tiles.len() * 4096);
    let mut idx = Vec::with_capacity(TILE * TILE);
    for &t in tiles {
        put_tile(f, t, &mut idx, &mut raw);
    }
    if small {
        let mut out = vec![SMALL];
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend(zstd::bulk::compress(&raw, 3).expect("memory"));
        return out;
    }
    let mut out = vec![0; 5 + lz4_flex::block::get_maximum_output_size(raw.len())];
    out[0] = EXACT;
    out[1..5].copy_from_slice(&(raw.len() as u32).to_le_bytes());
    let n = lz4_flex::block::compress_into(&raw, &mut out[5..]).expect("output is large enough");
    out.truncate(5 + n);
    out
}

/// Encodes `count` horizontally adjacent tiles as one JPEG with full colour resolution.
pub fn encode_jpeg(f: &Frame, first: usize, count: usize, quality: u8) -> Result<Vec<u8>> {
    let a = f.tile_rect(first);
    let b = f.tile_rect(first + count - 1);
    let w = b.x + b.w - a.x;
    let mut rgb = Vec::with_capacity(w * a.h * 3);
    for y in a.y..a.y + a.h {
        for &p in &f.px[y * f.w + a.x..][..w] {
            let [b, g, r, _] = p.to_le_bytes();
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let mut out = vec![JPEG];
    out.extend_from_slice(&(first as u16).to_le_bytes());
    out.push(count as u8);
    let mut e = jpeg_encoder::Encoder::new(&mut out, quality);
    e.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
    e.encode(&rgb, w as u16, a.h as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok(out)
}

/// A frame several threads may write to at once. Groups in one update never share a tile.
#[derive(Clone, Copy)]
pub struct Canvas {
    px: *mut u32,
    w: usize,
    h: usize,
}
unsafe impl Send for Canvas {}
unsafe impl Sync for Canvas {}

impl Canvas {
    pub fn new(f: &mut Frame) -> Self {
        Canvas { px: f.px.as_mut_ptr(), w: f.w, h: f.h }
    }
    fn rect(&self, i: usize) -> Result<Rect> {
        let cols = self.w.div_ceil(TILE);
        ensure!(i < cols * self.h.div_ceil(TILE), "tile outside the screen");
        let (x, y) = (i % cols * TILE, i / cols * TILE);
        Ok(Rect { x, y, w: TILE.min(self.w - x), h: TILE.min(self.h - y) })
    }
    /// Row `y` of `r`. `r` must come from `rect`, which keeps it inside the frame.
    #[allow(clippy::mut_from_ref)]
    fn row(&self, r: Rect, y: usize) -> &mut [u32] {
        assert!(r.x + r.w <= self.w && r.y + y < self.h);
        unsafe { std::slice::from_raw_parts_mut(self.px.add((r.y + y) * self.w + r.x), r.w) }
    }
}

fn take<'a>(d: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(d.len() >= n, "truncated tile data");
    let (a, b) = d.split_at(n);
    *d = b;
    Ok(a)
}

fn rgb(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], 0])
}

/// Decodes one group into the canvas and reports the areas it changed.
pub fn decode(group: &[u8], c: Canvas) -> Result<Vec<Rect>> {
    let mut d = group;
    match take(&mut d, 1)?[0] {
        kind @ (EXACT | SMALL) => {
            let n = u32::from_le_bytes(take(&mut d, 4)?.try_into()?) as usize;
            ensure!(n <= 64 << 20, "tile group too large");
            let raw = if kind == SMALL { zstd::bulk::decompress(d, n)? } else { lz4_flex::block::decompress(d, n)? };
            let mut d = &raw[..];
            let mut rects = Vec::new();
            while !d.is_empty() {
                let r = c.rect(u16::from_le_bytes(take(&mut d, 2)?.try_into()?) as usize)?;
                get_tile(&mut d, r, c)?;
                rects.push(r);
            }
            Ok(rects)
        }
        JPEG => {
            let first = u16::from_le_bytes(take(&mut d, 2)?.try_into()?) as usize;
            let count = take(&mut d, 1)?[0] as usize;
            ensure!(count > 0, "empty JPEG run");
            let (a, b) = (c.rect(first)?, c.rect(first + count - 1)?);
            ensure!(a.y == b.y, "JPEG run crosses rows");
            let r = Rect { w: b.x + b.w - a.x, ..a };
            let opts = zune_jpeg::zune_core::options::DecoderOptions::default().jpeg_set_out_colorspace(zune_jpeg::zune_core::colorspace::ColorSpace::RGB);
            let mut dec = zune_jpeg::JpegDecoder::new_with_options(zune_jpeg::zune_core::bytestream::ZCursor::new(d), opts);
            let px = dec.decode().map_err(|e| anyhow::anyhow!("JPEG: {e:?}"))?;
            ensure!(px.len() == r.w * r.h * 3, "JPEG has the wrong size");
            for y in 0..r.h {
                for (o, p) in c.row(r, y).iter_mut().zip(px[y * r.w * 3..].chunks_exact(3)) {
                    *o = u32::from_le_bytes([p[2], p[1], p[0], 0]);
                }
            }
            Ok(vec![r])
        }
        t => bail!("unknown group type {t}"),
    }
}

fn get_tile(d: &mut &[u8], r: Rect, c: Canvas) -> Result<()> {
    let n = r.w * r.h;
    match take(d, 1)?[0] {
        SOLID => {
            let p = rgb(take(d, 3)?);
            for y in 0..r.h {
                c.row(r, y).fill(p);
            }
        }
        PALETTE => {
            let colors = take(d, 1)?[0] as usize + 1;
            let mut pal = [0u32; 256];
            for (o, p) in pal.iter_mut().zip(take(d, colors * 3)?.chunks_exact(3)) {
                *o = rgb(p);
            }
            let bits = index_bits(colors);
            let per = 8 / bits;
            let mask = ((1u16 << bits) - 1) as u8;
            let data = take(d, n.div_ceil(per))?;
            for y in 0..r.h {
                for (x, o) in c.row(r, y).iter_mut().enumerate() {
                    let k = y * r.w + x;
                    *o = pal[(data[k / per] >> (k % per * bits) & mask) as usize];
                }
            }
        }
        t @ (RGB_LEFT | RGB_UP) => {
            let step = if t == RGB_LEFT { 1 } else { r.w };
            let mut p = take(d, n * 3)?.to_vec();
            for plane in p.chunks_exact_mut(n) {
                for k in step..n {
                    plane[k] = plane[k].wrapping_add(plane[k - step]);
                }
            }
            for y in 0..r.h {
                for (x, o) in c.row(r, y).iter_mut().enumerate() {
                    let k = y * r.w + x;
                    let g = p[n + k];
                    *o = u32::from_le_bytes([p[k].wrapping_add(g), g, p[2 * n + k].wrapping_add(g), 0]);
                }
            }
        }
        t => bail!("unknown tile type {t}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(kind: usize, w: usize, h: usize) -> Frame {
        let mut f = Frame::new(w, h);
        let mut s = 12345u32;
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                f.px[y * w + x] = match kind {
                    0 => 0x1e1e1e,
                    1 => [0x1e1e1e, 0xd4d4d4][(s >> 30 == 0) as usize],
                    2 => 0x010203 * (s >> 24 & 15),
                    3 => 0x000100 * (s >> 24),
                    4 => (x as u32 & 255) << 16 | (y as u32 & 255) << 8 | (x + y) as u32 & 255,
                    _ => s & 0xffffff,
                };
            }
        }
        f
    }

    #[test]
    fn exact_is_pixel_exact() {
        for kind in 0..6 {
            for (w, h) in [(1920, 1200), (1366, 768), (65, 1), (64, 64)] {
                let f = scene(kind, w, h);
                let all: Vec<_> = (0..f.tiles()).collect();
                let mut out = Frame::new(w, h);
                let c = Canvas::new(&mut out);
                for small in [false, true] {
                    c.row(Rect { x: 0, y: 0, w, h: 1 }, 0).fill(1);
                    for g in all.chunks(16) {
                        assert_eq!(decode(&encode_exact(&f, g, small), c).unwrap().len(), g.len());
                    }
                    assert!(out.px == f.px, "scene {kind} at {w}x{h}");
                }
            }
        }
    }

    #[test]
    fn jpeg_is_close() {
        let f = scene(4, 1366, 768);
        let mut out = Frame::new(f.w, f.h);
        let c = Canvas::new(&mut out);
        for row in 0..f.rows() {
            decode(&encode_jpeg(&f, row * f.cols(), f.cols(), 90).unwrap(), c).unwrap();
        }
        let err: u64 = f.px.iter().zip(&out.px).map(|(a, b)| (0..3).map(|s| ((a >> (s * 8) & 255) as i64 - (b >> (s * 8) & 255) as i64).unsigned_abs()).sum::<u64>()).sum();
        assert!(err as f64 / (f.px.len() * 3) as f64 <= 8.0, "mean error {}", err as f64 / (f.px.len() * 3) as f64);
    }

    #[test]
    fn damaged_data_is_an_error_not_a_crash() {
        let f = scene(5, 640, 400);
        let mut out = Frame::new(f.w, f.h);
        let c = Canvas::new(&mut out);
        let good = [encode_exact(&f, &[0, 1, 2], false), encode_exact(&scene(2, 640, 400), &[3, 4], false), encode_exact(&f, &[0, 1], true), encode_jpeg(&f, 0, 3, 80).unwrap()];
        let mut s = 7u32;
        for g in &good {
            for _ in 0..500 {
                let mut bad = g.clone();
                for _ in 0..3 {
                    s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                    let k = (s >> 8) as usize % bad.len();
                    bad[k] = s as u8;
                }
                bad.truncate((s >> 4) as usize % bad.len() + 1);
                let _ = decode(&bad, c);
            }
        }
    }
}
