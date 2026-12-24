//! How the app and the part of it that runs as the system talk to each other on one computer: questions
//! and answers, and in them screens, pictures and input.
use crate::stream::{Got, Input, Screen, Shape, Shot};
use anyhow::{Result, ensure};
use std::io::{Read, Write};

const MOST: usize = 256 << 20;

pub fn put(f: &mut impl Write, b: &[u8]) -> Result<()> {
    f.write_all(&(b.len() as u32).to_le_bytes())?;
    Ok(f.write_all(b)?)
}

pub fn get(f: &mut impl Read) -> Result<Vec<u8>> {
    let mut n = [0; 4];
    f.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    ensure!(n <= MOST, "message too large");
    // Grows with what really arrives.
    let mut b = Vec::new();
    f.by_ref().take(n as u64).read_to_end(&mut b)?;
    ensure!(b.len() == n, "cut off");
    Ok(b)
}

/// One question and its answer: 0 and what was asked for, or 1 and why not.
pub fn ask(f: &mut (impl Read + Write), question: &[u8]) -> Result<Vec<u8>> {
    put(f, question)?;
    let mut b = get(f)?;
    ensure!(!b.is_empty(), "no answer");
    let bad = b.remove(0) != 0;
    ensure!(!bad, "{}", String::from_utf8_lossy(&b));
    Ok(b)
}

pub fn answer(f: &mut impl Write, r: Result<Vec<u8>>) -> Result<()> {
    match r {
        Ok(b) => put(f, &[&[0], &b[..]].concat()),
        Err(e) => put(f, &[&[1], format!("{e:#}").as_bytes()].concat()),
    }
}

// ---------------------------------------------------------------- how things are written down

pub const NOTHING: u8 = 0;
pub const UPDATE: u8 = 1;
pub const LOST: u8 = 2;

pub fn write_screen(s: &Screen) -> String {
    format!("{} {} {} {} {}\t{}\t{}\n", s.is_main as u8, s.x, s.y, s.w, s.h, s.id, s.name)
}
pub fn read_screen(l: &str) -> Option<Screen> {
    let mut p = l.splitn(3, '\t');
    let n: Vec<i32> = p.next()?.split(' ').filter_map(|v| v.parse().ok()).collect();
    let [main, x, y, w, h] = n[..] else { return None };
    Some(Screen { is_main: main != 0, x, y, w: w as usize, h: h as usize, id: p.next()?.into(), name: p.next()?.into() })
}

