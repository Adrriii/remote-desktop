//! Keeps this computer up to date by itself. New versions always come from the site, never from
//! another device, and count only with the maker's signature.
use crate::net::{self, log};
use crate::{agent, stream};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const VERSION: &str = match option_env!("REMOTE_DESKTOP_VERSION") {
    // Only for trying out updates.
    Some(v) if cfg!(feature = "dev") => v,
    _ => env!("CARGO_PKG_VERSION"),
};
/// Its other half signs releases and is not in this repository.
const KEY: &str = "6a8e6011b6c6e60c8ab54fab9c10675e47f8e8538cfb4b9330748c94cd18c7d1";
const MINE: &str = if cfg!(windows) { "windows" } else { "linux" };
const EVERY: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(300);

fn dev_setting(name: &str) -> Option<String> {
    if cfg!(feature = "dev") { std::env::var(name).ok() } else { None }
}

fn site() -> String {
    dev_setting("REMOTE_DESKTOP_UPDATE_FROM").unwrap_or_else(|| agent::SITE.into())
}

// ---------------------------------------------------------------- what is offered

/// The site's `update` file: the signature on the first line, over everything after it.
struct Offer {
    version: String,
    hash: String,
    size: u64,
}

fn number(v: &str) -> Option<[u32; 3]> {
    let mut p = v.trim().split('.').map(|n| n.parse().ok());
    let n = [p.next()??, p.next()??, p.next()??];
    p.next().is_none().then_some(n)
}

pub fn is_newer(v: &str, than: &str) -> bool {
    matches!((number(v), number(than)), (Some(a), Some(b)) if a > b)
}

fn bytes<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let hex = hex.trim();
    if hex.len() != N * 2 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn read_offer(text: &str, key: &str) -> Result<Offer> {
    use ed25519_dalek::{Signature, VerifyingKey};
    let (signature, body) = text.split_once('\n').context("not an update file")?;
    let key = VerifyingKey::from_bytes(&bytes(key).context("no key")?)?;
    key.verify_strict(body.as_bytes(), &Signature::from_bytes(&bytes(signature).context("no signature")?)).map_err(|_| anyhow::anyhow!("the update is not signed by its maker"))?;
    let line = |name: &str| body.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).context("incomplete update file");
    let (hash, size) = line(MINE)?.split_once(' ').context("incomplete update file")?;
    Ok(Offer { version: line("version")?.into(), hash: hash.into(), size: size.parse()? })
}

/// The version that `offer` is about, if it is newer than this one and `program` is really it.
pub fn check(offer: &str, program: &[u8]) -> Result<String> {
    let o = read_offer(offer, &my_key())?;
    ensure!(is_newer(&o.version, VERSION), "not newer");
    ensure!(program.len() as u64 == o.size && hash(program) == o.hash, "not the program it says");
    Ok(o.version)
}

fn my_key() -> String {
    dev_setting("REMOTE_DESKTOP_UPDATE_KEY").unwrap_or_else(|| KEY.into())
}

fn hash(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

impl Offer {
    fn fits(&self, file: &Path) -> bool {
        std::fs::metadata(file).is_ok_and(|m| m.len() == self.size) && std::fs::read(file).is_ok_and(|d| hash(&d) == self.hash)
    }
}

// ---------------------------------------------------------------- fetching

fn folder() -> PathBuf {
    if cfg!(windows) || std::env::var_os("REMOTE_DESKTOP_DIR").is_some() { net::data_dir().join("update") } else { net::home().join(".local/share/remote-desktop") }
}

fn program_file() -> PathBuf {
    folder().join(if cfg!(windows) { "remote-desktop.exe" } else { "remote-desktop" })
}

/// With the system's own tool, which knows its certificates and proxies.
fn fetch(path: &str, to: &Path, most: u64) -> Result<()> {
    let url = format!("{}/{path}", site());
    let to = to.to_str().context("odd folder name")?;
    let kinds = if url.starts_with("http://") { "=http" } else { "=https" };
    let most = most.to_string();
    let curl = ["-fsS", "--proto", kinds, "--connect-timeout", "15", "--max-time", "600", "--max-filesize", &most, "-o", to, &url];
    let tools: &[(PathBuf, &[&str])] = if cfg!(windows) {
        &[(PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"System32\curl.exe"), &curl)]
    } else {
        &[("curl".into(), &curl), ("wget".into(), &["-q", "--timeout=30", "--tries=1", "-O", to, &url])]
    };
    for (tool, args) in tools {
        let mut c = Command::new(tool);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // no console window
        match c.args(*args).stdin(Stdio::null()).output() {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => bail!("{path}: {}", String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("not reachable")),
            Err(_) => {}
        }
    }
    bail!("updating needs curl or wget")
}

