//! The account: one list of devices, shared by all of them.
//!
//! Every account has a random secret that only its devices know. The list is encrypted with it, and
//! the server keeps the secret itself only sealed with a key made from the password. So the server can
//! neither read the list nor add to it. Two devices on the list get the key for their connection from
//! each other's public keys, which stands in for pairing with a PIN.
use crate::net::{self, Id, Key, log};
use crate::{agent, stream};
use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use x25519_dalek::{PublicKey, StaticSecret};

#[derive(Clone, PartialEq, Debug)]
pub struct Member {
    pub id: Id,
    public: Key,
    pub name: String,
}

#[derive(Clone)]
pub struct Account {
    pub name: String,
    secret: Key,
    /// What the server knows this device by.
    token: String,
    private: Key,
    version: u64,
    pub members: Vec<Member>,
}

/// What the server last said about the others.
#[derive(Default)]
struct Live {
    on: HashMap<Id, bool>,
    /// When it last answered.
    heard: Option<Instant>,
    /// Invites that still work, if this is the account that may give them out.
    invites: Option<u32>,
}

static ACCOUNT: Mutex<Option<Account>> = Mutex::new(None);
static CHANGED: Condvar = Condvar::new();
static LIVE: Mutex<Option<Live>> = Mutex::new(None);
/// One change of the list at a time.
static WORKING: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------- keys

fn digest(parts: &[&[u8]]) -> Key {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize().into()
}

/// What stands for the account on the server.
fn user(name: &str) -> String {
    net::hex(&digest(&[b"remote-desktop user", name.as_bytes()]))
}

/// Proves the password to the server, and opens the secret. Slow on purpose, as the server's owner
/// could otherwise try many passwords.
fn stretch(name: &str, password: &str) -> Result<(String, Key)> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(64 << 10, 3, 1, Some(64)).map_err(|e| anyhow!("{e}"))?;
    let mut out = [0; 64];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), &digest(&[b"remote-desktop salt", name.as_bytes()]), &mut out)
        .map_err(|e| anyhow!("{e}"))?;
    Ok((net::hex(&out[..32]), out[32..].try_into()?))
}

/// `about` has to be the same for opening, so nothing can be passed off as something else.
fn seal(key: &Key, about: &str, text: &[u8]) -> Result<String> {
    let nonce: [u8; 24] = rand::random();
    let sealed = XChaCha20Poly1305::new(&(*key).into()).encrypt(&XNonce::from(nonce), Payload { msg: text, aad: about.as_bytes() }).map_err(|_| anyhow!("encryption failed"))?;
    Ok(net::hex(&[&nonce[..], &sealed].concat()))
}

fn unseal(key: &Key, about: &str, hex: &str) -> Result<Vec<u8>> {
    ensure!(hex.len() >= 48 && hex.len() % 2 == 0 && hex.is_ascii(), "too short");
    let b = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect::<Result<Vec<_>, _>>()?;
    let nonce: [u8; 24] = b[..24].try_into()?;
    XChaCha20Poly1305::new(&(*key).into()).decrypt(&XNonce::from(nonce), Payload { msg: &b[24..], aad: about.as_bytes() }).map_err(|_| anyhow!("not made by one of the account's devices"))
}

impl Account {
    fn key(&self, what: &str) -> Key {
        digest(&[b"remote-desktop key", what.as_bytes(), &self.secret])
    }

    fn sealed_list(&self) -> Result<String> {
        let text: String = self.members.iter().map(line).collect();
        seal(&self.key("list"), &format!("list {}", self.version), text.as_bytes())
    }

    fn open_list(&self, version: u64, list: &str) -> Result<Vec<Member>> {
        let text = String::from_utf8(unseal(&self.key("list"), &format!("list {version}"), list)?)?;
        Ok(text.lines().filter_map(member).collect())
    }

    /// The key for connections with a device of the list, the same on both.
    fn shared(&self, me: &Id, m: &Member) -> Key {
        let both = StaticSecret::from(self.private).diffie_hellman(&PublicKey::from(m.public));
        let (a, b) = if *me < m.id { (me, &m.id) } else { (&m.id, me) };
        digest(&[b"remote-desktop pair", both.as_bytes(), a, b])
    }

