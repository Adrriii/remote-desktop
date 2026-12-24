//! Tiny local endpoint for the web page: lists the devices and opens them.
//! Bound to 127.0.0.1 and answers only pages from SITE, so other websites can use neither.
use crate::{account, far, net};
use anyhow::Result;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

pub const PORT: u16 = 47821;

pub fn port() -> u16 {
    std::env::var("REMOTE_DESKTOP_PAGE_PORT").ok().filter(|_| net::trial()).and_then(|p| p.parse().ok()).unwrap_or(PORT)
}
pub const SITE: &str = "https://remote.adri-web.dev";

fn json(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => o.extend(['\\', c]),
            c if c.is_control() || "<>&".contains(c) => o += &format!("\\u{:04x}", c as u32),
            c => o.push(c),
        }
    }
    o + "\""
}

/// Whether other devices can open this computer: "ready", "ask" when somebody has to allow it here
/// first, "asks" when that is needed every time, or "no".
fn sharing() -> &'static str {
    #[cfg(target_os = "linux")]
    return crate::linux::standing();
    #[cfg(windows)]
    "ready"
}

/// Whether its sign-in screen, lock screen and administrator prompts can be opened too. Unknown where
/// that is not a question of turning it on.
fn extended() -> &'static str {
    #[cfg(target_os = "linux")]
    use crate::system as service;
    #[cfg(windows)]
    use crate::service;
    if service::installed() { "true" } else { "false" }
}

/// Whether the program that asks belongs to whoever this app runs for. Other people signed in on the
/// same computer have no business here.
#[cfg(windows)]
fn is_same_person(s: &TcpStream) -> bool {
    use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS};
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let (Ok(from), Ok(to)) = (s.peer_addr(), s.local_addr()) else { return false };
    unsafe {
        let mut n = 0;
        GetExtendedTcpTable(None, &mut n, false, 2, TCP_TABLE_OWNER_PID_CONNECTIONS, 0);
        // More may come in between.
        let mut b = vec![0u32; n as usize / 4 + 4096];
        n = b.len() as u32 * 4;
        if GetExtendedTcpTable(Some(b.as_mut_ptr().cast()), &mut n, false, 2, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) != 0 {
            return false;
        }
        let rows = std::slice::from_raw_parts(b.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), b[0] as usize);
        let port = |p: u32| u16::from_be(p as u16);
        let Some(r) = rows.iter().find(|r| port(r.dwLocalPort) == from.port() && port(r.dwRemotePort) == to.port()) else { return false };
        let (mut a, mut b) = (0, 0);
        ProcessIdToSessionId(r.dwOwningPid, &mut a).is_ok() && ProcessIdToSessionId(std::process::id(), &mut b).is_ok() && a == b
    }
}

/// The system's own list of connections says whose program is at the other end.
#[cfg(target_os = "linux")]
fn is_same_person(s: &TcpStream) -> bool {
    let (Ok(from), Ok(to)) = (s.peer_addr(), s.local_addr()) else { return false };
    let me = rustix::process::geteuid().as_raw();
    let list = std::fs::read_to_string("/proc/net/tcp").unwrap_or_default();
    owner_in(&list, from.port(), to.port()).is_some_and(|uid| uid == me)
}

#[cfg(any(test, target_os = "linux"))]
fn owner_in(list: &str, from: u16, to: u16) -> Option<u32> {
    let port = |a: &str| u16::from_str_radix(a.rsplit(':').next()?, 16).ok();
    list.lines().skip(1).find_map(|l| {
        let p: Vec<&str> = l.split_whitespace().collect();
        let theirs = port(p.get(1)?) == Some(from) && port(p.get(2)?) == Some(to) && p[1].starts_with("0100007F:");
        theirs.then(|| p.get(7)?.parse().ok()).flatten()
    })
}