/// Gets the newest version ready. None when this is it already.
fn prepare() -> Result<Option<String>> {
    let dir = folder();
    std::fs::create_dir_all(&dir)?;
    let (list, part) = (dir.join("update.new"), dir.join("program.new"));
    fetch("update", &list, 4096)?;
    let text = std::fs::read_to_string(&list)?;
    let offer = read_offer(&text, &my_key())?;
    if !is_newer(&offer.version, VERSION) {
        return Ok(None);
    }
    if has_failed(&offer.version) {
        bail!("{} did not start on this computer; waiting for the next one", offer.version);
    }
    let file = program_file();
    if !offer.fits(&file) {
        say(State::Fetching);
        fetch(&format!("download/{}", if cfg!(windows) { "remote-desktop.exe" } else { "remote-desktop-linux" }), &part, offer.size)?;
        ensure!(offer.fits(&part), "the download of {} is not complete yet", offer.version);
        #[cfg(unix)]
        std::fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        std::fs::rename(&part, &file)?;
    }
    std::fs::rename(&list, dir.join("update"))?;
    Ok(Some(offer.version))
}

// ---------------------------------------------------------------- when

#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Fetching,
    /// Ready, but somebody is connected.
    Waiting,
}
static STATE: Mutex<State> = Mutex::new(State::Idle);
static SOON: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

fn say(s: State) {
    *STATE.lock().unwrap() = s;
}

/// For the page.
pub fn state() -> &'static str {
    match *STATE.lock().unwrap() {
        State::Idle => "",
        State::Fetching => "fetching",
        State::Waiting => "waiting",
    }
}

/// Looks again now, as another device or the page knows of a newer version.
pub fn soon() {
    *SOON.0.lock().unwrap() = true;
    SOON.1.notify_all();
}

/// Another device told its version.
pub fn heard_of(version: &str) {
    if is_newer(version, VERSION) {
        soon();
    }
}

