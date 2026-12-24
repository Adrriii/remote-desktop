//! Accounts for remote-desktop. It keeps one small file per account and tells an account's devices
//! about each other. All it holds is a hash of the account's name, a hash of a key derived from the
//! password, and data encrypted on the devices with a key that never comes here. So whoever runs or
//! steals this can neither read a device list nor add a device to one.
//!
//! It also passes messages between an account's devices, so that they can find a direct way to each
//! other, and joins two connections (`GET /api/relay`) when there is none. Both are encrypted too.
//!
//! The first account made here belongs to the owner. After that an account can only be made with an
//! invite from the owner, which works once.
//!
//! Plain HTTP on 127.0.0.1, for a web server in front that does HTTPS and sets X-Forwarded-For.
//! Requests are `POST /api/<verb>` with one `key value` pair per line, and so are the answers.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_BODY: usize = 300_000;
const MAX_LIST: usize = 128_000; // hex digits
const MAX_STATE: usize = 4_000;
const MAX_MESSAGE: usize = 8_000;
/// Messages waiting for one device.
const MAX_WAITING: usize = 32;
/// Connections joined here at the same time, and how fast one, and all together, may be in bytes per
/// second. The people invited here must not fill this server's own connection.
const MAX_RELAYS: usize = 40;
const MAX_RELAYS_EACH: usize = 4;
const RELAY_RATE: f64 = 5e6;
const RELAY_RATE_ALL: f64 = 10e6;
static JOINED: AtomicUsize = AtomicUsize::new(0);
const MAX_DEVICES: usize = 64;
const MAX_ACCOUNTS: usize = 20_000;
const MAX_CONNECTIONS: usize = 800;
const MAX_INVITES: usize = 50;
const INVITE_LASTS: Duration = Duration::from_secs(7 * 24 * 3600);
/// Longest wait for news, below the usual limits of web servers and home routers.
const MAX_HOLD: u64 = 40;
/// A device that asked this recently is on. Longer than the pause between two of its requests.
const FRESH: Duration = Duration::from_secs(15);

type Fields = HashMap<String, String>;
/// Status and body.
type Answer = (u16, String);