    fn text(&self) -> String {
        let mut t = format!("name {}\nsecret {}\ntoken {}\nprivate {}\nversion {}\n", self.name, net::hex(&self.secret), self.token, net::hex(&self.private), self.version);
        t.extend(self.members.iter().map(|m| format!("device {}", line(m))));
        t
    }
}

fn line(m: &Member) -> String {
    format!("{} {} {}\n", net::hex(&m.id), net::hex(&m.public), m.name)
}

fn member(l: &str) -> Option<Member> {
    let mut p = l.splitn(3, ' ');
    Some(Member { id: net::unhex(p.next()?)?, public: net::unhex(p.next()?)?, name: net::clean_name(p.next()?.as_bytes()) })
}

fn read(text: &str) -> Option<Account> {
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' '));
    Some(Account {
        name: get("name")?.into(),
        secret: net::unhex(get("secret")?)?,
        token: get("token")?.into(),
        private: net::unhex(get("private")?)?,
        version: get("version")?.parse().ok()?,
        members: text.lines().filter_map(|l| member(l.strip_prefix("device ")?)).collect(),
    })
}

// ---------------------------------------------------------------- on this computer

fn file() -> PathBuf {
    net::data_dir().join("account")
}

/// The account as saved, for the parts of the app that run on their own.
pub fn saved() -> Option<Account> {
    read(&std::fs::read_to_string(file()).ok()?)
}

pub fn current() -> Option<Account> {
    ACCOUNT.lock().unwrap().clone()
}

/// The account and all pairings as they are at one moment.
pub fn with_peers() -> (Option<Account>, Vec<net::Peer>) {
    let a = ACCOUNT.lock().unwrap();
    (a.clone(), net::peers())
}

pub fn is_member(id: &Id) -> bool {
    saved().is_some_and(|a| a.members.iter().any(|m| m.id == *id))
}

/// Whether the server answers at the moment, and whether it says that a device is on.
pub fn is_reached() -> bool {
    LIVE.lock().unwrap().as_ref().and_then(|l| l.heard).is_some_and(|t| t.elapsed() < Duration::from_secs(60))
}
pub fn is_on(id: &Id) -> bool {
    is_reached() && LIVE.lock().unwrap().as_ref().is_some_and(|l| l.on.get(id) == Some(&true))
}

pub fn invites() -> Option<u32> {
    LIVE.lock().unwrap().as_ref().and_then(|l| l.invites)
}

/// Puts an account, or none, in place of what is there: the file, the pairings, who is connected.
fn put(new: Option<Account>) -> Result<()> {
    let me = net::my_id()?;
    let mut now = ACCOUNT.lock().unwrap();
    let ids = |a: &Option<Account>| -> Vec<Id> { a.iter().flat_map(|a| a.members.iter().map(|m| m.id)).filter(|i| *i != me).collect() };
    let (before, after) = (ids(&now), ids(&new));
    let peers: Vec<(Id, Key, String)> = new.iter().flat_map(|a| a.members.iter().filter(|m| m.id != me).map(|m| (m.id, a.shared(&me, m), m.name.clone()))).collect();
    match &new {
        Some(a) => net::write_private(&file(), &a.text())?,
        None if file().exists() => std::fs::remove_file(file())?,
        None => {}
    }
    net::set_members(&peers, &before)?;
    *now = new;
    drop(now);
    CHANGED.notify_all();
    if let Some(s) = stream::current().filter(|s| before.contains(&s.id) && !after.contains(&s.id)) {
        s.end();
    }
    Ok(())
}

// ---------------------------------------------------------------- the server

struct Reply {
    status: u16,
    text: String,
}

