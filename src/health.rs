//! Notes on how well a connection runs, so that a hang can be explained afterwards. Only durations and
//! how busy the computers are, never what is shown, typed or running. They stay in a file on the
//! computer that was opened, to which the other one adds what it noticed itself.
use crate::net;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Anything that takes this long is felt, so it is noted right away.
const FELT: Duration = Duration::from_millis(300);
const MOST: u64 = 1 << 20;
pub const EVERY: Duration = Duration::from_secs(60);

pub fn write(text: &str) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let path = net::data_dir().join("health.txt");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MOST) {
        let _ = std::fs::rename(&path, path.with_file_name("health.old.txt"));
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(format!("{now} {text}\n").as_bytes());
    }
}

/// What the other computer wrote, which is not to be trusted with more than one plain line.
pub fn clean(b: &[u8]) -> String {
    String::from_utf8_lossy(b).chars().filter(|c| c.is_ascii_graphic() || *c == ' ').take(300).collect()
}

/// The longest that each step has taken lately.
#[derive(Default)]
pub struct Health(Mutex<Window>);

#[derive(Default)]
struct Window {
    worst: Vec<(&'static str, Duration)>,
    felt: Vec<(&'static str, Duration)>,
    busy: Busy,
    /// Now, and at most.
    load: (u32, u32),
}

impl Health {
    pub fn took(&self, what: &'static str, d: Duration) {
        let mut w = self.0.lock().unwrap();
        keep(&mut w.worst, what, d);
        if d >= FELT {
            keep(&mut w.felt, what, d);
        }
    }
    /// Asked about once a second: what was felt since, if anything was.
    pub fn felt(&self) -> Option<String> {
        let mut w = self.0.lock().unwrap();
        if let Some(p) = w.busy.percent() {
            w.load = (p, w.load.1.max(p));
        }
        let felt = std::mem::take(&mut w.felt);
        (!felt.is_empty()).then(|| format!("slow: {}, processor {} %", list(&felt), w.load.0))
    }
    /// The summary of the time since the last one.
    pub fn summary(&self) -> String {
        let mut w = self.0.lock().unwrap();
        let worst = std::mem::take(&mut w.worst);
        let most = std::mem::replace(&mut w.load.1, 0);
        format!("longest: {}, processor at most {most} %", if worst.is_empty() { "nothing".into() } else { list(&worst) })
    }
}

fn keep(all: &mut Vec<(&'static str, Duration)>, what: &'static str, d: Duration) {
    match all.iter_mut().find(|w| w.0 == what) {
        Some(w) => w.1 = w.1.max(d),
        None => all.push((what, d)),
    }
}

fn list(all: &[(&'static str, Duration)]) -> String {
    all.iter().map(|(w, d)| format!("{w} {} ms", d.as_millis())).collect::<Vec<_>>().join(", ")
}

/// How busy all processors together are.
#[derive(Default)]
struct Busy {
    before: Option<(Instant, u64, u64)>,
}

impl Busy {
    fn percent(&mut self) -> Option<u32> {
        let (idle, all) = times()?;
        let before = self.before.replace((Instant::now(), idle, all))?;
        let (idle, all) = (idle.saturating_sub(before.1), all.saturating_sub(before.2));
        (all > 0).then(|| (100 - (idle * 100 / all).min(100)) as u32)
    }
}

/// Idle time and all time since the start, in whatever unit.
#[cfg(windows)]
fn times() -> Option<(u64, u64)> {
    use windows::Win32::Foundation::FILETIME;
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { windows::Win32::System::Threading::GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()? };
    let n = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    // The kernel's time includes the idle time.
    Some((n(idle), n(kernel) + n(user)))
}
#[cfg(target_os = "linux")]
fn times() -> Option<(u64, u64)> {
    let t = std::fs::read_to_string("/proc/stat").ok()?;
    let n: Vec<u64> = t.lines().next()?.split_whitespace().skip(1).take(8).filter_map(|n| n.parse().ok()).collect();
    Some((n.get(3)? + n.get(4)?, n.iter().sum()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_felt_is_noted_at_once() {
        let (h, ms) = (Health::default(), Duration::from_millis);
        h.took("fetch", ms(20));
        assert_eq!(h.felt(), None);
        h.took("fetch", ms(900));
        h.took("fetch", ms(400));
        h.took("pack", ms(5));
        assert!(h.felt().unwrap().starts_with("slow: fetch 900 ms, processor "));
        assert_eq!(h.felt(), None);
        assert!(h.summary().starts_with("longest: fetch 900 ms, pack 5 ms, processor at most "));
        assert!(h.summary().starts_with("longest: nothing"));
        assert_eq!(clean("a\nb\u{1b}[31m é 5".as_bytes()), "ab[31m  5");
    }

    #[test]
    fn the_load_is_a_percentage() {
        let mut b = Busy::default();
        b.percent();
        std::thread::sleep(Duration::from_millis(300));
        assert!(b.percent().unwrap() <= 100);
    }
}
