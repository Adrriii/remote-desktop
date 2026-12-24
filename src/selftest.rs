//! `remote-desktop selftest`: pairs and streams the live screen to a second process on this PC,
//! over the real encrypted protocol. Never touches mouse, keyboard or clipboard.
use crate::client::{Client, Stats};
use crate::net::{self, Door, PinDialog, to_host};
use crate::ui::Stage;
use crate::{host, stream};
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, Write};
use std::net::{IpAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

struct Pipe(mpsc::Sender<String>);
impl PinDialog for Pipe {
    fn show(&self, _: &str, _: IpAddr, pin: &str) {
        let _ = self.0.send(pin.into());
    }
    fn hide(&self) {}
    fn refused(&self) -> bool {
        false
    }
}

pub fn run(secs: u64) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("remote-desktop-test-{}", std::process::id()));
    let (h, v, d) = (dir.join("host"), dir.join("viewer"), dir.join("downloads"));
    for p in [&h, &v, &d] {
        std::fs::create_dir_all(p)?;
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    // Set before any other thread exists.
    unsafe {
        std::env::set_var("REMOTE_DESKTOP_DIR", &h);
        std::env::set_var("REMOTE_DESKTOP_PORT", port.to_string());
    }
    // A slow start makes photo areas go out as JPEG first, so the switch to exact pixels is tested.
    stream::START_RATE.store(3_000_000, std::sync::atomic::Ordering::Relaxed);
    let (tx, pins) = mpsc::channel();
    net::let_in(true);
    std::thread::spawn(move || stream::serve(listener, Door::new(Box::new(Pipe(tx))), Arc::new(host::Pc { control: false })));

    let mut child = Command::new(std::env::current_exe()?)
        .args(["selftest-viewer", &secs.to_string()])
        .env("REMOTE_DESKTOP_DIR", &v)
        .env("REMOTE_DESKTOP_DOWNLOADS", &d)
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("no pipe")?;
    // First a wrong PIN, which must be refused, then the right one.
    let pin = pins.recv_timeout(Duration::from_secs(10)).context("no pairing request")?;
    let wrong = if pin == "000000" { "000001" } else { "000000" };
    writeln!(stdin, "{wrong}\n{pin}")?;

    let sample: Vec<u8> = (0..5_000_003u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    let file = dir.join("sample é.bin");
    std::fs::write(&file, &sample)?;
    std::thread::sleep(Duration::from_secs(2));
    stream::queue_files(&[file.to_string_lossy().into_owned()])?;

    let ok = child.wait()?.success();
    let got = std::fs::read(d.join("sample é.bin")).unwrap_or_default();
    println!("file transfer: {}", if got == sample { "identical" } else { "FAILED" });
    let _ = std::fs::remove_dir_all(&dir);
    ensure!(ok && got == sample, "self-test failed");
    println!("self-test passed");
    Ok(())
}

/// The other process: a viewer without a window.
pub fn viewer(secs: u64) -> Result<()> {
    let (tx, wake) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let c = Client::new(None, Box::new(move || {
        let _ = tx.lock().unwrap().send(());
    }));
    {
        let c = c.clone();
        let host = format!("127.0.0.1:{}", net::host_port());
        std::thread::spawn(move || c.run(Some(host)));
    }
    let mut pins = std::io::stdin().lock().lines();
    let (start, mut first, mut frames, mut asked) = (Instant::now(), None, 0u32, 0);
    let (mut stats, mut said, mut refreshed, mut dropped) = (Stats::default(), Stage::Finding(false), false, false);
    while first.is_none_or(|t: Instant| t.elapsed() < Duration::from_secs(secs)) {
        ensure!(first.is_some() || start.elapsed() < Duration::from_secs(20), "no picture within 20 s; last state: {said:?}");
        let _ = wake.recv_timeout(Duration::from_millis(50));
        let mut v = c.view.lock().unwrap();
        if v.stage != said {
            said = v.stage.clone();
            println!("[{:5.2} s] {said:?}", start.elapsed().as_secs_f64());
            if let Stage::Pin(..) = said {
                asked += 1;
                drop(v);
                // Let the client start waiting before answering.
                std::thread::sleep(Duration::from_millis(50));
                c.enter_pin(pins.next().context("no PIN left")??);
                continue;
            }
        }
        if let Some(id) = v.ack.take() {
            v.damage.clear();
            frames += 1;
            if first.is_none() {
                first = Some(Instant::now());
                println!("[{:5.2} s] first picture, {}x{} of {:?}", start.elapsed().as_secs_f64(), v.frame.w, v.frame.h, v.screens);
            }
            c.out.lock().unwrap().urgent(to_host::ACK, id.to_le_bytes().to_vec());
        }
        if v.stats != stats {
            stats = v.stats;
            println!("  {stats:?}");
        }
        let run = first.map_or(0.0, |t| t.elapsed().as_secs_f64());
        if run > 3.0 && !refreshed {
            refreshed = true;
            println!("-- asking for the whole picture again");
            c.send(to_host::REFRESH, &[]);
        }
        if run > 5.0 && !dropped {
            dropped = true;
            println!("-- cutting the connection");
            c.out.lock().unwrap().close();
        }
    }
    let v = c.view.lock().unwrap();
    println!("{frames} frames; {} picture checks, {} wrong; PIN asked {asked} times", v.checks.0, v.checks.1);
    ensure!(asked == 2, "the wrong PIN was not refused");
    ensure!(v.checks.0 > 0 && v.checks.1 == 0, "the picture was not verified as exact");
    ensure!(v.stage == Stage::Live, "did not reconnect: {:?}", v.stage);
    Ok(())
}