impl Reply {
    fn get(&self, k: &str) -> &str {
        self.text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ')).unwrap_or("")
    }
    fn ok(self) -> Result<Reply> {
        if self.status == 200 {
            return Ok(self);
        }
        bail!(match self.get("error") {
            "wrong" => "There is no account with this name and password.",
            "slow" => "Too many attempts. Try again in ten minutes.",
            "taken" => "This name is taken. Choose another one, or sign in if it is yours.",
            "invite" => "Only people with an invite can create an account here. An invite works once, for seven days. Ask for a new one if yours no longer works.",
            "invites" => "There are too many open invites. Cancel them first.",
            "owner" => "Only the owner of this site can invite people.",
            "busy" => "No more accounts can be made right now. Try again in an hour.",
            "full" => "Your account has as many devices as it can hold. Remove one first.",
            "removed" | "deleted" => "This computer was signed out of your account.",
            _ => "Your account does not answer properly right now. Try again in a moment.",
        })
    }
}

fn site() -> String {
    std::env::var("REMOTE_DESKTOP_ACCOUNTS").ok().filter(|_| cfg!(feature = "dev")).unwrap_or_else(|| agent::SITE.into())
}

fn ask(verb: &str, fields: &[(&str, &str)], wait: Duration) -> Result<Reply> {
    use std::sync::OnceLock;
    static HTTP: OnceLock<ureq::Agent> = OnceLock::new();
    // The other choice is twice the size and only adds protection against quantum computers.
    #[allow(deprecated)]
    let tls = || ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider())).build();
    let http = HTTP.get_or_init(|| ureq::Agent::config_builder().tls_config(tls()).http_status_as_error(false).max_redirects(0).user_agent("remote-desktop").timeout_connect(Some(Duration::from_secs(8))).build().new_agent());
    let body: String = fields.iter().map(|(k, v)| format!("{k} {v}\n")).collect();
    let mut r = http
        .post(format!("{}/api/{verb}", site()))
        .config()
        .timeout_global(Some(wait + Duration::from_secs(12)))
        .build()
        .send(&body)
        .map_err(|e| anyhow!("Your account cannot be reached. Check this computer's internet connection. ({e})"))?;
    Ok(Reply { status: r.status().as_u16(), text: r.body_mut().read_to_string()? })
}

const NOW: Duration = Duration::ZERO;

// ---------------------------------------------------------------- signing in and out

/// Names are the same however they are typed.
fn tidy(name: &str) -> Result<String> {
    let name = name.trim().to_lowercase();
    ensure!((3..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control), "The name needs 3 to 64 characters.");
    Ok(name)
}

fn good(password: &str) -> Result<()> {
    ensure!(password.chars().count() >= 10, "The password needs at least 10 characters. It opens all your computers.");
    ensure!(password.len() <= 1000, "That password is too long.");
    Ok(())
}

pub fn create(name: &str, password: &str, invite: &str) -> Result<()> {
    let name = tidy(name)?;
    good(password)?;
    ensure!(!password.to_lowercase().contains(&name), "The password must not contain the name.");
    let _one = WORKING.lock().unwrap();
    ensure!(current().is_none(), "This computer is signed in already.");
    let (auth, key) = stretch(&name, password)?;
    let (private, secret): (Key, Key) = (rand::random(), rand::random());
    let me = Member { id: net::my_id()?, public: PublicKey::from(&StaticSecret::from(private)).to_bytes(), name: net::my_name() };
    let mut a = Account { name, secret, token: String::new(), private, version: 1, members: vec![me.clone()] };
    let r = ask("create", &[("user", &user(&a.name)), ("device", &net::hex(&me.id)), ("auth", &auth), ("sealed", &seal(&key, "secret", &secret)?), ("list", &a.sealed_list()?), ("invite", invite)], NOW)?.ok()?;
    a.token = r.get("token").into();
    put(Some(a))?;
    log("account made");
    Ok(())
}