fn devices() -> String {
    let ((mine, all), me) = (account::with_peers(), net::my_id().unwrap_or_default());
    let (mut guests, peers): (Vec<_>, Vec<_>) = all.into_iter().partition(net::Peer::is_guest);
    let is_member = |id: &net::Id| mine.as_ref().is_some_and(|a| a.members.iter().any(|m| m.id == *id));
    guests.retain(|p| !is_member(&p.id));
    let found = net::discover(Duration::from_millis(300)).unwrap_or_default();
    // Those on another network are reached through `far`.
    let row = |id: &net::Id, name: &str, paired: bool, on: bool| format!("{{\"id\":\"{}\",\"name\":{},\"paired\":{paired},\"online\":{},\"member\":{},\"wakes\":{}}}", net::hex(id), json(name), on || account::is_on(id), is_member(id), crate::wake::is_known(id));
    let mut rows: Vec<String> = peers.iter().map(|p| row(&p.id, &p.name, true, crate::client::online(p, &found))).collect();
    rows.extend(found.iter().filter(|(id, ..)| !peers.iter().any(|p| p.id == *id)).map(|(id, name, _)| row(id, name, false, true)));
    let guests: Vec<String> = guests.iter().map(|p| format!("{{\"id\":\"{}\",\"name\":{}}}", net::hex(&p.id), json(&p.name))).collect();
    let viewer = crate::stream::current().map_or("null".into(), |s| format!("\"{}\"", net::hex(&s.id)));
    let name = mine.as_ref().and_then(|a| Some(a.members.iter().find(|m| m.id == me)?.name.clone())).unwrap_or_else(net::my_name);
    let signed_in = mine.as_ref().map_or("null".into(), |a| format!("{{\"name\":{},\"reached\":{},\"invites\":{}}}", json(&a.name), account::is_reached(), account::invites().map_or("null".into(), |n| n.to_string())));
    format!(
        "{{\"version\":\"{}\",\"extended\":{},\"id\":\"{}\",\"account\":{signed_in},\"name\":{},\"sharing\":\"{}\",\"update\":\"{}\",\"adding\":{},\"viewer\":{viewer},\"paired\":[{}],\"devices\":[{}]}}",
        crate::update::VERSION,
        extended(),
        net::hex(&me),
        json(&name),
        sharing(),
        crate::update::state(),
        net::letting_in(),
        guests.join(","),
        rows.join(",")
    )
}

/// Asks the app that runs in the background on this computer, as the page would.
pub fn ask(line: &str) -> Result<String> {
    ask_patiently(line, Duration::from_secs(5))
}

/// Opens a way to a device on another network: a port on this computer, and whether it goes through
/// the server.
pub fn way(to: &net::Id) -> Result<(u16, bool)> {
    let t = ask_patiently(&format!("POST /way?id={}", net::hex(to)), Duration::from_secs(40))?;
    let part = |k: &str| t.split_once(k).map(|(_, r)| r.trim_end_matches('}'));
    match part("\"port\":") {
        Some(p) => Ok((p.split(',').next().unwrap_or("").parse()?, t.contains("\"relayed\":true"))),
        None => Err(anyhow::anyhow!("{}", part("\"error\":").unwrap_or("no answer").trim_matches('"'))),
    }
}

fn ask_patiently(line: &str, patience: Duration) -> Result<String> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port()).into(), Duration::from_millis(500))?;
    s.set_read_timeout(Some(patience))?;
    write!(s, "{line} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: {SITE}\r\n\r\n", port())?;
    let mut t = String::new();
    s.read_to_string(&mut t)?;
    Ok(t.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default())
}

/// `key` from a query string, percent-decoded.
fn query(path: &str, key: &str) -> Option<String> {
    let v = path.split_once('?')?.1.split('&').find_map(|p| p.strip_prefix(key)?.strip_prefix('='))?;
    let (b, mut out, mut i) = (v.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| v.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).ok()
}