fn hash(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn random() -> String {
    rand::random::<[u8; 32]>().iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares two hashes without telling by the time taken how much of them matches.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_blob(s: &str, most: usize) -> bool {
    s.len() <= most && is_hex(s, s.len() & !1)
}

// ---------------------------------------------------------------- one account

#[derive(Default, Clone)]
struct Device {
    /// Hash of the token it was given when it signed in.
    token: String,
    /// What it last told the others, encrypted.
    state: String,
    seen: Option<Instant>,
    /// Requests waiting for news right now.
    waiting: u32,
    /// From which device, and what.
    inbox: Vec<(String, String)>,
}

impl Device {
    fn is_on(&self) -> bool {
        self.waiting > 0 || self.seen.is_some_and(|t| t.elapsed() < FRESH)
    }
}

#[derive(Default, Clone)]
struct Account {
    auth: String,
    sealed: String,
    version: u64,
    list: String,
    devices: HashMap<String, Device>,
    /// Changes whenever a waiting device should hear something.
    mark: u64,
}

impl Account {
    fn text(&self) -> String {
        let mut t = format!("auth {}\nsealed {}\nversion {}\nlist {}\n", self.auth, self.sealed, self.version, self.list);
        for (id, d) in &self.devices {
            t += &format!("device {id} {}\n", d.token);
        }
        t
    }

    fn read(text: &str) -> Option<Account> {
        let mut a = Account::default();
        for l in text.lines() {
            let (k, v) = l.split_once(' ')?;
            match k {
                "auth" => a.auth = v.into(),
                "sealed" => a.sealed = v.into(),
                "version" => a.version = v.parse().ok()?,
                "list" => a.list = v.into(),
                "device" => {
                    let (id, token) = v.split_once(' ')?;
                    a.devices.insert(id.into(), Device { token: token.into(), ..Default::default() });
                }
                _ => {}
            }
        }
        (a.version > 0 && !a.auth.is_empty()).then_some(a)
    }

    /// Everything about the devices, and the list itself for one that has an older one.
    fn news(&self, have: u64, invites: Option<usize>) -> String {
        let mut t = format!("mark {}\nversion {}\n", self.mark, self.version);
        if let Some(n) = invites {
            t += &format!("invites {n}\n");
        }
        if have < self.version {
            t += &format!("list {}\n", self.list);
        }
        for (id, d) in &self.devices {
            t += &format!("device {id} {} {}\n", if d.is_on() { "on" } else { "off" }, d.state);
        }
        t
    }
}

// ---------------------------------------------------------------- limits

/// Counts events per name within a time, in memory only.
#[derive(Default)]
struct Limit(HashMap<String, (Instant, u32)>);

impl Limit {
    fn used(&mut self, name: &str, within: Duration) -> u32 {
        if self.0.len() > 50_000 {
            self.0.retain(|_, v| v.0.elapsed() < within);
        }
        self.0.get(name).filter(|v| v.0.elapsed() < within).map_or(0, |v| v.1)
    }
    fn count(&mut self, name: &str, within: Duration) {
        let e = self.0.entry(name.into()).or_insert((Instant::now(), 0));
        if e.0.elapsed() >= within {
            *e = (Instant::now(), 0);
        }
        e.1 += 1;
    }
}

const HOUR: Duration = Duration::from_secs(3600);
const WHILE: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Limits {
    created: Limit,
    wrong: Limit,
}

// ---------------------------------------------------------------- all of them

struct Accounts {
    dir: PathBuf,
    /// Who may invite others; empty until the first account is made. Stays when that account is
    /// deleted, so that nobody else can take its place.
    owner: Mutex<String>,
    all: Mutex<HashMap<String, Account>>,
    changed: Condvar,
    limits: Mutex<Limits>,
    relays: Mutex<Relays>,
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// The code itself is only in the link; whoever reads the folder cannot use the invites.
fn invite_file(dir: &Path, code: &str) -> Option<PathBuf> {
    is_hex(code, 32).then(|| dir.join(format!("{}.invite", hash(code))))
}

fn make_invite(dir: &Path) -> Result<String> {
    let code = random()[..32].to_owned();
    write_file(&invite_file(dir, &code).context("code")?, "")?;
    Ok(code)
}

fn is_fresh(invite: &Path) -> bool {
    // A clock set back does not end them.
    fs::metadata(invite).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().map_or(true, |e| e < INVITE_LASTS))
}

fn say(status: u16, error: &str) -> Answer {
    (status, format!("error {error}\n"))
}

impl Accounts {
    fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let mut all = HashMap::new();
        for f in fs::read_dir(dir)? {
            let p = f?.path();
            let user = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if p.extension().is_none_or(|e| e != "account") || !is_hex(&user, 64) {
                continue;
            }
            // Going on without an account would let somebody else take its name.
            let a = Account::read(&fs::read_to_string(&p)?).with_context(|| format!("{} is damaged", p.display()))?;
            all.insert(user, a);
        }
        println!("{} accounts", all.len());
        let mut owner = fs::read_to_string(dir.join("owner")).unwrap_or_default().trim().to_owned();
        // From before there were owners.
        if owner.is_empty() && all.len() == 1 {
            owner = all.keys().next().cloned().unwrap_or_default();
            write_file(&dir.join("owner"), &owner)?;
        }
        Ok(Accounts { dir: dir.into(), owner: Mutex::new(owner), all: Mutex::new(all), changed: Condvar::new(), limits: Mutex::default(), relays: Mutex::default() })
    }

    fn file(&self, user: &str) -> PathBuf {
        self.dir.join(format!("{user}.account"))
    }
    /// Left behind by a deleted account, so that its devices know it was not just lost.
    fn gone(&self, user: &str) -> PathBuf {
        self.dir.join(format!("{user}.deleted"))
    }

    /// The number of invites that still work. Old ones are thrown away on the way.
    fn invites(&self) -> Result<usize> {
        let mut n = 0;
        for f in fs::read_dir(&self.dir)? {
            let p = f?.path();
            if p.extension().is_none_or(|e| e != "invite") {
                continue;
            }
            if is_fresh(&p) {
                n += 1;
            } else {
                let _ = fs::remove_file(p);
            }
        }
        Ok(n)
    }

    /// Changes an account on disk first, so that nothing is promised that a restart would undo.
    fn change(&self, all: &mut HashMap<String, Account>, user: &str, mut a: Account) -> Result<()> {
        a.mark += 1;
        write_file(&self.file(user), &a.text())?;
        all.insert(user.into(), a);
        self.changed.notify_all();
        Ok(())
    }

    fn answer(&self, verb: &str, f: &Fields, from: &str) -> Result<Answer> {
        let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
        let (user, device, auth, list, sealed) = (get("user"), get("device"), get("auth"), get("list"), get("sealed"));
        let version: u64 = get("version").parse().unwrap_or(0);
        let ok = is_hex(user, 64)
            && (device.is_empty() || is_hex(device, 32))
            && (auth.is_empty() || is_hex(auth, 64))
            && is_blob(list, MAX_LIST)
            && is_blob(sealed, 400)
            && is_blob(get("state"), MAX_STATE)
            && is_blob(get("text"), MAX_MESSAGE);
        if !ok {
            return Ok(say(400, "request"));
        }
        match verb {
            "create" => {
                if auth.is_empty() || device.is_empty() || sealed.is_empty() || list.is_empty() {
                    return Ok(say(400, "request"));
                }
                let mut all = self.all.lock().unwrap();
                let mut owner = self.owner.lock().unwrap();
                // The owner may come back after deleting the account.
                let is_owner = if owner.is_empty() { all.is_empty() } else { *owner == user && !all.contains_key(user) };
                let invite = invite_file(&self.dir, get("invite"));
                if !is_owner && !invite.as_ref().is_some_and(|p| is_fresh(p)) {
                    return Ok(say(403, "invite"));
                }
                if all.contains_key(user) {
                    return Ok(say(409, "taken"));
                }
                let mut l = self.limits.lock().unwrap();
                if l.created.used(from, HOUR) >= 10 || l.created.used("", HOUR) >= 200 || all.len() >= MAX_ACCOUNTS {
                    return Ok(say(429, "busy"));
                }
                l.created.count(from, HOUR);
                l.created.count("", HOUR);
                drop(l);
                let token = random();
                let a = Account {
                    auth: hash(auth),
                    sealed: sealed.into(),
                    version: 1,
                    list: list.into(),
                    devices: HashMap::from([(device.into(), Device { token: hash(&token), seen: Some(Instant::now()), ..Default::default() })]),
                    mark: 0,
                };
                if is_owner {
                    write_file(&self.dir.join("owner"), user)?;
                    *owner = user.into();
                } else if let Some(p) = invite {
                    // Used up before it counts, so that it never works twice.
                    fs::remove_file(p)?;
                    if let Some(a) = all.get_mut(&*owner) {
                        a.mark += 1;
                    }
                }
                self.change(&mut all, user, a)?;
                let _ = fs::remove_file(self.gone(user));
                Ok((200, format!("token {token}\nversion 1\n")))
            }
            // With the password: `enter` hands out what the new device needs, `join` adds it.
            "enter" | "join" => {
                let mut all = self.all.lock().unwrap();
                {
                    let mut l = self.limits.lock().unwrap();
                    if l.wrong.used(user, WHILE) >= 20 || l.wrong.used(from, WHILE) >= 40 {
                        return Ok(say(429, "slow"));
                    }
                    // The same answer whether the name or the password is wrong.
                    if !all.get(user).is_some_and(|a| same(&a.auth, &hash(auth))) {
                        l.wrong.count(user, WHILE);
                        l.wrong.count(from, WHILE);
                        return Ok(say(403, "wrong"));
                    }
                }
                let mut a = all[user].clone();
                if verb == "enter" {
                    return Ok((200, format!("sealed {}\nversion {}\nlist {}\n", a.sealed, a.version, a.list)));
                }
                if device.is_empty() || list.is_empty() {
                    return Ok(say(400, "request"));
                }
                if version != a.version + 1 {
                    return Ok(say(409, "version"));
                }
                if a.devices.len() >= MAX_DEVICES && !a.devices.contains_key(device) {
                    return Ok(say(429, "full"));
                }
                let token = random();
                (a.version, a.list) = (version, list.into());
                a.devices.insert(device.into(), Device { token: hash(&token), seen: Some(Instant::now()), ..Default::default() });
                self.change(&mut all, user, a)?;
                Ok((200, format!("token {token}\nversion {version}\n")))
            }
            "wait" | "send" | "publish" | "password" | "delete" | "invite" | "uninvite" => self.member(verb, f, user, device, version),
            _ => Ok(say(404, "request")),
        }
    }

    /// What only a device that is signed in may ask.
    fn member(&self, verb: &str, f: &Fields, user: &str, device: &str, version: u64) -> Result<Answer> {
        let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
        let mut all = self.all.lock().unwrap();
        let Some(a) = all.get(user) else {
            return Ok(if self.gone(user).exists() { say(410, "deleted") } else { say(404, "unknown") });
        };
        if !a.devices.get(device).is_some_and(|d| same(&d.token, &hash(get("token")))) {
            return Ok(say(401, "removed"));
        }
        let mut a = a.clone();
        match verb {
            "invite" | "uninvite" => {
                if *self.owner.lock().unwrap() != user {
                    return Ok(say(403, "owner"));
                }
                let code = if verb == "invite" {
                    if self.invites()? >= MAX_INVITES {
                        return Ok(say(429, "invites"));
                    }
                    make_invite(&self.dir)?
                } else {
                    for f in fs::read_dir(&self.dir)? {
                        let p = f?.path();
                        if p.extension().is_some_and(|e| e == "invite") {
                            fs::remove_file(p)?;
                        }
                    }
                    String::new()
                };
                all.entry(user.into()).and_modify(|a| a.mark += 1);
                self.changed.notify_all();
                Ok((200, format!("invite {code}\ninvites {}\n", self.invites()?)))
            }
            "wait" => {
                drop(all);
                Ok(self.wait(user, device, get("state"), version, get("mark").parse().unwrap_or(0), Duration::from_secs(get("hold").parse().unwrap_or(0).min(MAX_HOLD))))
            }
            "send" => {
                drop(all);
                Ok(self.send(user, device, get("to"), get("text")))
            }
            "publish" => {
                let (list, remove) = (get("list"), get("remove"));
                if list.is_empty() {
                    return Ok(say(400, "request"));
                }
                if version != a.version + 1 {
                    return Ok(say(409, "version"));
                }
                (a.version, a.list) = (version, list.into());
                a.devices.remove(remove);
                self.change(&mut all, user, a)?;
                Ok((200, format!("version {version}\n")))
            }
            "password" => {
                let (auth, sealed) = (get("auth"), get("sealed"));
                if auth.is_empty() || sealed.is_empty() {
                    return Ok(say(400, "request"));
                }
                (a.auth, a.sealed) = (hash(auth), sealed.into());
                self.change(&mut all, user, a)?;
                Ok((200, String::new()))
            }
            _ => {
                write_file(&self.gone(user), "")?;
                fs::remove_file(self.file(user))?;
                all.remove(user);
                self.changed.notify_all();
                Ok((200, String::new()))
            }
        }
    }

    fn send(&self, user: &str, from: &str, to: &str, text: &str) -> Answer {
        let mut all = self.all.lock().unwrap();
        // Only for those who are there to read it: what it says is outdated within seconds.
        let Some(d) = all.get_mut(user).and_then(|a| a.devices.get_mut(to)).filter(|d| d.is_on()) else { return say(409, "off") };
        if d.inbox.len() >= MAX_WAITING {
            return say(429, "slow");
        }
        d.inbox.push((from.into(), text.into()));
        self.changed.notify_all();
        (200, String::new())
    }

    /// Answers at once when there is news since `mark`, else when some comes or the time is up.
    fn wait(&self, user: &str, device: &str, state: &str, have: u64, mark: u64, hold: Duration) -> Answer {
        let end = Instant::now() + hold;
        let mut all = self.all.lock().unwrap();
        {
            let Some(d) = all.get_mut(user).and_then(|a| {
                let d = a.devices.get(device)?;
                // Coming on and moving to another network are news for the others.
                if !d.is_on() || d.state != state {
                    a.mark += 1;
                }
                a.devices.get_mut(device)
            }) else {
                return say(401, "removed");
            };
            (d.state, d.seen, d.waiting) = (state.into(), Some(Instant::now()), d.waiting + 1);
        }
        self.changed.notify_all();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match all.get(user) {
                Some(a) if a.devices.get(device).is_some_and(|d| d.inbox.is_empty()) && a.mark == mark && !left.is_zero() => {}
                _ => break,
            }
            all = self.changed.wait_timeout(all, left).unwrap().0;
        }
        let Some(a) = all.get_mut(user) else { return say(410, "deleted") };
        let Some(d) = a.devices.get_mut(device) else { return say(401, "removed") };
        (d.waiting, d.seen) = (d.waiting.saturating_sub(1), Some(Instant::now()));
        let messages: String = std::mem::take(&mut d.inbox).iter().map(|(from, text)| format!("message {from} {text}\n")).collect();
        let invites = (*self.owner.lock().unwrap() == user).then(|| self.invites().unwrap_or(0));
        (200, a.news(have, invites) + &messages)
    }

    /// Tells the others about devices that stopped asking.
    fn watch(&self) {
        let mut on: HashMap<String, Vec<String>> = HashMap::new();
        loop {
            std::thread::sleep(Duration::from_secs(3));
            let mut all = self.all.lock().unwrap();
            let mut now = HashMap::new();
            for (user, a) in all.iter_mut() {
                let ids: Vec<String> = a.devices.iter().filter(|(_, d)| d.is_on()).map(|(i, _)| i.clone()).collect();
                if on.get(user).is_some_and(|before| before.iter().any(|i| !ids.contains(i))) {
                    a.mark += 1;
                    self.changed.notify_all();
                }
                if !ids.is_empty() {
                    now.insert(user.clone(), ids);
                }
            }
            on = now;
            drop(all);
            self.relays.lock().unwrap().waiting.retain(|_, (_, since)| since.elapsed() < Duration::from_secs(20));
        }
    }
}

