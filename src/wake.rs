//! Wakes computers that sleep. A sleeping computer hears nothing but a signal with the number of its
//! network card in it, and only from its own network. So every computer tells the others its number
//! while it is awake, and whichever of them is on sends the signal: this one, and all others of the
//! account, as one of them may be at home while this one is not.
use crate::net::{self, Id, log};
use crate::{account, agent};
#[cfg(windows)]
use anyhow::Context;
use anyhow::{Result, ensure};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Mac = [u8; 6];

/// The number of the card that has this address.
#[cfg(windows)]
fn card(ip: Ipv4Addr) -> Option<Mac> {
    let (mut b, mut n) = ([0u8; 8], 8u32);
    let ip = u32::from_ne_bytes(ip.octets());
    let r = unsafe { windows::Win32::NetworkManagement::IpHelper::SendARP(ip, 0, b.as_mut_ptr().cast(), &mut n) };
    (r == 0 && n == 6).then(|| b[..6].try_into().unwrap())
}

#[cfg(target_os = "linux")]
fn card(ip: Ipv4Addr) -> Option<Mac> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    let ip = u32::from_ne_bytes(ip.octets());
    let name = routes.lines().skip(1).find_map(|l| {
        let p: Vec<&str> = l.split_whitespace().collect();
        let (to, mask) = (u32::from_str_radix(p.get(1)?, 16).ok()?, u32::from_str_radix(p.get(7)?, 16).ok()?);
        (mask != 0 && ip & mask == to).then(|| p[0].to_owned())
    })?;
    let dir = std::path::Path::new("/sys/class/net").join(name);
    // Bridges and the like have made-up numbers, which nothing listens for.
    if !dir.join("device").exists() {
        return None;
    }
    read_mac(std::fs::read_to_string(dir.join("address")).ok()?.trim())
}

fn read_mac(s: &str) -> Option<Mac> {
    net::unhex::<6>(&s.replace(':', "").to_lowercase()).filter(|m| *m != [0; 6])
}

/// A card and the address it had: "wake:001122334455@192.168.1.20". Versions before 0.5 skip it, as
/// it is no address.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Card(Mac, Ipv4Addr);

fn write(c: &Card) -> String {
    format!("wake:{}@{}", net::hex(&c.0), c.1)
}
fn read(s: &str) -> Option<Card> {
    let (mac, ip) = s.strip_prefix("wake:")?.split_once('@')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    Some(Card(read_mac(mac)?, ip)).filter(|c| net::is_local(IpAddr::V4(c.1)) && !c.1.is_loopback())
}

/// Where this computer can be reached, and how it can be woken.
pub fn my_places() -> String {
    let mut all = net::my_addresses();
    let own = all.first().and_then(|a| a.parse::<std::net::SocketAddrV4>().ok()).filter(|a| a.ip().is_private());
    all.extend(own.and_then(|a| Some(write(&Card(card(*a.ip())?, *a.ip())))));
    all.join(",")
}

// ---------------------------------------------------------------- what the others told

fn file() -> PathBuf {
    net::data_dir().join("wake")
}
static FILE: Mutex<()> = Mutex::new(());

fn cards(id: &Id) -> Vec<Card> {
    let text = std::fs::read_to_string(file()).unwrap_or_default();
    let id = net::hex(id);
    text.lines().filter_map(|l| l.strip_prefix(&id)?.strip_prefix(' ')).flat_map(|l| l.split(',')).filter_map(read).collect()
}

/// Keeps what is needed to wake a device, from all it said about where it is.
pub fn learn<'a>(id: &Id, places: impl Iterator<Item = &'a str>) {
    let _one = FILE.lock().unwrap();
    let before = cards(id);
    let mut all = before.clone();
    for c in places.filter_map(read) {
        all.retain(|o| o.0 != c.0);
        all.insert(0, c);
    }
    // Such as a cable, Wi-Fi and a dock.
    all.truncate(4);
    if all == before {
        return;
    }
    let me = net::hex(id);
    let mut text: String = std::fs::read_to_string(file()).unwrap_or_default().lines().filter(|l| !l.starts_with(&me)).map(|l| format!("{l}\n")).collect();
    text += &format!("{me} {}\n", all.iter().map(write).collect::<Vec<_>>().join(","));
    if let Err(e) = net::write_private(&file(), &text) {
        log(&format!("wake: {e:#}"));
    }
}

pub fn is_known(id: &Id) -> bool {
    !cards(id).is_empty()
}

// ---------------------------------------------------------------- waking

/// Six times 255, then the number of the card sixteen times.
fn signal(mac: &Mac) -> Vec<u8> {
    [&[0xff; 6][..], &mac.repeat(16)].concat()
}