pub fn sign_in(name: &str, password: &str) -> Result<()> {
    let name = tidy(name)?;
    let _one = WORKING.lock().unwrap();
    ensure!(current().is_none(), "This computer is signed in already.");
    let (auth, key) = stretch(&name, password)?;
    let private: Key = rand::random();
    let me = Member { id: net::my_id()?, public: PublicKey::from(&StaticSecret::from(private)).to_bytes(), name: net::my_name() };
    let user = user(&name);
    for _ in 0..5 {
        let r = ask("enter", &[("user", &user), ("auth", &auth)], NOW)?.ok()?;
        let secret: Key = unseal(&key, "secret", r.get("sealed"))?.try_into().map_err(|_| anyhow!("damaged account"))?;
        let mut a = Account { name: name.clone(), secret, token: String::new(), private, version: r.get("version").parse()?, members: vec![] };
        a.members = a.open_list(a.version, r.get("list")).context("The account's list was changed by somebody else")?;
        // Signing in again keeps the name it was given before.
        match a.members.iter_mut().find(|m| m.id == me.id) {
            Some(m) => m.public = me.public,
            None => a.members.push(me.clone()),
        }
        a.version += 1;
        let r = ask("join", &[("user", &user), ("auth", &auth), ("device", &net::hex(&me.id)), ("version", &a.version.to_string()), ("list", &a.sealed_list()?)], NOW)?;
        // Another device changed the list just now.
        if r.status == 409 {
            continue;
        }
        a.token = r.ok()?.get("token").into();
        put(Some(a))?;
        log("signed in");
        return Ok(());
    }
    bail!("Your account is busy. Try again in a moment.")
}

fn signed_in() -> Result<(Account, String, String)> {
    let a = current().context("This computer is not signed in.")?;
    let (u, me) = (user(&a.name), net::hex(&net::my_id()?));
    Ok((a, u, me))
}

/// Changes the list for every device. `remove` also signs that one out.
fn publish(change: impl Fn(&mut Vec<Member>), remove: Option<Id>) -> Result<Account> {
    for _ in 0..5 {
        let (mut a, user, me) = signed_in()?;
        change(&mut a.members);
        a.version += 1;
        let out = remove.map(|i| net::hex(&i)).unwrap_or_default();
        let r = ask("publish", &[("user", &user), ("device", &me), ("token", &a.token), ("version", &a.version.to_string()), ("list", &a.sealed_list()?), ("remove", &out)], NOW)?;
        if r.status == 409 {
            touch("", 0, NOW)?;
            continue;
        }
        r.ok()?;
        return Ok(a);
    }
    bail!("Your account is busy. Try again in a moment.")
}

pub fn rename(id: &Id, name: &str) -> Result<()> {
    let _one = WORKING.lock().unwrap();
    let name = net::clean_name(name.as_bytes());
    let a = publish(|l| l.iter_mut().filter(|m| m.id == *id).for_each(|m| m.name = name.clone()), None)?;
    put(Some(a))
}

/// Takes a device off the list. It is signed out as soon as it is online.
pub fn remove(id: &Id) -> Result<()> {
    if *id == net::my_id()? {
        return sign_out();
    }
    let _one = WORKING.lock().unwrap();
    let a = publish(|l| l.retain(|m| m.id != *id), Some(*id))?;
    put(Some(a))
}

pub fn sign_out() -> Result<()> {
    let _one = WORKING.lock().unwrap();
    let me = net::my_id()?;
    publish(|l| l.retain(|m| m.id != me), Some(me))?;
    log("signed out");
    put(None)
}

/// Any computer that is signed in may do this: it is the way back in for a forgotten password.
pub fn set_password(password: &str) -> Result<()> {
    good(password)?;
    let _one = WORKING.lock().unwrap();
    let (a, user, me) = signed_in()?;
    ensure!(!password.to_lowercase().contains(&a.name), "The password must not contain the name.");
    let (auth, key) = stretch(&a.name, password)?;
    ask("password", &[("user", &user), ("device", &me), ("token", &a.token), ("auth", &auth), ("sealed", &seal(&key, "secret", &a.secret)?)], NOW)?.ok()?;
    log("password changed");
    Ok(())
}

/// A code with which one other person can make an account of their own, or with `cancel` none: then
/// those given out so far stop working.
pub fn invite(cancel: bool) -> Result<String> {
    let (a, user, me) = signed_in()?;
    let r = ask(if cancel { "uninvite" } else { "invite" }, &[("user", &user), ("device", &me), ("token", &a.token)], NOW)?.ok()?;
    if let Some(l) = LIVE.lock().unwrap().as_mut() {
        l.invites = r.get("invites").parse().ok();
    }
    Ok(r.get("invite").into())
}