// ---------------------------------------------------------------- joining two connections

#[derive(Default)]
struct Relays {
    /// The first of two, by account and number.
    waiting: HashMap<String, (TcpStream, Instant)>,
    /// By account.
    open: HashMap<String, usize>,
}

fn carry(mut from: TcpStream, mut to: TcpStream) {
    // When what was sent so far is paid for.
    let (mut buf, mut paid) = (vec![0; 64 << 10], Instant::now());
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 || to.write_all(&buf[..n]).is_err() {
            break;
        }
        let rate = RELAY_RATE.min(RELAY_RATE_ALL / JOINED.load(Relaxed).max(1) as f64);
        let now = Instant::now();
        paid = paid.max(now) + Duration::from_secs_f64(n as f64 / rate);
        // Short bursts pass at once.
        std::thread::sleep((paid - now).saturating_sub(Duration::from_millis(60)));
    }
    let _ = from.shutdown(std::net::Shutdown::Both);
    let _ = to.shutdown(std::net::Shutdown::Both);
}

/// The first one waits for the second one with the same number; then what either sends the other gets.
fn relay(mut s: TcpStream, f: &Fields, accounts: &Accounts) -> Result<()> {
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
    let (user, number) = (get("user"), get("number"));
    let known = accounts.all.lock().unwrap().get(user).and_then(|a| a.devices.get(get("device"))).is_some_and(|d| same(&d.token, &hash(get("token"))));
    if !known || !is_hex(number, 32) {
        s.write_all(b"HTTP/1.1 401 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    let key = format!("{user} {number}");
    let other = {
        let mut r = accounts.relays.lock().unwrap();
        match r.waiting.remove(&key) {
            None => {
                if r.waiting.len() < 200 {
                    r.waiting.insert(key, (s, Instant::now()));
                }
                return Ok(());
            }
            Some((other, _)) => {
                if r.open.values().sum::<usize>() >= MAX_RELAYS || r.open.get(user).is_some_and(|n| *n >= MAX_RELAYS_EACH) {
                    return Ok(());
                }
                *r.open.entry(user.into()).or_default() += 1;
                other
            }
        }
    };
    JOINED.fetch_add(1, Relaxed);
    let r = (|| {
        let mut other = other;
        for s in [&mut s, &mut other] {
            s.set_read_timeout(Some(Duration::from_secs(30)))?;
            s.set_nodelay(true)?;
            s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")?;
        }
        let (a, b) = (s.try_clone()?, other.try_clone()?);
        let back = std::thread::Builder::new().stack_size(256 << 10).spawn(move || carry(b, a))?;
        carry(s, other);
        let _ = back.join();
        Ok(())
    })();
    JOINED.fetch_sub(1, Relaxed);
    let mut r2 = accounts.relays.lock().unwrap();
    if let Some(n) = r2.open.get_mut(user) {
        *n -= 1;
        if *n == 0 {
            r2.open.remove(user);
        }
    }
    r
}

// ---------------------------------------------------------------- HTTP

struct Request {
    verb: String,
    fields: Fields,
    from: String,
}

fn read_request(s: &mut TcpStream) -> Result<Request, Answer> {
    let bad = || say(400, "request");
    let mut buf = Vec::new();
    let mut part = [0; 8192];
    let head = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16_384 {
            return Err(bad());
        }
        match s.read(&mut part) {
            Ok(n) if n > 0 => buf.extend_from_slice(&part[..n]),
            _ => return Err(bad()),
        }
    };
    let text = String::from_utf8_lossy(&buf[..head]).into_owned();
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let headers: Vec<(String, &str)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.to_ascii_lowercase(), v.trim())).collect();
    let header = |k: &str| headers.iter().rfind(|h| h.0 == k).map(|h| h.1);
    if first.starts_with("GET /api/relay ") && header("origin").is_none() {
        let fields = ["user", "device", "token", "number"].iter().map(|k| (k.to_string(), header(&format!("x-{k}")).unwrap_or("").into())).collect();
        return Ok(Request { verb: "relay".into(), fields, from: String::new() });
    }
    // Only the program asks here. A browser always says which page a POST comes from.
    let verb = first.strip_prefix("POST /api/").and_then(|r| r.split(' ').next());
    let (Some(verb), None) = (verb, header("origin")) else { return Err(say(404, "request")) };
    let len: usize = header("content-length").and_then(|l| l.parse().ok()).ok_or_else(bad)?;
    if len > MAX_BODY {
        return Err(say(413, "request"));
    }
    let mut body = buf.split_off(head + 4);
    while body.len() < len {
        match s.read(&mut part) {
            Ok(n) if n > 0 => body.extend_from_slice(&part[..n]),
            _ => return Err(bad()),
        }
    }
    body.truncate(len);
    let body = String::from_utf8(body).map_err(|_| bad())?;
    let fields = body.lines().filter_map(|l| l.split_once(' ')).map(|(k, v)| (k.into(), v.into())).collect();
    // The last one was added by the web server in front; those before it are only claimed.
    let from = header("x-forwarded-for").and_then(|v| v.rsplit(',').next()).unwrap_or("").trim().to_owned();
    Ok(Request { verb: verb.into(), fields, from: network(&from) })
}