/// Runs in the background app: checks when it starts, regularly, and when asked.
pub fn keep_current() {
    std::thread::spawn(|| {
        clean_up();
        let mut told = String::new();
        loop {
            let wait = match prepare() {
                Ok(None) => EVERY,
                Ok(Some(v)) => {
                    // Whoever is connected is not interrupted.
                    while stream::current().is_some() {
                        say(State::Waiting);
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    log(&format!("updating from {VERSION} to {v}"));
                    let r = apply(&v);
                    // Only gets here when it did not work.
                    note_failure(&v);
                    log(&format!("update to {v}: {}", r.err().map(|e| format!("{e:#}")).unwrap_or_default()));
                    EVERY
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    if e != told {
                        log(&format!("update: {e}"));
                        told = e;
                    }
                    RETRY
                }
            };
            say(State::Idle);
            let began = Instant::now();
            let asked = SOON.0.lock().unwrap();
            let (mut asked, _) = SOON.1.wait_timeout_while(asked, wait, |a| !*a).unwrap();
            *asked = false;
            drop(asked);
            // However often it is asked, the site hears from it at most once a minute.
            let least = Duration::from_secs(if net::trial() { 1 } else { 60 });
            std::thread::sleep(least.saturating_sub(began.elapsed()));
        }
    });
}

// ---------------------------------------------------------------- versions that do not start

fn failures() -> PathBuf {
    folder().join("failed")
}
fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
/// Three times is enough. Windows waits half a day between them; on Linux a start counts until it
/// has gone well.
fn has_failed(version: &str) -> bool {
    let text = std::fs::read_to_string(failures()).unwrap_or_default();
    let times: Vec<u64> = text.lines().filter_map(|l| l.strip_prefix(version)?.strip_prefix(' ')?.parse().ok()).collect();
    times.len() >= 3 || cfg!(windows) && times.iter().any(|t| now().saturating_sub(*t) < 12 * 3600)
}
pub fn note_failure(version: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(folder());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(failures()) {
        let _ = writeln!(f, "{version} {}", now());
    }
}

// ---------------------------------------------------------------- putting it in place

/// The new program puts itself in place of this one and starts, or brings this one back.
#[cfg(windows)]
fn apply(version: &str) -> Result<()> {
    let file = program_file();
    // The standby in place of the app comes here too.
    if crate::service::installed() || crate::host::standing_by() {
        note_failure(version); // taken back once it runs
        crate::service::replace(&std::fs::read_to_string(folder().join("update"))?, &file)?;
        std::thread::sleep(Duration::from_secs(60));
        bail!("the new version did not take over")
    }
    Command::new(&file).arg("apply-update").spawn().context("could not start it")?;
    // It asks this program to quit within moments.
    std::thread::sleep(Duration::from_secs(if net::trial() { 15 } else { 60 }));
    bail!("the new version did not take over")
}

#[cfg(windows)]
fn clean_up() {
    // This version is in place, so its download has done its work.
    if !std::fs::read_to_string(folder().join("update")).ok().and_then(|t| read_offer(&t, &my_key()).ok()).is_some_and(|o| is_newer(&o.version, VERSION)) {
        for f in [program_file(), folder().join("update")] {
            let _ = std::fs::remove_file(f);
        }
    }
    crate::install::remove_leftovers();
    let mine = format!("{VERSION} ");
    if std::fs::read_to_string(failures()).is_ok_and(|t| t.lines().any(|l| l.starts_with(&mine))) {
        let _ = std::fs::remove_file(failures());
    }
}

/// Installed programs belong to the system, and replacing them would ask for the password each time.
/// So the new version runs from the person's own folder: see `run_newest`.
#[cfg(target_os = "linux")]
fn apply(version: &str) -> Result<()> {
    // The service first, which checks it for itself. It ends whatever stands in for the app.
    if crate::system::installed() {
        crate::system::replace(&std::fs::read_to_string(folder().join("update"))?, &program_file())?;
        if crate::system::standing_by() {
            std::thread::sleep(Duration::from_secs(60));
            bail!("the new version did not take over");
        }
    }
    let out = Command::new(program_file()).arg("version").output().context("could not start it")?;
    ensure!(String::from_utf8_lossy(&out.stdout).trim() == version, "it does not run on this computer: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""));
    note_failure(version); // taken back once it runs
    let e = std::os::unix::process::CommandExt::exec(Command::new(program_file()).arg("agent"));
    Err(e).context("could not start it")
}

#[cfg(target_os = "linux")]
fn clean_up() {
    // This one runs, so it is no failure.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(if net::trial() { 1 } else { 15 }));
        let _ = std::fs::remove_file(failures());
    });
}

/// The service runs, so this version is no failure.
#[cfg(target_os = "linux")]
pub fn settle() {
    clean_up();
}

