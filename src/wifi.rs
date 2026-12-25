//! What the Wi-Fi does during a connection. It explains most gaps, and one cause can be avoided: to save
//! power, a card listens only about ten times a second, and leaves the network now and then to look
//! for others. Neither is wanted while somebody works through it.
//!
//! Notes say how strong and fast the Wi-Fi is and when it changes, never which one it is.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Debug, Default)]
pub struct State {
    /// Only to notice that it is another one.
    ap: [u8; 6],
    mhz: u32,
    /// Signal, from about -30 (next to it) to -90 (hardly anything).
    dbm: i32,
    mbit: u32,
    /// Unknown where the system does not say.
    saving: Option<bool>,
}

impl State {
    fn text(&self) -> String {
        let saving = match self.saving {
            Some(true) => ", saves power",
            _ => "",
        };
        format!("{} MHz, {} dBm, {} Mbit/s{saving}", self.mhz, self.dbm, self.mbit)
    }
}

/// What to note when it was `a` a moment ago and is `b` now.
fn change(a: &Option<State>, b: &Option<State>) -> Option<String> {
    Some(match (a, b) {
        (None, Some(b)) => format!("connected, {}", b.text()),
        (Some(a), None) => format!("disconnected, was {}", a.text()),
        (Some(a), Some(b)) if a.ap != b.ap => format!("other access point, from {} to {}", a.text(), b.text()),
        (Some(a), Some(b)) if a.mhz != b.mhz => format!("other channel, from {} to {} MHz", a.mhz, b.mhz),
        _ => return None,
    })
}

#[derive(Default)]
struct Seen {
    now: Option<State>,
    /// Weakest signal since last asked.
    weakest: i32,
    notes: Vec<(Instant, String)>,
    /// Those handed out lately, and when.
    told: Vec<(Instant, (Instant, String))>,
    /// When it last joined a network.
    joined: Option<Instant>,
}

/// Looks after the Wi-Fi for as long as this is kept. Does nothing on a cable.
pub struct Watch {
    card: Option<os::Card>,
    seen: Arc<Mutex<Seen>>,
}

impl Watch {
    /// For the network that leads to this address.
    pub fn new(to: Option<SocketAddr>) -> Arc<Self> {
        let to = match to.map(|a| a.ip()) {
            Some(IpAddr::V4(a)) if !a.is_loopback() => Some(a),
            _ => None,
        };
        let w = Arc::new(Watch { card: to.and_then(os::Card::towards), seen: Arc::default() });
        if w.card.is_some() {
            let me = Arc::downgrade(&w);
            std::thread::spawn(move || look(&me));
            os::listen(&w);
        }
        w
    }

    /// The one from before, if it still is about the same card, as it knows what happened in between.
    pub fn renewed(before: Option<Arc<Self>>, to: Option<SocketAddr>) -> Arc<Self> {
        let new = Self::new(to);
        before.filter(|b| b.card.is_some() && b.card == new.card).unwrap_or(new)
    }

    #[cfg(target_os = "linux")]
    fn note(&self, text: String) {
        self.seen.lock().unwrap().note(text);
    }

    /// When it last joined a network, once that can be used.
    pub fn back(&self) -> Option<Instant> {
        let at = self.seen.lock().unwrap().joined?;
        self.card.as_ref()?.is_ready().then_some(at)
    }

    /// What happened since the last time.
    pub fn notes(&self) -> Vec<String> {
        let mut s = self.seen.lock().unwrap();
        let all = std::mem::take(&mut s.notes);
        s.told.retain(|t| t.0.elapsed() < Duration::from_secs(6));
        s.told.extend(all.iter().map(|n| (Instant::now(), n.clone())));
        all.into_iter().map(|(at, t)| format!("Wi-Fi: {t} ({} ms ago)", at.elapsed().as_millis())).collect()
    }

    /// The connection broke, so what was told last has probably not arrived, and is what matters most.
    pub fn tell_again(&self) {
        let mut s = self.seen.lock().unwrap();
        let lately: Vec<_> = std::mem::take(&mut s.told).into_iter().map(|t| t.1).filter(|n| n.0.elapsed() < Duration::from_secs(6)).collect();
        s.notes.splice(0..0, lately);
    }