/// An IP address or a computer name, with or without a port.
fn is_address(a: &str) -> bool {
    a.len() < 254 && a.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[') && a.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]%".contains(c))
}

/// What to answer: status line and body. `open` starts the viewer.
fn answer(request: &str, body: &str, open: &dyn Fn(Option<net::Id>, Option<String>) -> Result<()>) -> (&'static str, String) {
    let mut lines = request.lines();
    let first = lines.next().unwrap_or("");
    let header = |name: &str| request.lines().skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim());
    // The Host check stops a hostile domain that resolves to 127.0.0.1.
    let host_ok = header("host") == Some(&format!("127.0.0.1:{}", port()));
    if header("origin") != Some(SITE) || !host_ok {
        return ("403 Forbidden", String::new());
    }
    let (method, path) = match first.split(' ').take(2).collect::<Vec<_>>()[..] {
        [m, p] => (m, p),
        _ => return ("400 Bad Request", String::new()),
    };
    // Name and password are lines of the body, as addresses end up in histories.
    let (first_line, second_line) = body.split_once('\n').unwrap_or((body, ""));
    let id = query(path, "id").and_then(|s| net::unhex(&s));
    let done = |r: Result<()>| match r {
        Ok(()) => ("200 OK", "{}".into()),
        Err(e) => ("500 Error", format!("{{\"error\":{}}}", json(&e.to_string()))),
    };
    match (method, path.split('?').next().unwrap_or("")) {
        ("OPTIONS", _) => ("204 No Content", String::new()),
        ("GET", "/devices") => ("200 OK", devices()),
        ("POST", "/open") => match query(path, "address") {
            Some(a) if !is_address(&a) => done(Err(anyhow::anyhow!("That is not an address. It looks like 192.168.1.20 or a computer name."))),
            a => done(open(id, a)),
        },
        ("POST", "/account") if query(path, "do").as_deref() == Some("invite") => match account::invite(false) {
            Ok(code) => ("200 OK", format!("{{\"invite\":{}}}", json(&code))),
            Err(e) => done(Err(e)),
        },
        ("POST", "/account") => done(match query(path, "do").as_deref() {
            Some("create") => account::create(first_line, second_line, &query(path, "invite").unwrap_or_default()),
            Some("signin") => account::sign_in(first_line, second_line),
            Some("password") => account::set_password(body),
            Some("uninvite") => account::invite(true).map(drop),
            Some("signout") => account::sign_out(),
            Some("delete") => account::delete(),
            _ => Err(anyhow::anyhow!("not a request")),
        }),
        ("POST", "/forget") if id.as_ref().is_some_and(account::is_member) => done(account::remove(&id.unwrap_or_default())),
        ("POST", "/rename") if id.as_ref().is_some_and(account::is_member) => done(account::rename(&id.unwrap_or_default(), &query(path, "name").unwrap_or_default())),
        ("POST", "/forget") if id.is_some() => {
            let guest = query(path, "guest").is_some();
            // A device that may no longer open this one does not stay connected either.
            if let Some(s) = crate::stream::current().filter(|s| guest && Some(s.id) == id) {
                s.end();
            }
            done(net::forget_peer(&id.unwrap_or_default(), guest))
        }
        ("POST", "/wake") if id.is_some() => done(crate::wake::wake(&id.unwrap_or_default())),
        ("POST", "/way") if id.as_ref().is_some_and(account::is_member) => match far::open(&id.unwrap_or_default()) {
            Ok((port, relayed)) => ("200 OK", format!("{{\"port\":{port},\"relayed\":{relayed}}}")),
            Err(e) => done(Err(e)),
        },
        ("POST", "/update") => {
            crate::update::soon();
            done(Ok(()))
        }
        ("POST", "/extend") => done(crate::spawn(&["extend"])),
        ("POST", "/letin") => {
            net::let_in(query(path, "stop").is_none());
            done(Ok(()))
        }
        ("POST", "/disconnect") => {
            if let Some(s) = crate::stream::current() {
                s.dismiss();
            }
            done(Ok(()))
        }
        // The desktop's question, for when it was closed or missed.
        #[cfg(target_os = "linux")]
        ("POST", "/share") => {
            if crate::stream::current().is_none() {
                std::thread::spawn(|| crate::linux::allow().inspect_err(|e| crate::client::notify(&e.to_string())));
            }
            done(Ok(()))
        }
        ("POST", "/rename") if id.is_some() => done(net::rename_peer(&id.unwrap_or_default(), &query(path, "name").unwrap_or_default())),
        _ => ("404 Not Found", String::new()),
    }
}