/// Keeps a version that was checked, for the next start.
#[cfg(target_os = "linux")]
pub fn keep(offer: &str, program: &[u8]) -> Result<()> {
    std::fs::create_dir_all(folder())?;
    let new = folder().join("program.new");
    std::fs::write(&new, program)?;
    std::fs::set_permissions(&new, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    std::fs::rename(&new, program_file())?;
    Ok(std::fs::write(folder().join("update"), offer)?)
}

/// Continues as the newest version that was fetched, if that is newer than this one.
#[cfg(target_os = "linux")]
pub fn run_newest(args: &[String]) {
    let Ok(text) = std::fs::read_to_string(folder().join("update")) else { return };
    let Ok(offer) = read_offer(&text, &my_key()) else { return };
    let file = program_file();
    if is_newer(&offer.version, VERSION) && !has_failed(&offer.version) && offer.fits(&file) {
        if args.first().is_some_and(|a| a == "agent" || a == "service") {
            note_failure(&offer.version);
        }
        let e = std::os::unix::process::CommandExt::exec(Command::new(&file).args(args));
        log(&format!("update {}: {e}", offer.version));
    }
}

// ---------------------------------------------------------------- making one

/// Prints the public half of the key in `file`, which signs releases. Makes one if there is none.
#[cfg(feature = "dev")]
pub fn make_key(file: &str) -> Result<()> {
    if !Path::new(file).exists() {
        net::write_private(Path::new(file), &hex(&rand::random::<[u8; 32]>()))?;
    }
    let secret = bytes(&std::fs::read_to_string(file)?).context("not a key")?;
    println!("{}", hex(ed25519_dalek::SigningKey::from_bytes(&secret).verifying_key().as_bytes()));
    Ok(())
}

#[cfg(feature = "dev")]
fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes `dist/update` for the programs in `dist/download`.
#[cfg(feature = "dev")]
pub fn sign(key: &str, dist: &str, version: &str) -> Result<()> {
    use ed25519_dalek::Signer;
    let key = ed25519_dalek::SigningKey::from_bytes(&bytes(&std::fs::read_to_string(key).context("the signing key")?).context("not a key")?);
    ensure!(hex(key.verifying_key().as_bytes()) == my_key(), "this key is not the one that the program trusts");
    let mut body = format!("version {version}\n");
    for (name, file) in [("windows", "remote-desktop.exe"), ("linux", "remote-desktop-linux")] {
        let data = std::fs::read(Path::new(dist).join("download").join(file)).with_context(|| file.to_owned())?;
        body += &format!("{name} {} {}\n", hash(&data), data.len());
    }
    let text = format!("{}\n{body}", hex(&key.sign(body.as_bytes()).to_bytes()));
    read_offer(&text, &my_key())?;
    Ok(std::fs::write(Path::new(dist).join("update"), text)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn versions_compare_as_numbers() {
        assert!(is_newer("0.10.0", "0.9.9") && is_newer("1.0.0", "0.99.0"));
        assert!(!is_newer("0.2.0", "0.2.0") && !is_newer("0.1.9", "0.2.0") && !is_newer("9", "0.2.0") && !is_newer("1.0.0-x", "0.2.0"));
    }

    #[test]
    fn only_signed_updates_count() {
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let (key, other) = (SigningKey::from_bytes(&[7; 32]), SigningKey::from_bytes(&[8; 32]));
        let public = hex(key.verifying_key().as_bytes());
        let body = "version 1.2.3\nwindows aa 5\nlinux aa 5\n";
        let file = |k: &SigningKey, signed: &str| format!("{}\n{body}", hex(&k.sign(signed.as_bytes()).to_bytes()));
        let o = read_offer(&file(&key, body), &public).unwrap();
        assert_eq!((o.version.as_str(), o.hash.as_str(), o.size), ("1.2.3", "aa", 5));
        assert!(read_offer(&file(&other, body), &public).is_err());
        assert!(read_offer(&file(&key, "version 1.2.3\nwindows bb 5\nlinux bb 5\n"), &public).is_err());
        assert!(read_offer(body, &public).is_err() && read_offer("", &public).is_err());
        // The key that releases are really checked with.
        assert!(ed25519_dalek::VerifyingKey::from_bytes(&bytes(KEY).unwrap()).is_ok());
    }
}