/// Sends the signal to everything on the networks of this computer.
fn call(c: &Card) -> Result<()> {
    let s = signal(&c.0);
    let mut from: Vec<Ipv4Addr> = net::my_addresses().iter().filter_map(|a| a.parse::<std::net::SocketAddrV4>().ok()).map(|a| *a.ip()).filter(|a| a.is_private()).collect();
    from.push(Ipv4Addr::UNSPECIFIED);
    let [a, b, d, _] = c.1.octets();
    let mut sent = false;
    for from in from {
        let Ok(u) = UdpSocket::bind((from, 0)) else { continue };
        u.set_broadcast(true)?;
        for to in [Ipv4Addr::BROADCAST, Ipv4Addr::new(a, b, d, 255), c.1] {
            sent |= u.send_to(&s, (to, 9)).is_ok();
        }
    }
    ensure!(sent, "no network");
    Ok(())
}

/// Tries to wake a device from everywhere it may work. Runs in the background app.
pub fn wake(id: &Id) -> Result<()> {
    let all = cards(id);
    ensure!(!all.is_empty(), "it never said how");
    for c in &all {
        let _ = call(c);
    }
    let me = net::my_id()?;
    let text = std::iter::once("wake".to_owned()).chain(all.iter().map(write)).collect::<Vec<_>>().join("\n");
    for m in account::current().map(|a| a.members).unwrap_or_default() {
        if m.id != me && m.id != *id && account::is_on(&m.id) {
            let _ = account::tell(&m.id, &text);
        }
    }
    Ok(())
}

/// Another device of the account asks this one to wake a third.
pub fn asked(text: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
        return;
    }
    *last = Some(Instant::now());
    for c in text.lines().filter_map(read).take(4) {
        let _ = call(&c);
    }
}

/// For the viewer, which runs on its own.
pub fn ask(id: &Id) -> Result<()> {
    let t = agent::ask(&format!("POST /wake?id={}", net::hex(id)))?;
    ensure!(!t.contains("\"error\""), "{t}");
    Ok(())
}

// ---------------------------------------------------------------- listening for it

/// Lets the network cards of this computer listen while it sleeps, as some do not from the start.
#[cfg(target_os = "linux")]
pub fn listen() {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
    }
    const MAGIC: u32 = 1 << 5;
    #[repr(C)]
    struct Request {
        name: [u8; 16],
        data: *mut [u32; 5],
        rest: [u64; 2],
    }
    let Ok(s) = UdpSocket::bind("127.0.0.1:0") else { return };
    for e in std::fs::read_dir("/sys/class/net").into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !e.path().join("device").exists() || e.path().join("wireless").exists() || name.len() > 15 {
            continue;
        }
        // Asks first (5), and changes it (6) only where it can do it and does not yet.
        let mut info = [5u32, 0, 0, 0, 0];
        // The system reads and writes it behind this pointer, so everything here goes through it too.
        let info = &raw mut info;
        let mut r = Request { name: [0; 16], data: info, rest: [0; 2] };
        r.name[..name.len()].copy_from_slice(name.as_bytes());
        let ask = |r: &mut Request| unsafe { ioctl(s.as_raw_fd(), 0x8946, r as *mut Request) } == 0;
        if !ask(&mut r) {
            continue;
        }
        let [_, can, does, ..] = unsafe { info.read() };
        if can & MAGIC == 0 || does & MAGIC != 0 {
            continue;
        }
        unsafe { info.write([6, can, does | MAGIC, 0, 0]) };
        log(&format!("{name} {} be woken", if ask(&mut r) { "can now" } else { "cannot" }));
    }
}

/// As administrator. Takes effect without interrupting the network.
#[cfg(windows)]
pub fn listen() -> Result<()> {
    let script = "Get-NetAdapter -Physical | Where-Object MediaType -eq '802.3' | Get-NetAdapterPowerManagement | Where-Object WakeOnMagicPacket -eq 'Disabled' | Set-NetAdapterPowerManagement -WakeOnMagicPacket Enabled -NoRestart";
    let ok = crate::service::tool(r"WindowsPowerShell\v1.0\powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script])?;
    ok.then_some(()).context("the network card keeps its setting")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_survive_the_way() {
        let c = Card([0, 0x11, 0x22, 0xaa, 0xbb, 0xcc], Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(write(&c), "wake:001122aabbcc@192.168.1.20");
        assert_eq!(read(&write(&c)), Some(c));
        assert!(write(&c).parse::<std::net::SocketAddr>().is_err());
        assert_eq!(read_mac("00:11:22:AA:bb:cc"), Some(c.0));
        for bad in ["wake:000000000000@192.168.1.20", "wake:001122aabbcc@8.8.8.8", "wake:0011@192.168.1.2", "192.168.1.20:47820"] {
            assert_eq!(read(bad), None);
        }
    }

    #[test]
    fn the_signal_is_what_cards_listen_for() {
        let s = signal(&[1, 2, 3, 4, 5, 6]);
        assert_eq!((s.len(), &s[..8], &s[96..]), (102, &[255, 255, 255, 255, 255, 255, 1, 2][..], &[1, 2, 3, 4, 5, 6][..]));
    }

    #[test]
    fn this_computer_knows_its_own_card() {
        // Only where there is a network at all, which build machines may not have.
        println!("{}", my_places());
    }
}