/// For all devices.
pub fn delete() -> Result<()> {
    let _one = WORKING.lock().unwrap();
    let (a, user, me) = signed_in()?;
    ask("delete", &[("user", &user), ("device", &me), ("token", &a.token)], NOW)?.ok()?;
    log("account deleted");
    put(None)
}

// ---------------------------------------------------------------- between the devices

/// What the server wants to see for joining two connections: its address, the account, this device, its token.
pub fn pass() -> Result<(String, String, String, String)> {
    let (a, user, me) = signed_in()?;
    Ok((site(), user, me, a.token))
}

/// Sends a short message to a device that is on. The server passes it on but cannot read it.
pub fn tell(to: &Id, text: &str) -> Result<()> {
    let (a, user, me) = signed_in()?;
    let to = net::hex(to);
    let sealed = seal(&a.key("message"), &format!("message {me} {to}"), text.as_bytes())?;
    let r = ask("send", &[("user", &user), ("device", &me), ("token", &a.token), ("to", &to), ("text", &sealed)], NOW)?;
    ensure!(r.status != 409, "it is not online");
    r.ok().map(drop)
}

// ---------------------------------------------------------------- staying in touch

/// Tells the others where this computer is and hears about them. Returns the mark to wait from.
fn touch(state: &str, mark: u64, hold: Duration) -> Result<u64> {
    let (a, user, me) = signed_in()?;
    let fields = [("user", &*user), ("device", &me), ("token", &a.token), ("state", state), ("version", &a.version.to_string()), ("mark", &mark.to_string()), ("hold", &hold.as_secs().to_string())];
    let r = ask("wait", &fields, hold)?;
    if matches!(r.status, 401 | 410) {
        // Unless it signed in again in the meantime.
        if current().is_some_and(|now| now.token == a.token) {
            log("this computer was signed out of its account");
            put(None)?;
        }
        bail!("signed out");
    }
    let r = r.ok()?;
    let mut live = Live { heard: Some(Instant::now()), invites: r.get("invites").parse().ok(), ..Default::default() };
    let mut places = Vec::new();
    for l in r.text.lines().filter_map(|l| l.strip_prefix("device ")) {
        let mut p = l.splitn(3, ' ');
        let Some(id) = p.next().and_then(net::unhex::<16>) else { continue };
        live.on.insert(id, p.next() == Some("on"));
        // The id is part of what was sealed, so the server cannot swap two devices.
        let place = p.next().filter(|s| !s.is_empty()).and_then(|s| unseal(&a.key("state"), &format!("state {}", net::hex(&id)), s).ok());
        places.extend(place.and_then(|p| Some((id, String::from_utf8(p).ok()?))));
    }
    *LIVE.lock().unwrap() = Some(live);
    let version: u64 = r.get("version").parse()?;
    if version > a.version && !r.get("list").is_empty() {
        let members = a.open_list(version, r.get("list")).context("the account's list")?;
        let mut now = ACCOUNT.lock().unwrap().clone().filter(|n| n.token == a.token && n.version < version);
        if let Some(n) = &mut now {
            let new: Vec<String> = members.iter().filter(|m| !n.members.iter().any(|o| o.id == m.id)).map(|m| m.name.clone()).collect();
            (n.version, n.members) = (version, members);
            put(now)?;
            for name in &new {
                log(&format!("{name} signed in to the account"));
            }
            if !new.is_empty() {
                // Showing it takes a while on Windows.
                std::thread::spawn(move || crate::client::notify(&format!("{} was added to your account. If that was not you, remove it on the page and change your password.", new.join(", "))));
            }
        }
    }
    let me = net::my_id()?;
    for (id, place) in places.iter().filter(|p| p.0 != me) {
        if let Some(p) = net::devices().into_iter().find(|p| p.id == *id) {
            let _ = crate::client::learn(&p, place.split(','));
            crate::wake::learn(id, place.split(','));
        }
    }
    for l in r.text.lines().filter_map(|l| l.strip_prefix("message ")) {
        let Some((from, sealed)) = l.split_once(' ') else { continue };
        let text = unseal(&a.key("message"), &format!("message {from} {}", net::hex(&me)), sealed).ok().and_then(|t| String::from_utf8(t).ok());
        if let (Some(id), Some(text)) = (net::unhex(from), text) {
            crate::far::heard(id, text);
        }
    }
    Ok(r.get("mark").parse().unwrap_or(0))
}