/// Somebody with IPv6 has at least a /64 to themselves, so that counts as one address.
fn network(from: &str) -> String {
    match from.parse() {
        Ok(std::net::IpAddr::V6(a)) => format!("{:x?}", &a.segments()[..4]),
        _ => from.into(),
    }
}

fn handle(mut s: TcpStream, accounts: &Accounts) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let (status, body) = match read_request(&mut s) {
        Ok(r) if r.verb == "relay" => return relay(s, &r.fields, accounts),
        Ok(r) => accounts.answer(&r.verb, &r.fields, &r.from).unwrap_or_else(|e| {
            eprintln!("{}: {e:#}", r.verb);
            say(500, "server")
        }),
        Err(a) => a,
    };
    write!(s, "HTTP/1.1 {status} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", if status == 200 { "OK" } else { "No" }, body.len())?;
    Ok(())
}

fn serve(l: TcpListener, accounts: Arc<Accounts>) {
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    for s in l.incoming().flatten() {
        if OPEN.fetch_add(1, Relaxed) >= MAX_CONNECTIONS {
            OPEN.fetch_sub(1, Relaxed);
            continue;
        }
        let accounts = accounts.clone();
        let started = std::thread::Builder::new().stack_size(256 << 10).spawn(move || {
            let _ = handle(s, &accounts);
            OPEN.fetch_sub(1, Relaxed);
        });
        if started.is_err() {
            OPEN.fetch_sub(1, Relaxed);
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ensure!(args.len() == 2, "usage: remote-desktop-server PORT FOLDER, or: remote-desktop-server invite FOLDER");
    // For the server's own keeper, also while the service runs.
    if args[0] == "invite" {
        println!("{}", make_invite(args[1].as_ref())?);
        return Ok(());
    }
    let accounts = Arc::new(Accounts::open(args[1].as_ref())?);
    let l = TcpListener::bind(("127.0.0.1", args[0].parse()?))?;
    let a = accounts.clone();
    std::thread::spawn(move || a.watch());
    serve(l, accounts);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(p: &[(&str, &str)]) -> Fields {
        p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn value<'a>(a: &'a Answer, k: &str) -> &'a str {
        a.1.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ')).unwrap_or("")
    }
    fn fresh(name: &str) -> (PathBuf, Arc<Accounts>) {
        let d = std::env::temp_dir().join(format!("rd-server-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        (d.clone(), Arc::new(Accounts::open(&d).unwrap()))
    }

    #[test]
    fn a_whole_account() {
        let (dir, a) = fresh("whole");
        let (user, one, two) = ("a".repeat(64), "1".repeat(32), "2".repeat(32));
        let (auth, bad) = ("b".repeat(64), "c".repeat(64));
        let ask = |verb: &str, p: &[(&str, &str)]| {
            let mut f = fields(p);
            f.insert("user".into(), user.clone());
            a.answer(verb, &f, "1.2.3.4").unwrap()
        };
        let made = ask("create", &[("device", &one), ("auth", &auth), ("sealed", "aa"), ("list", "01")]);
        assert_eq!(made.0, 200);
        let t1 = value(&made, "token").to_owned();
        assert_eq!(ask("create", &[("device", &two), ("auth", &bad), ("sealed", "aa"), ("list", "01")]).0, 403);
        assert_eq!(ask("enter", &[("auth", &bad)]).0, 403);
        assert_eq!(ask("enter", &[]).0, 403);
        assert_eq!(ask("join", &[("auth", &bad), ("device", &two), ("version", "2"), ("list", "02")]).0, 403);
        assert_eq!(value(&ask("enter", &[("auth", &auth)]), "list"), "01");
        assert_eq!(ask("join", &[("auth", &auth), ("device", &two), ("version", "1"), ("list", "02")]).0, 409);
        let joined = ask("join", &[("auth", &auth), ("device", &two), ("version", "2"), ("list", "02")]);
        let t2 = value(&joined, "token").to_owned();
        // One device's token is no use to another one.
        assert_eq!(ask("wait", &[("device", &one), ("token", &t2)]).0, 401);
        assert_eq!(ask("wait", &[("device", &one)]).0, 401);
        let news = ask("wait", &[("device", &one), ("token", &t1), ("version", "1"), ("state", "ff")]);
        assert_eq!((news.0, value(&news, "list")), (200, "02"));
        assert_eq!(value(&ask("wait", &[("device", &one), ("token", &t1), ("version", "2"), ("state", "ff")]), "list"), "");

        // What was written is what is read again.
        let again = Accounts::open(&dir).unwrap();
        assert_eq!(again.all.lock().unwrap()[&user].text().lines().count(), 6);

        // A message goes to the device it is for, once, and only while that is there.
        assert_eq!(ask("send", &[("device", &two), ("token", &t2), ("to", &one), ("text", "abcd")]).0, 200);
        assert_eq!(ask("send", &[("device", &one), ("token", &t1), ("to", &"9".repeat(32)), ("text", "abcd")]).0, 409);
        assert_eq!(value(&ask("wait", &[("device", &two), ("token", &t2), ("version", "2")]), "message"), "");
        assert_eq!(value(&ask("wait", &[("device", &one), ("token", &t1), ("version", "2"), ("state", "ff")]), "message"), format!("{two} abcd"));
        assert_eq!(value(&ask("wait", &[("device", &one), ("token", &t1), ("version", "2"), ("state", "ff")]), "message"), "");

        // A removed device is out at once, also one that is waiting.
        let mark = value(&ask("wait", &[("device", &two), ("token", &t2), ("version", "2")]), "mark").to_owned();
        let (b, u, d, t) = (a.clone(), user.clone(), two.clone(), t2.clone());
        let waiting = std::thread::spawn(move || {
            let mut mark = mark;
            loop {
                let r = b.answer("wait", &fields(&[("user", &u), ("device", &d), ("token", &t), ("version", "2"), ("mark", &mark), ("hold", "20")]), "").unwrap();
                if r.0 != 200 {
                    return r.0;
                }
                mark = value(&r, "mark").into();
            }
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(ask("publish", &[("device", &one), ("token", &t1), ("version", "3"), ("list", "03"), ("remove", &two)]).0, 200);
        assert_eq!(waiting.join().unwrap(), 401);
        assert_eq!(ask("publish", &[("device", &two), ("token", &t2), ("version", "4"), ("list", "04")]).0, 401);

        assert_eq!(ask("password", &[("device", &one), ("token", &t1), ("auth", &bad), ("sealed", "bb")]).0, 200);
        assert_eq!(ask("enter", &[("auth", &auth)]).0, 403);
        assert_eq!(value(&ask("enter", &[("auth", &bad)]), "sealed"), "bb");
        assert_eq!(ask("delete", &[("device", &one), ("token", &t1)]).0, 200);
        assert_eq!(ask("wait", &[("device", &one), ("token", &t1)]).0, 410);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn guessing_gets_slow() {
        let (dir, a) = fresh("guess");
        let (user, auth) = ("d".repeat(64), "e".repeat(64));
        let try_it = |from: &str| a.answer("enter", &fields(&[("user", &user), ("auth", &auth)]), from).unwrap().0;
        assert!((0..20).all(|i| try_it(&i.to_string()) == 403));
        assert_eq!(try_it("another place"), 429);
        let make = |i: u32, from: &str| {
            let code = make_invite(&a.dir).unwrap();
            a.answer("create", &fields(&[("user", &format!("{i:064x}")), ("auth", &auth), ("device", &"1".repeat(32)), ("sealed", "aa"), ("list", "01"), ("invite", &code)]), from).unwrap().0
        };
        assert!((0..10).all(|i| make(i, "x") == 200));
        assert_eq!((make(11, "x"), make(11, "y")), (429, 200));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_owner_lets_people_in() {
        let (dir, a) = fresh("invite");
        let auth = "e".repeat(64);
        let make = |a: &Accounts, who: &str, code: &str| a.answer("create", &fields(&[("user", &who.repeat(64)), ("auth", &auth), ("device", &"1".repeat(32)), ("sealed", "aa"), ("list", "01"), ("invite", code)]), who).unwrap();
        let ask = |a: &Accounts, verb: &str, who: &str, token: &str| a.answer(verb, &fields(&[("user", &who.repeat(64)), ("device", &"1".repeat(32)), ("token", token)]), who).unwrap();
        let owner = make(&a, "a", "");
        let token = value(&owner, "token").to_owned();
        assert_eq!(owner.0, 200);
        for code in ["", "x", "../owner", &"0".repeat(32)] {
            assert_eq!(value(&make(&a, "b", code), "error"), "invite");
        }
        // A stranger is not told that a name exists.
        assert_eq!(value(&make(&a, "a", ""), "error"), "invite");
        let code = value(&ask(&a, "invite", "a", &token), "invite").to_owned();
        assert_eq!(ask(&a, "invite", "a", "wrong").0, 401);
        assert_eq!(value(&ask(&a, "wait", "a", &token), "invites"), "1");
        // A name that is taken does not use it up; an account does.
        assert_eq!(value(&make(&a, "a", &code), "error"), "taken");
        let guest = make(&a, "b", &code);
        assert_eq!((guest.0, value(&make(&a, "c", &code), "error")), (200, "invite"));
        assert_eq!(value(&ask(&a, "wait", "a", &token), "invites"), "0");
        // Guests invite nobody and are not told about invites.
        let theirs = value(&guest, "token").to_owned();
        assert_eq!((ask(&a, "invite", "b", &theirs).0, ask(&a, "uninvite", "b", &theirs).0), (403, 403));
        assert!(!ask(&a, "wait", "b", &theirs).1.contains("invites"));
        // Taken back, and too old.
        let code = value(&ask(&a, "invite", "a", &token), "invite").to_owned();
        assert_eq!(value(&ask(&a, "uninvite", "a", &token), "invites"), "0");
        assert_eq!(make(&a, "c", &code).0, 403);
        let code = make_invite(&dir).unwrap();
        let f = fs::File::options().write(true).open(invite_file(&dir, &code).unwrap()).unwrap();
        f.set_modified(std::time::SystemTime::now() - INVITE_LASTS - Duration::from_secs(9)).unwrap();
        drop(f);
        assert_eq!(make(&a, "c", &code).0, 403);
        // The owner stays the owner, through a restart and after deleting the account.
        assert_eq!(ask(&a, "delete", "a", &token).0, 200);
        assert_eq!(ask(&a, "delete", "b", &theirs).0, 200);
        let again = Accounts::open(&dir).unwrap();
        assert_eq!((make(&again, "c", "").0, make(&again, "a", "").0), (403, 200));
        // A folder from before there were owners.
        fs::remove_file(dir.join("owner")).unwrap();
        assert_eq!(*Accounts::open(&dir).unwrap().owner.lock().unwrap(), "a".repeat(64));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_odd_gets_into_a_file() {
        let (dir, a) = fresh("odd");
        for (k, v) in [("user", "../../x"), ("device", "zz"), ("list", "0g"), ("sealed", "0"), ("state", "XY")] {
            let mut f = fields(&[("user", &"a".repeat(64)), ("auth", &"b".repeat(64)), ("device", &"1".repeat(32)), ("sealed", "aa"), ("list", "01")]);
            f.insert(k.into(), v.into());
            assert_eq!(a.answer("create", &f, "").unwrap().0, 400, "{k}");
        }
        assert_eq!(network("2001:db8:1:2:3::4"), network("2001:db8:1:2:9::9"));
        let _ = fs::remove_dir_all(dir);
    }
}