    /// For the end of a line.
    pub fn summary(&self) -> String {
        if self.card.is_none() {
            return ", no Wi-Fi".into();
        }
        let mut s = self.seen.lock().unwrap();
        let Some(now) = s.now.clone() else { return ", Wi-Fi off".into() };
        let weakest = std::mem::replace(&mut s.weakest, now.dbm);
        format!(", Wi-Fi {}, weakest {weakest} dBm", now.text())
    }
}

impl Seen {
    fn note(&mut self, text: String) {
        if self.notes.len() < 20 {
            self.notes.push((Instant::now(), text));
        }
    }
    fn joins(&mut self, text: &str) {
        self.joined = Some(Instant::now());
        self.note(text.into());
    }
}

fn look(w: &Weak<Watch>) {
    let (mut calm, mut changed) = (None, true);
    for i in 0u32.. {
        let Some(w) = w.upgrade() else { return };
        let card = w.card.as_ref().unwrap();
        // Again now and then, as the system may set it anew.
        if changed || i % 10 == 0 {
            card.keep_calm(&mut calm);
        }
        let now = card.state();
        changed = false;
        {
            let mut s = w.seen.lock().unwrap();
            match &now {
                Some(n) => s.weakest = if s.now.is_none() { n.dbm } else { s.weakest.min(n.dbm) },
                None => {}
            }
            if i > 0 {
                if let Some(t) = change(&s.now, &now) {
                    s.note(t);
                    changed = true;
                }
            }
            s.now = now;
        }
        drop(w);
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(target_os = "linux")]
pub use os::{index, power_saving, save_power};

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use anyhow::{Context, Result, bail, ensure};
    use std::ffi::{c_int, c_void};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;

    #[derive(PartialEq, Clone, Debug)]
    pub struct Card {
        name: String,
        index: u32,
    }

    /// The card that leads to this address, as the system's list of routes says.
    fn route(list: &str, to: Ipv4Addr) -> Option<String> {
        let to = u32::from_ne_bytes(to.octets());
        list.lines().skip(1).filter_map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            let (net, mask) = (u32::from_str_radix(p.get(1)?, 16).ok()?, u32::from_str_radix(p.get(7)?, 16).ok()?);
            let metric: u32 = p.get(6)?.parse().ok()?;
            (to & mask == net).then(|| (mask.count_ones(), std::cmp::Reverse(metric), p[0].to_owned()))
        }).max().map(|r| r.2)
    }

    pub fn index(name: &str) -> Option<u32> {
        let dir = Path::new("/sys/class/net").join(Path::new(name).file_name().filter(|f| *f == name)?);
        dir.join("phy80211").exists().then(|| std::fs::read_to_string(dir.join("ifindex")).ok()?.trim().parse().ok())?
    }

    impl Card {
        pub fn towards(to: Ipv4Addr) -> Option<Self> {
            let list = std::fs::read_to_string("/proc/net/route").ok()?;
            let name = route(&list, to)?;
            Some(Card { index: index(&name)?, name })
        }

        pub fn state(&self) -> Option<State> {
            let mut s = Radio::new(0).ok()?;
            let i = [(IFINDEX, self.index.to_ne_bytes().to_vec())];
            let mut st = State { saving: s.saving(self.index).ok(), ..State::default() };
            for (_, a) in s.ask(GET_INTERFACE, false, &i).ok()? {
                st.mhz = number(find(&a, WIPHY_FREQ)).unwrap_or(st.mhz);
            }
            let mut on = false;
            for (_, a) in s.ask(GET_STATION, true, &i).ok()? {
                let Some(info) = find(&a, STA_INFO) else { continue };
                on = true;
                st.ap = find(&a, MAC).and_then(|m| m.try_into().ok()).unwrap_or_default();
                st.dbm = find(info, SIGNAL).and_then(|b| b.first()).map_or(0, |b| *b as i8 as i32);
                let rate = find(info, TX_BITRATE).unwrap_or_default();
                st.mbit = number(find(rate, RATE_32)).or(number(find(rate, RATE_16))).unwrap_or(0) / 10;
            }
            on.then_some(st)
        }

        /// Joined is not enough, as the keys come after that. What is sent before is lost, and the system
        /// may take a second to try again.
        pub fn is_ready(&self) -> bool {
            std::fs::read_to_string(format!("/sys/class/net/{}/operstate", self.name)).is_ok_and(|s| s.trim() == "up")
        }

        /// Only the service may do that, which undoes it once this connection to it is gone.
        pub fn keep_calm(&self, held: &mut Option<std::os::unix::net::UnixStream>) {
            crate::system::keep_calm(&self.name, held);
        }
    }

    /// Tells when it looks for other networks, or loses this one.
    pub fn listen(w: &Arc<Watch>) {
        let Some(card) = w.card.clone() else { return };
        let me = Arc::downgrade(w);
        std::thread::spawn(move || -> Result<()> {
            let groups = Radio::new(0)?.groups()?;
            let mask = groups.iter().filter(|g| (1..=32).contains(&g.1) && ["scan", "mlme"].contains(&g.0.as_str())).fold(0u32, |m, g| m | 1 << (g.1 - 1));
            let mut s = Radio::new(mask)?;
            let mut looking: Option<Instant> = None;
            while let Some(w) = me.upgrade() {
                // Times out once a second.
                for (cmd, a) in s.hear().unwrap_or_default() {
                    if number(find(&a, IFINDEX)) != Some(card.index) {
                        continue;
                    }
                    match cmd {
                        TRIGGER_SCAN => looking = Some(Instant::now()),
                        NEW_SCAN | SCAN_ABORTED => {
                            if let Some(t) = looking.take() {
                                w.note(format!("looked for other networks for {} ms", t.elapsed().as_millis()));
                            }
                        }
                        ROAM => w.seen.lock().unwrap().joins("went to another access point"),
                        DEAUTHENTICATE | DISASSOCIATE => w.note("left the access point".into()),
                        DISCONNECT => w.note("lost the network".into()),
                        CONNECT => w.seen.lock().unwrap().joins("joined the network"),
                        CHANNEL => w.note("the access point changed its channel".into()),
                        _ => {}
                    }
                }
            }
            Ok(())
        });
    }

    pub fn power_saving(index: u32) -> Result<bool> {
        Radio::new(0)?.saving(index)
    }
    /// As administrator.
    pub fn save_power(index: u32, on: bool) -> Result<()> {
        let a = [(IFINDEX, index.to_ne_bytes().to_vec()), (PS_STATE, (on as u32).to_ne_bytes().to_vec())];
        Radio::new(0)?.ask(SET_POWER_SAVE, false, &a).map(drop)
    }

    // The system's interface for Wi-Fi, nl80211: numbered attributes in numbered messages.
    const GET_INTERFACE: u8 = 5;
    const GET_STATION: u8 = 17;
    const TRIGGER_SCAN: u8 = 33;
    const NEW_SCAN: u8 = 34;
    const SCAN_ABORTED: u8 = 35;
    const DEAUTHENTICATE: u8 = 39;
    const DISASSOCIATE: u8 = 40;
    const CONNECT: u8 = 46;
    const ROAM: u8 = 47;
    const DISCONNECT: u8 = 48;
    const SET_POWER_SAVE: u8 = 61;
    const GET_POWER_SAVE: u8 = 62;
    const CHANNEL: u8 = 88;

    const IFINDEX: u16 = 3;
    const MAC: u16 = 6;
    const STA_INFO: u16 = 21;
    const WIPHY_FREQ: u16 = 38;
    const PS_STATE: u16 = 93;
    const SIGNAL: u16 = 7;
    const TX_BITRATE: u16 = 8;
    const RATE_16: u16 = 1;
    const RATE_32: u16 = 5;

    type Message = (u8, Vec<u8>);

    /// The attributes in `b`: number and content.
    pub fn attributes(mut b: &[u8]) -> Vec<(u16, &[u8])> {
        let mut v = Vec::new();
        while b.len() >= 4 {
            let (n, kind) = (u16::from_ne_bytes([b[0], b[1]]) as usize, u16::from_ne_bytes([b[2], b[3]]) & 0x3fff);
            if n < 4 || n > b.len() {
                break;
            }
            v.push((kind, &b[4..n]));
            b = &b[n.next_multiple_of(4).min(b.len())..];
        }
        v
    }
    fn find(b: &[u8], kind: u16) -> Option<&[u8]> {
        attributes(b).into_iter().find(|a| a.0 == kind).map(|a| a.1)
    }
    fn number(b: Option<&[u8]>) -> Option<u32> {
        match b? {
            [a, b] => Some(u16::from_ne_bytes([*a, *b]) as u32),
            b => Some(u32::from_ne_bytes(b.try_into().ok()?)),
        }
    }

    unsafe extern "C" {
        fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
        fn bind(fd: c_int, address: *const Address, len: u32) -> c_int;
        fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, len: u32) -> c_int;
        fn send(fd: c_int, b: *const c_void, n: usize, flags: c_int) -> isize;
        fn recv(fd: c_int, b: *mut c_void, n: usize, flags: c_int) -> isize;
    }
    #[repr(C)]
    struct Address {
        family: u16,
        pad: u16,
        port: u32,
        groups: u32,
    }

    struct Radio {
        s: OwnedFd,
        family: u16,
        seq: u32,
    }

    impl Radio {
        fn new(groups: u32) -> Result<Self> {
            // AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_GENERIC
            let fd = unsafe { socket(16, 3 | 0o2000000, 16) };
            ensure!(fd >= 0, "netlink: {}", std::io::Error::last_os_error());
            let s = unsafe { OwnedFd::from_raw_fd(fd) };
            let a = Address { family: 16, pad: 0, port: 0, groups };
            ensure!(unsafe { bind(fd, &a, size_of::<Address>() as u32) } == 0, "netlink: {}", std::io::Error::last_os_error());
            // SOL_SOCKET, SO_RCVTIMEO
            let wait = [1i64, 0];
            unsafe { setsockopt(fd, 1, 20, wait.as_ptr().cast(), 16) };
            let mut r = Radio { s, family: 16, seq: 0 };
            r.family = r.about()?.iter().find_map(|(_, a)| number(find(a, 1))).context("no Wi-Fi here")? as u16;
            Ok(r)
        }

        /// What the system says about nl80211 itself.
        fn about(&mut self) -> Result<Vec<Message>> {
            let family = std::mem::replace(&mut self.family, 16);
            let r = self.ask(3, false, &[(2, b"nl80211\0".to_vec())]);
            self.family = family;
            r
        }
        fn groups(&mut self) -> Result<Vec<(String, u32)>> {
            let all = self.about()?;
            let list = all.iter().find_map(|(_, a)| find(a, 7)).context("no groups")?;
            Ok(attributes(list).into_iter().filter_map(|(_, g)| Some((String::from_utf8_lossy(find(g, 1)?).trim_end_matches('\0').to_owned(), number(find(g, 2))?))).collect())
        }

        fn saving(&mut self, index: u32) -> Result<bool> {
            let r = self.ask(GET_POWER_SAVE, false, &[(IFINDEX, index.to_ne_bytes().to_vec())])?;
            r.iter().find_map(|(_, a)| number(find(a, PS_STATE))).map(|n| n == 1).context("it does not say")
        }

        fn ask(&mut self, cmd: u8, all: bool, attrs: &[(u16, Vec<u8>)]) -> Result<Vec<Message>> {
            self.seq += 1;
            // Request, with a confirmation or as a list.
            let flags: u16 = 1 | if all { 0x300 } else { 4 };
            let mut m = [&[0u8; 4][..], &self.family.to_ne_bytes(), &flags.to_ne_bytes(), &self.seq.to_ne_bytes(), &[0; 4], &[cmd, 1, 0, 0]].concat();
            for (kind, b) in attrs {
                m.extend_from_slice(&(b.len() as u16 + 4).to_ne_bytes());
                m.extend_from_slice(&kind.to_ne_bytes());
                m.extend_from_slice(b);
                m.resize(m.len().next_multiple_of(4), 0);
            }
            let n = m.len() as u32;
            m[..4].copy_from_slice(&n.to_ne_bytes());
            ensure!(unsafe { send(self.s.as_raw_fd(), m.as_ptr().cast(), m.len(), 0) } == m.len() as isize, "netlink: {}", std::io::Error::last_os_error());
            let mut out = Vec::new();
            loop {
                for (kind, seq, body) in self.read()? {
                    if seq != self.seq {
                        continue;
                    }
                    match kind {
                        // An error, where 0 is the confirmation.
                        2 => match body.get(..4).map(|b| i32::from_ne_bytes(b.try_into().unwrap())) {
                            Some(0) => return Ok(out),
                            e => bail!("Wi-Fi: {}", std::io::Error::from_raw_os_error(-e.unwrap_or(-5))),
                        },
                        3 => return Ok(out),
                        _ if body.len() >= 4 => out.push((body[0], body[4..].to_vec())),
                        _ => {}
                    }
                }
            }
        }

        fn hear(&mut self) -> Result<Vec<Message>> {
            let family = self.family;
            Ok(self.read()?.into_iter().filter(|m| m.0 == family && m.2.len() >= 4).map(|m| (m.2[0], m.2[4..].to_vec())).collect())
        }

        /// Kind, sequence number and body of the messages that come next.
        fn read(&mut self) -> Result<Vec<(u16, u32, Vec<u8>)>> {
            let mut b = vec![0u8; 32 << 10];
            let n = unsafe { recv(self.s.as_raw_fd(), b.as_mut_ptr().cast(), b.len(), 0) };
            ensure!(n > 0, "netlink: {}", std::io::Error::last_os_error());
            let (mut b, mut v) = (&b[..n as usize], Vec::new());
            while b.len() >= 16 {
                let n = u32::from_ne_bytes(b[..4].try_into()?) as usize;
                if n < 16 || n > b.len() {
                    break;
                }
                v.push((u16::from_ne_bytes([b[4], b[5]]), u32::from_ne_bytes(b[8..12].try_into()?), b[16..n].to_vec()));
                b = &b[n.next_multiple_of(4).min(b.len())..];
            }
            Ok(v)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_closest_route_counts() {
            let list = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\nwlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\neth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\nwlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\n";
            assert_eq!(route(list, Ipv4Addr::new(192, 168, 1, 9)).as_deref(), Some("wlan0"));
            assert_eq!(route(list, Ipv4Addr::new(100, 64, 0, 9)).as_deref(), Some("eth0"));
            assert_eq!(route("", Ipv4Addr::LOCALHOST), None);
            assert_eq!((index("../eth0"), index(""), index("..")), (None, None, None));
        }

        #[test]
        fn odd_attributes_do_no_harm() {
            assert_eq!(attributes(&[6, 0, 1, 0, 7, 8, 0, 0, 5, 0, 2, 0, 9]), [(1, &[7u8, 8][..]), (2, &[9][..])]);
            assert!(attributes(&[0, 0, 1, 0]).is_empty() && attributes(&[9, 0, 1, 0, 1]).is_empty() && attributes(&[1]).is_empty());
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicPtr, Ordering::SeqCst};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::IpHelper::{ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToGuid, GetBestInterface};
    use windows::Win32::NetworkManagement::WiFi::*;
    use windows::core::GUID;

    /// Windows keeps what is asked for through this only until it is closed.
    pub struct Card {
        h: HANDLE,
        id: GUID,
        /// What Windows tells the news to: a counted reference that is given back at the end.
        told: AtomicPtr<Mutex<Seen>>,
    }
    // Windows allows its use from any thread.
    unsafe impl Send for Card {}
    unsafe impl Sync for Card {}

    impl PartialEq for Card {
        fn eq(&self, o: &Self) -> bool {
            self.id == o.id
        }
    }
    impl Drop for Card {
        fn drop(&mut self) {
            unsafe {
                // Waits until nothing is being told any more.
                WlanRegisterNotification(self.h, WLAN_NOTIFICATION_SOURCE_NONE, false, None, None, None, None);
                WlanCloseHandle(self.h, None);
                let p = self.told.load(SeqCst);
                if !p.is_null() {
                    drop(Arc::from_raw(p));
                }
            }
        }
    }

    fn id_towards(to: Ipv4Addr) -> Option<GUID> {
        let (mut i, mut luid, mut id) = (0, Default::default(), GUID::zeroed());
        unsafe {
            (GetBestInterface(u32::from_ne_bytes(to.octets()), &mut i) == 0).then_some(())?;
            ConvertInterfaceIndexToLuid(i, &mut luid).ok().ok()?;
            ConvertInterfaceLuidToGuid(&luid, &mut id).ok().ok()?;
        }
        Some(id)
    }

    impl Card {
        pub fn towards(to: Ipv4Addr) -> Option<Self> {
            let (mut h, mut version) = (HANDLE::default(), 0);
            // Fails where there is no Wi-Fi at all.
            (unsafe { WlanOpenHandle(2, None, &mut version, &mut h) } == 0).then_some(())?;
            // Something like Tailscale goes over whatever leads to the internet.
            let mut card = Card { h, id: GUID::zeroed(), told: AtomicPtr::default() };
            for to in [to, Ipv4Addr::new(192, 0, 2, 1)] {
                card.id = id_towards(to)?;
                if card.state().is_some() {
                    return Some(card);
                }
                if to.is_private() {
                    break;
                }
            }
            None
        }

        fn query<T: Copy>(&self, what: WLAN_INTF_OPCODE) -> Option<T> {
            let (mut n, mut p) = (0, std::ptr::null_mut());
            unsafe {
                (WlanQueryInterface(self.h, &self.id, what, None, &mut n, &mut p, None) == 0).then_some(())?;
                let v = (n as usize >= size_of::<T>()).then(|| p.cast::<T>().read_unaligned());
                WlanFreeMemory(p);
                v
            }
        }

        pub fn state(&self) -> Option<State> {
            let c: WLAN_CONNECTION_ATTRIBUTES = self.query(wlan_intf_opcode_current_connection)?;
            (c.isState == wlan_interface_state_connected).then_some(())?;
            let a = c.wlanAssociationAttributes;
            let mut s = State { ap: a.dot11Bssid, mbit: a.ulTxRate / 1000, dbm: a.wlanSignalQuality as i32 / 2 - 100, ..State::default() };
            s.dbm = self.query::<i32>(wlan_intf_opcode_rssi).filter(|d| *d < 0).unwrap_or(s.dbm);
            unsafe {
                let mut list = std::ptr::null_mut();
                if WlanGetNetworkBssList(self.h, &self.id, None, dot11_BSS_type_any, false, None, &mut list) == 0 {
                    let all = std::slice::from_raw_parts((&raw const (*list).wlanBssEntries).cast::<WLAN_BSS_ENTRY>(), (*list).dwNumberOfItems as usize);
                    s.mhz = all.iter().find(|b| b.dot11Bssid == s.ap).map_or(0, |b| b.ulChCenterFrequency / 1000);
                    WlanFreeMemory(list.cast());
                }
            }
            Some(s)
        }

        /// Windows only says so once it is.
        pub fn is_ready(&self) -> bool {
            true
        }

        /// As for a call: no looking around, and no pauses.
        pub fn keep_calm(&self, done: &mut Option<()>) {
            if done.replace(()).is_none() {
                for (what, on) in [(wlan_intf_opcode_media_streaming_mode, 1i32), (wlan_intf_opcode_background_scan_enabled, 0)] {
                    unsafe { WlanSetInterface(self.h, &self.id, what, 4, (&raw const on).cast(), None) };
                }
            }
        }
    }

    /// On every card there is, connected or not: asked for and given back many times, and called.
    #[cfg(test)]
    pub fn try_news() {
        for _ in 0..50 {
            let (mut h, mut version) = (HANDLE::default(), 0);
            if unsafe { WlanOpenHandle(2, None, &mut version, &mut h) } != 0 {
                return println!("no Wi-Fi service");
            }
            let w = Arc::new(Watch { card: Some(Card { h, id: GUID::zeroed(), told: AtomicPtr::default() }), seen: Arc::default() });
            listen(&w);
            let mut d = L2_NOTIFICATION_DATA { NotificationSource: WLAN_NOTIFICATION_SOURCE_MSM, ..Default::default() };
            let p = w.card.as_ref().unwrap().told.load(SeqCst);
            for (code, n) in [(wlan_notification_msm_roaming_end, 1), (wlan_notification_msm_connected, 2), (WLAN_NOTIFICATION_MSM(1), 2)] {
                d.NotificationCode = code.0 as u32;
                unsafe { news(&mut d, p.cast()) };
                assert_eq!(w.seen.lock().unwrap().notes.len(), n);
            }
            assert!(w.back().is_some());
            let seen = w.seen.clone();
            drop(w);
            assert_eq!(Arc::strong_count(&seen), 1);
        }
    }

    /// Tells when it joins a network. It does not look around meanwhile, so there is nothing else to tell.
    pub fn listen(w: &Arc<Watch>) {
        let Some(card) = &w.card else { return };
        let p = Arc::into_raw(w.seen.clone()).cast_mut();
        card.told.store(p, SeqCst);
        unsafe { WlanRegisterNotification(card.h, WLAN_NOTIFICATION_SOURCE_MSM, true, Some(news), Some(p.cast_const().cast()), None, None) };
    }

    unsafe extern "system" fn news(what: *mut L2_NOTIFICATION_DATA, seen: *mut c_void) {
        let (what, seen) = unsafe { (&*what, &*seen.cast::<Mutex<Seen>>()) };
        if what.NotificationSource != WLAN_NOTIFICATION_SOURCE_MSM {
            return;
        }
        let code = WLAN_NOTIFICATION_MSM(what.NotificationCode as i32);
        let text = if code == wlan_notification_msm_connected {
            "joined the network"
        } else if code == wlan_notification_msm_roaming_end {
            "went to another access point"
        } else {
            return;
        };
        if let Ok(mut s) = seen.lock() {
            s.joins(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_told_without_saying_which() {
        let a = State { ap: [1; 6], mhz: 5180, dbm: -70, mbit: 400, saving: Some(true) };
        let b = State { ap: [2; 6], mhz: 5955, dbm: -50, mbit: 1200, saving: Some(false) };
        assert_eq!(change(&Some(a.clone()), &Some(b.clone())).unwrap(), "other access point, from 5180 MHz, -70 dBm, 400 Mbit/s, saves power to 5955 MHz, -50 dBm, 1200 Mbit/s");
        assert_eq!(change(&Some(a.clone()), &Some(State { dbm: -60, ..a.clone() })), None);
        assert_eq!(change(&Some(b.clone()), &None).unwrap(), "disconnected, was 5955 MHz, -50 dBm, 1200 Mbit/s");
        assert!(change(&None, &Some(b)).unwrap().starts_with("connected"));
        assert_eq!(change(&None, &None), None);
    }

    #[test]
    fn it_knows_when_it_is_back() {
        let w = Watch { card: None, seen: Arc::default() };
        assert!(w.back().is_none());
        w.seen.lock().unwrap().joins("joined the network");
        assert!(w.seen.lock().unwrap().joined.is_some());
        assert_eq!((w.back(), w.notes().len()), (None, 1));
    }

    /// Windows tells about the card of this computer, if it has one, until it is let go of.
    #[cfg(windows)]
    #[test]
    fn windows_tells_the_news_safely() {
        os::try_news();
    }

    #[test]
    fn a_cable_needs_nothing() {
        let w = Watch::new(Some(([127, 0, 0, 1], 9).into()));
        assert_eq!((w.summary().as_str(), w.notes().len()), (", no Wi-Fi", 0));
        println!("{}", Watch::new(Some(([192, 0, 2, 1], 9).into())).summary());
    }
}
