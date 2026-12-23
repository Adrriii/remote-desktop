//! Tiny local endpoint for the web page: lists paired devices and starts a session.
//! Bound to 127.0.0.1 and answers only pages from SITE, so other websites can use neither.
use crate::net;
use anyhow::Result;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

pub const PORT: u16 = 47821;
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

fn devices() -> String {
    let online = net::discover(Duration::from_millis(300)).unwrap_or_default();
    let mine = net::my_id().unwrap_or_default();
    let peers = net::peers();
    let row = |id: &net::Id, name: &str, paired: bool, on: bool| format!("{{\"id\":\"{}\",\"name\":{},\"paired\":{paired},\"online\":{on}}}", net::hex(id), json(name));
    // On the PC the paired entries are laptops, which only connect to it and are never hosts.
    let mut rows: Vec<String> = if cfg!(windows) { vec![] } else { peers.iter().map(|p| row(&p.id, &p.name, true, online.iter().any(|(id, ..)| *id == p.id))).collect() };
    rows.extend(online.iter().filter(|(id, ..)| *id != mine && !peers.iter().any(|p| p.id == *id)).map(|(id, name, _)| row(id, name, false, true)));
    format!("{{\"version\":\"{}\",\"name\":{},\"host\":{},\"devices\":[{}]}}", env!("CARGO_PKG_VERSION"), json(&net::my_name()), cfg!(windows), rows.join(","))
}

/// What to answer: status line and body. `open` starts the viewer.
fn answer(request: &str, open: &dyn Fn() -> Result<()>) -> (&'static str, String) {
    let mut lines = request.lines();
    let first = lines.next().unwrap_or("");
    let header = |name: &str| request.lines().skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim());
    // The Host check stops a hostile domain that resolves to 127.0.0.1.
    let host_ok = header("host") == Some(&format!("127.0.0.1:{PORT}"));
    if header("origin") != Some(SITE) || !host_ok {
        return ("403 Forbidden", String::new());
    }
    match first.split(' ').take(2).collect::<Vec<_>>()[..] {
        ["OPTIONS", _] => ("204 No Content", String::new()),
        ["GET", "/devices"] => ("200 OK", devices()),
        ["POST", "/open"] if !cfg!(windows) => match open() {
            Ok(()) => ("200 OK", "{}".into()),
            Err(e) => ("500 Error", format!("{{\"error\":{}}}", json(&e.to_string()))),
        },
        _ => ("404 Not Found", String::new()),
    }
}

fn handle(mut s: TcpStream, open: &dyn Fn() -> Result<()>) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let (mut buf, mut n) = ([0; 8192], 0);
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    let (status, body) = answer(&String::from_utf8_lossy(&buf[..n]), open);
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: {SITE}\r\nAccess-Control-Allow-Methods: GET, POST\r\nAccess-Control-Allow-Private-Network: true\r\nVary: Origin\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

pub fn run(open: impl Fn() -> Result<()> + Send + Sync + 'static) -> Result<()> {
    let l = TcpListener::bind(("127.0.0.1", PORT))?;
    let open = std::sync::Arc::new(open);
    for s in l.incoming().flatten() {
        let open = open.clone();
        std::thread::spawn(move || handle(s, &*open));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_page_gets_in() {
        let ask = |origin: &str, host: &str, line: &str| answer(&format!("{line} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\r\n"), &|| Ok(())).0;
        assert_eq!(ask(SITE, "127.0.0.1:47821", "OPTIONS /devices"), "204 No Content");
        assert_eq!(ask("https://evil.example", "127.0.0.1:47821", "GET /devices"), "403 Forbidden");
        assert_eq!(ask("https://remote.adri-web.dev.evil.example", "127.0.0.1:47821", "POST /open"), "403 Forbidden");
        assert_eq!(ask(SITE, "evil.example:47821", "POST /open"), "403 Forbidden");
        assert_eq!(answer("GET /devices HTTP/1.1\r\nHost: 127.0.0.1:47821\r\n\r\n", &|| Ok(())).0, "403 Forbidden");
        assert_eq!(json("a\"<b>\\"), "\"a\\\"\\u003cb\\u003e\\\\\"");
    }
}
