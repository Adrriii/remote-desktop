//! `sidescreen bench`: measures capture and codec on the live screen. Prints numbers only.
use crate::capture::{Capture, Got, screens};
use crate::codec::*;
use anyhow::Result;
use rayon::prelude::*;
use std::time::{Duration, Instant};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn whole_frame(label: &str, f: &Frame) {
    let all: Vec<usize> = (0..f.tiles()).collect();
    let run = |enc: &(dyn Fn() -> Vec<Vec<u8>> + Sync)| {
        let (mut e, mut d, mut size, mut exact) = (vec![], vec![], 0, false);
        for _ in 0..9 {
            let t = Instant::now();
            let groups = enc();
            e.push(t.elapsed());
            let mut out = Frame::new(f.w, f.h);
            let c = Canvas::new(&mut out);
            let t = Instant::now();
            groups.par_iter().for_each(|g| {
                decode(g, c).unwrap();
            });
            d.push(t.elapsed());
            size = groups.iter().map(Vec::len).sum();
            exact = out.px == f.px;
        }
        e.sort();
        d.sort();
        format!("{:6.0} KB = {:5.1} ms on gigabit, encode {:4.1} ms, decode {:4.1} ms, exact {}", size as f64 / 1024.0, size as f64 / 117_000.0, ms(e[4]), ms(d[4]), exact)
    };
    println!("{label:22} exact: {}", run(&|| all.par_chunks(8).map(|g| encode_exact(f, g)).collect()));
    let rows: Vec<usize> = (0..f.rows()).collect();
    println!("{label:22} jpeg:  {}", run(&|| rows.par_iter().map(|r| encode_jpeg(f, r * f.cols(), f.cols(), 88).unwrap()).collect()));
}

/// Smooth shapes plus sensor-like noise: a stand-in for a full-screen photo or film.
fn photo(w: usize, h: usize) -> Frame {
    let mut f = Frame::new(w, h);
    let mut s = 1u32;
    for y in 0..h {
        for x in 0..w {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            let (fx, fy) = (x as f32 / 97.0, y as f32 / 71.0);
            let v = 128.0 + 60.0 * (fx.sin() * fy.cos()) + 30.0 * (fx * 3.1 + fy * 2.3).sin();
            let n = (s >> 29) as f32 - 3.5;
            let c = |k: f32| (v * k + n).clamp(0.0, 255.0) as u32;
            f.px[y * w + x] = c(1.0) << 16 | c(0.85) << 8 | c(0.7);
        }
    }
    f
}

pub fn run(secs: u64) -> Result<()> {
    for (i, s) in screens()?.iter().enumerate() {
        println!("screen {i}: {}x{} at {},{}{}", s.w, s.h, s.x, s.y, if s.is_virtual { " (virtual)" } else { "" });
    }
    let mut cap = Capture::open(0)?;
    let t = Instant::now();
    while cap.next(500)? != Got::Update && t.elapsed() < Duration::from_secs(5) {}
    println!("first frame after {:.0} ms", ms(t.elapsed()));
    let photos = (0..cap.cur.tiles()).filter(|&i| is_photo(&cap.cur, i)).count();
    println!("live screen: {} tiles, {} photo-like, {} not black", cap.cur.tiles(), photos, (0..cap.cur.tiles()).filter(|&i| { let r = cap.cur.tile_rect(i); (r.y..r.y + r.h).any(|y| cap.cur.px[y * cap.cur.w + r.x..][..r.w].iter().any(|&p| p != 0)) }).count());
    whole_frame("live screen", &cap.cur);
    whole_frame("synthetic photo", &photo(1920, 1200));

    cap.changed.fill(false);
    let (mut frames, mut bytes, mut grab, mut enc) = (0, 0usize, vec![], vec![]);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        let s = Instant::now();
        // A zero wait measures only the work, not the idle time between frames.
        match cap.next(0)? {
            Got::Nothing => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Got::Lost => {
                println!("capture lost");
                break;
            }
            Got::Update => {}
        }
        let took = s.elapsed();
        let dirty: Vec<usize> = (0..cap.changed.len()).filter(|&i| cap.changed[i]).collect();
        if dirty.is_empty() {
            continue;
        }
        grab.push(took);
        let s = Instant::now();
        bytes += dirty.par_chunks(8).map(|g| encode_exact(&cap.cur, g).len()).sum::<usize>();
        enc.push(s.elapsed());
        cap.changed.fill(false);
        frames += 1;
    }
    println!("live for {secs} s: {frames} changed frames, {:.0} KB/s on average", bytes as f64 / 1024.0 / t.elapsed().as_secs_f64());
    for (n, v) in [("capture", &mut grab), ("encode", &mut enc)] {
        v.sort();
        if let Some(max) = v.last() {
            println!("  {n}: median {:.2} ms, 95% {:.2} ms, max {:.2} ms", ms(v[v.len() / 2]), ms(v[v.len() * 95 / 100]), ms(*max));
        }
    }
    Ok(())
}