pub fn write_input(i: Input) -> Vec<u8> {
    let (k, a, b) = match i {
        Input::Move(x, y) => (0, x, y),
        Input::Nudge(x, y) => (1, x, y),
        Input::Button(b, d) => (2, b as i32, d as i32),
        Input::Wheel(x, y) => (3, x, y),
        Input::Key(k, d) => (4, k as i32, d as i32),
    };
    [&[b'I', k][..], &a.to_le_bytes(), &b.to_le_bytes()].concat()
}
pub fn read_input(b: &[u8]) -> Option<Input> {
    let n = |i: usize| Some(i32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let (x, y) = (n(1)?, n(5)?);
    Some(match b[0] {
        0 => Input::Move(x, y),
        1 => Input::Nudge(x, y),
        2 => Input::Button(x as u8, y != 0),
        3 => Input::Wheel(x, y),
        4 => Input::Key(x as u16, y != 0),
        _ => return None,
    })
}

fn bytes(px: &[u32]) -> &[u8] {
    // Both sides are the same program on the same computer.
    unsafe { std::slice::from_raw_parts(px.as_ptr().cast(), px.len() * 4) }
}

/// What is new since the last time, which counts as told from now on.
pub fn write_shot(g: Got, s: &mut Shot) -> Vec<u8> {
    let mut o = vec![match g {
        Got::Nothing => NOTHING,
        Got::Update => UPDATE,
        Got::Lost => return vec![LOST],
    }];
    o.extend([s.ready as u8, s.pointer.visible as u8]);
    o.extend(s.pointer.x.to_le_bytes());
    o.extend(s.pointer.y.to_le_bytes());
    let p = &s.pointer.shape;
    let shape = std::mem::take(&mut s.shape_changed) && p.w > 0;
    for v in if shape { [p.w as i32, p.h as i32, p.hot_x, p.hot_y] } else { [0; 4] } {
        o.extend(v.to_le_bytes());
    }
    if shape {
        o.extend(bytes(&p.px));
    }
    if s.ready {
        for i in 0..s.changed.len() {
            if std::mem::take(&mut s.changed[i]) {
                let r = s.cur.tile_rect(i);
                o.extend((i as u32).to_le_bytes());
                for y in r.y..r.y + r.h {
                    o.extend(bytes(&s.cur.px[y * s.cur.w + r.x..][..r.w]));
                }
            }
        }
    }
    o
}

pub fn read_shot(b: &[u8], s: &mut Shot) -> Option<Got> {
    let mut at = 1;
    let mut take = |n: usize| -> Option<&[u8]> {
        at += n;
        b.get(at - n..at)
    };
    let int = |b: &[u8]| i32::from_le_bytes(b.try_into().unwrap());
    let got = match b.first()? {
        &NOTHING => Got::Nothing,
        &UPDATE => Got::Update,
        _ => return Some(Got::Lost),
    };
    s.ready = take(1)?[0] != 0;
    s.pointer.visible = take(1)?[0] != 0;
    (s.pointer.x, s.pointer.y) = (int(take(4)?), int(take(4)?));
    let (w, h, hot_x, hot_y) = (int(take(4)?) as usize, int(take(4)?) as usize, int(take(4)?), int(take(4)?));
    if w > 0 {
        let px = take(w.checked_mul(h)?.checked_mul(4)?)?.chunks_exact(4).map(|p| int(p) as u32).collect();
        s.pointer.shape = Shape { w, h, hot_x, hot_y, px };
        s.shape_changed = true;
    }
    while let Some(i) = take(4) {
        let i = int(i) as usize;
        if i >= s.changed.len() {
            return None;
        }
        let r = s.cur.tile_rect(i);
        for y in r.y..r.y + r.h {
            let row = &mut s.cur.px[y * s.cur.w + r.x..][..r.w];
            for (d, p) in row.iter_mut().zip(take(r.w * 4)?.chunks_exact(4)) {
                *d = int(p) as u32;
            }
        }
        s.changed[i] = true;
    }
    Some(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_survive_the_way() {
        let mut a = Shot::new(150, 70);
        let mut b = Shot::new(150, 70);
        b.changed.fill(false);
        a.cur.px.iter_mut().enumerate().for_each(|(i, p)| *p = i as u32 * 77);
        a.ready = true;
        a.shape_changed = true;
        a.pointer.shape = Shape { w: 2, h: 1, hot_x: 1, hot_y: 0, px: vec![0xff00_0001, 5] };
        (a.pointer.visible, a.pointer.x, a.pointer.y) = (true, -3, 60);
        assert_eq!(read_shot(&write_shot(Got::Update, &mut a), &mut b), Some(Got::Update));
        assert!(b.cur.px == a.cur.px && b.changed.iter().all(|c| *c) && b.ready && b.shape_changed && b.pointer.shape == a.pointer.shape);
        assert_eq!((b.pointer.visible, b.pointer.x, b.pointer.y), (true, -3, 60));
        // After that only what changed.
        b.changed.fill(false);
        a.cur.px[149] = 9;
        a.changed[a.cur.cols() - 1] = true;
        let t = write_shot(Got::Update, &mut a);
        assert!(t.len() < 150 * 70 * 4);
        assert_eq!(read_shot(&t, &mut b), Some(Got::Update));
        assert!(b.cur.px == a.cur.px && b.changed.iter().filter(|c| **c).count() == 1);
        assert_eq!(read_shot(&write_shot(Got::Lost, &mut a), &mut b), Some(Got::Lost));
        assert_eq!(read_shot(&t[..t.len() - 1], &mut b), None);
    }

    #[test]
    fn input_and_screens_survive_the_way() {
        for i in [Input::Move(-5, 70000), Input::Nudge(3, -4), Input::Button(4, true), Input::Wheel(0, -120), Input::Key(1000, false)] {
            assert_eq!(read_input(&write_input(i)[1..]), Some(i));
        }
        let s = Screen { id: r"\\.\DISPLAY1".into(), name: "DELL U2720Q".into(), is_main: true, x: -10, y: 5, w: 3840, h: 2160 };
        let t = read_screen(write_screen(&s).trim_end_matches('\n')).unwrap();
        assert_eq!((t.id, t.name, t.is_main, t.x, t.y, t.w, t.h), (s.id, s.name, true, -10, 5, 3840, 2160));
    }
}