fn handle(mut s: TcpStream, open: &dyn Fn(Option<net::Id>, Option<String>) -> Result<()>) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let (mut buf, mut n) = ([0; 8192], 0);
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    let head = buf[..n].windows(4).position(|w| w == b"\r\n\r\n").map_or(n, |i| i + 4);
    let request = String::from_utf8_lossy(&buf[..head]).into_owned();
    let length = request.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok()).unwrap_or(0);
    let mut body = buf[head..n].to_vec();
    while body.len() < std::cmp::min(length, 4096) {
        match s.read(&mut buf)? {
            0 => break,
            k => body.extend_from_slice(&buf[..k]),
        }
    }
    let (status, body) = answer(&request, &String::from_utf8_lossy(&body), open);
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: {SITE}\r\nAccess-Control-Allow-Methods: GET, POST\r\nAccess-Control-Allow-Private-Network: true\r\nVary: Origin\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

pub fn run(open: impl Fn(Option<net::Id>, Option<String>) -> Result<()> + Send + Sync + 'static) -> Result<()> {
    let l = TcpListener::bind(("127.0.0.1", port()))?;
    account::keep_in_touch();
    let open = std::sync::Arc::new(open);
    for s in l.incoming().flatten() {
        // Updated since it started: the new program takes over, and the page asks again.
        #[cfg(target_os = "linux")]
        if std::env::current_exe().is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)")) {
            drop(s);
            let e = std::os::unix::process::CommandExt::exec(std::process::Command::new(crate::program()?).arg("agent"));
            eprintln!("{e}");
            continue;
        }
        let open = open.clone();
        std::thread::spawn(move || {
            if !is_same_person(&s) {
                return Ok(());
            }
            handle(s, &*open)
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_have_an_owner() {
        let list = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:BACD 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1 1\n   1: 0100007F:BACD 0100007F:C001 01 00000000:00000000 00:00000000 00000000  1000        0 2 1\n   2: 0100007F:C001 0100007F:BACD 01 00000000:00000000 00:00000000 00000000  1001        0 3 1\n";
        assert_eq!((owner_in(list, 0xC001, 0xBACD), owner_in(list, 0xC002, 0xBACD)), (Some(1001), None));
    }

    #[test]
    fn only_our_page_gets_in() {
        let ask = |origin: &str, host: &str, line: &str| answer(&format!("{line} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\r\n"), "", &|_, _| Ok(())).0;
        assert_eq!(ask(SITE, "127.0.0.1:47821", "OPTIONS /devices"), "204 No Content");
        assert_eq!(ask("https://evil.example", "127.0.0.1:47821", "GET /devices"), "403 Forbidden");
        assert_eq!(ask("https://remote.adri-web.dev.evil.example", "127.0.0.1:47821", "POST /open"), "403 Forbidden");
        assert_eq!(ask(SITE, "evil.example:47821", "POST /open"), "403 Forbidden");
        assert_eq!(answer("GET /devices HTTP/1.1\r\nHost: 127.0.0.1:47821\r\n\r\n", "", &|_, _| Ok(())).0, "403 Forbidden");
        assert_eq!(ask(SITE, "127.0.0.1:47821", "POST /open?address=192.168.1.20"), "200 OK");
        assert!(is_address("some-pc.local:47820") && is_address("[fe80::1]:47820"));
        assert!(!is_address("--help") && !is_address("a b") && !is_address(""));
        assert_eq!(query("/rename?id=00ff&name=Caf%C3%A9%20%26%20co", "name").as_deref(), Some("Café & co"));
        assert_eq!(json("a\"<b>\\"), "\"a\\\"\\u003cb\\u003e\\\\\"");
    }
}