/// Runs in the background app for as long as it does.
pub fn keep_in_touch() {
    match std::fs::read_to_string(file()) {
        Ok(t) => {
            *ACCOUNT.lock().unwrap() = read(&t);
            if current().is_none() {
                log("the saved sign-in is damaged");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log(&format!("account: {e}")),
    }
    std::thread::spawn(|| {
        let (mut mark, mut told, mut failed) = (0, String::new(), 0u64);
        // Sealed once per place: another text each time would look like news to the others.
        let mut state = (String::new(), String::new());
        loop {
            let Some(a) = current() else {
                *LIVE.lock().unwrap() = None;
                let g = ACCOUNT.lock().unwrap();
                drop(CHANGED.wait_while(g, |a| a.is_none()).unwrap());
                (mark, failed, state) = (0, 0, Default::default());
                continue;
            };
            let place = crate::wake::my_places();
            let about = format!("{} {place}", a.token);
            if state.0 != about {
                let sealed = net::my_id().and_then(|me| seal(&a.key("state"), &format!("state {}", net::hex(&me)), place.as_bytes()));
                state = (about, sealed.unwrap_or_default());
            }
            match touch(&state.1, mark, Duration::from_secs(25)) {
                Ok(m) => (mark, failed) = (m, 0),
                Err(e) => {
                    let e = format!("{e:#}");
                    if e != told {
                        log(&format!("account: {e}"));
                        told = e;
                    }
                    failed += 1;
                    // Spread out, so that not all devices come back in the same second.
                    std::thread::sleep(Duration::from_millis((failed * 2000).min(30_000) + rand::random_range(0..2000)));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(private: Key) -> Account {
        Account { name: "me".into(), secret: [7; 32], token: "t".into(), private, version: 3, members: vec![] }
    }
    fn on(a: &Account, id: Id, name: &str) -> Member {
        Member { id, public: PublicKey::from(&StaticSecret::from(a.private)).to_bytes(), name: name.into() }
    }

    #[test]
    fn two_devices_get_the_same_key() {
        let (a, b, c) = (account([1; 32]), account([2; 32]), account([3; 32]));
        let (ia, ib) = ([1; 16], [2; 16]);
        assert_eq!(a.shared(&ia, &on(&b, ib, "b")), b.shared(&ib, &on(&a, ia, "a")));
        assert_ne!(a.shared(&ia, &on(&b, ib, "b")), c.shared(&ib, &on(&a, ia, "a")));
    }

    #[test]
    fn only_devices_make_lists() {
        let mut a = account([1; 32]);
        a.members = vec![on(&a, [1; 16], "one"), on(&a, [2; 16], "Café two")];
        let l = a.sealed_list().unwrap();
        assert_eq!(a.open_list(3, &l).unwrap(), a.members);
        // An older list cannot be handed out as a newer one, nor one from another account.
        assert!(a.open_list(4, &l).is_err());
        let other = Account { secret: [8; 32], ..a.clone() };
        assert!(other.open_list(3, &l).is_err());
        assert!(a.open_list(3, &(l[..l.len() - 2].to_owned() + "00")).is_err() || l.ends_with("00"));
        assert_eq!(read(&a.text()).unwrap().text(), a.text());
    }

    #[test]
    fn passwords() {
        let (a, k) = stretch("me", "correct horse").unwrap();
        assert_eq!((a.clone(), k), stretch("me", "correct horse").unwrap());
        assert_ne!(a, stretch("you", "correct horse").unwrap().0);
        assert_ne!(a, net::hex(&k));
        assert_eq!(tidy("  Me@Home ").unwrap(), "me@home");
        assert!(tidy("ab").is_err() && good("short").is_err() && good("long enough").is_ok());
    }
}