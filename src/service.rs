//! The part that runs as part of Windows, from the moment the computer starts. It keeps three
//! programs going, all of them this one:
//! - `screen` in whichever session is on the monitors, which shows and controls what the app cannot;
//! - `host`, the app itself, as its person, while they are signed in;
//! - `standby` in place of the app while they are not, with what the app last told it to know.
//! It is installed once, with the person's permission, and replaced only by signed newer versions.
use crate::pipe::{self, Rules, owned, raw};
use crate::{install, net, update};
use anyhow::{Context, Result, bail, ensure};
use std::cell::Cell;
use std::fs::File;
use std::os::windows::io::OwnedHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId};
use windows::Win32::Storage::FileSystem::{CreateDirectoryW, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::{WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR, s, w};

const NAME: PCWSTR = w!("remote-desktop");
const PIPE: &str = "service";
/// Only administrators can change this.
const KEY: PCWSTR = w!(r"SOFTWARE\remote-desktop");

fn log(text: &str) {
    net::log(text)
}

// ---------------------------------------------------------------- where it is

pub fn folder() -> Result<PathBuf> {
    // Not from the environment, which the person's programs can change.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let t = p.to_string();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0.cast()));
        Ok(PathBuf::from(t?).join("remote-desktop"))
    }
}
pub fn program() -> Result<PathBuf> {
    Ok(folder()?.join("remote-desktop.exe"))
}
/// What `standby` knows. Closed to everybody but Windows and administrators.
fn state() -> Result<PathBuf> {
    Ok(folder()?.join("state"))
}

/// Whose computer this is: the person who installed it.
fn person() -> Option<String> {
    let (mut b, mut n) = ([0u16; 200], 400u32);
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("person"), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr().cast()), Some(&mut n)) };
    (r == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(0)]))
}

/// Whether the service is there for the person using this.
pub fn installed() -> bool {
    !net::trial() && person().is_some_and(|p| pipe::my_sid().is_ok_and(|me| me == p)) && program().is_ok_and(|p| p.exists())
}

// ---------------------------------------------------------------- asking it

fn ask(question: &[u8]) -> Result<Vec<u8>> {
    pipe::ask(&mut pipe::connect(PIPE)?, question)
}

/// The version of the service that runs.
pub fn version() -> Result<String> {
    Ok(String::from_utf8(ask(b"version")?)?)
}
/// Starts the app again after it was told to quit.
pub fn start_app() -> Result<()> {
    ask(b"start").map(drop)
}
pub fn attention() -> Result<()> {
    ask(b"attention").map(drop)
}
/// Hands over a newer version. The service checks its signature itself.
pub fn replace(offer: &str, program: &Path) -> Result<()> {
    let data = std::fs::read(program)?;
    ask(&[b"update ", &(offer.len() as u32).to_le_bytes()[..], offer.as_bytes(), &data].concat()).map(drop)
}

const KEPT: [&str; 4] = ["id", "account", "peers", "wake"];

/// Tells the service what it has to know so that this computer can be opened while nobody is signed
/// in, whenever that changes.
pub fn keep_told() {
    let mut told = None;
    loop {
        let now = KEPT.map(|f| std::fs::read(net::data_dir().join(f)).unwrap_or_default());
        if told.as_ref() != Some(&now) {
            let mut q = b"keep ".to_vec();
            for f in &now {
                q.extend((f.len() as u32).to_le_bytes());
                q.extend(f);
            }
            if ask(&q).is_ok() {
                told = Some(now);
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Reads one part with its length in front.
fn part<'a>(b: &mut &'a [u8]) -> Result<&'a [u8]> {
    let (n, rest) = b.split_first_chunk::<4>().context("cut off")?;
    let n = u32::from_le_bytes(*n) as usize;
    ensure!(n <= rest.len(), "cut off");
    let (now, rest) = rest.split_at(n);
    *b = rest;
    Ok(now)
}

// ---------------------------------------------------------------- answering

/// The person chose Quit, which holds until they sign in again or start it.
static RESTING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);

fn answer(mut f: File, ours: bool) {
    while let Ok(q) = pipe::get(&mut f) {
        let r = match &q[..] {
            b"version" => Ok(update::VERSION.into()),
            b"start" => {
                RESTING.store(false, Relaxed);
                Ok(vec![])
            }
            // Counts only with the maker's signature, so it does not matter who brings it.
            q if q.starts_with(b"update ") => take_update(&q[7..]).map(|()| vec![]),
            b"attention" if ours => press_attention().map(|()| vec![]),
            q if q.starts_with(b"keep ") && ours => keep(&q[5..]).map(|()| vec![]),
            _ => Err(anyhow::anyhow!("refused")),
        };
        if pipe::answer(&mut f, r).is_err() {
            return;
        }
    }
}

fn keep(mut b: &[u8]) -> Result<()> {
    let dir = state()?;
    for f in KEPT {
        let text = part(&mut b)?;
        if text.is_empty() {
            let _ = std::fs::remove_file(dir.join(f));
        } else {
            net::write_private(&dir.join(f), std::str::from_utf8(text)?)?;
        }
    }
    Ok(())
}

/// Ctrl+Alt+Del, which Windows lets nothing but a service press, and that only when a setting allows
/// it. The setting is put back right after.
fn press_attention() -> Result<()> {
    const POLICY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
    const VALUE: PCWSTR = w!("SoftwareSASGeneration");
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    unsafe {
        let lib = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let press = GetProcAddress(lib, s!("SendSAS")).context("no SendSAS")?;
        let press: unsafe extern "system" fn(BOOL) = std::mem::transmute(press);
        let (mut before, mut n) = (0u32, 4u32);
        let had = RegGetValueW(HKEY_LOCAL_MACHINE, POLICY, VALUE, RRF_RT_REG_DWORD, None, Some((&raw mut before).cast()), Some(&mut n)) == ERROR_SUCCESS;
        let set = |v: u32| RegSetKeyValueW(HKEY_LOCAL_MACHINE, POLICY, VALUE, REG_DWORD.0, Some((&raw const v).cast()), 4);
        let change = !had || before & 1 == 0;
        if change {
            ensure!(set(before | 1) == ERROR_SUCCESS, "Windows does not allow it");
        }
        press(false.into());
        if change {
            std::thread::sleep(Duration::from_millis(300));
            if had {
                let _ = set(before);
            } else {
                let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, POLICY, VALUE);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- programs it keeps going

/// A program and everything about it that ends with the service.
struct Child {
    process: OwnedHandle,
    /// Ends it when this is dropped, or the service ends, however that happens.
    _job: OwnedHandle,
    session: u32,
    since: Instant,
}

impl Child {
    /// None while it runs.
    fn ended(&self) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(raw(&self.process), 0) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 1;
            let _ = GetExitCodeProcess(raw(&self.process), &mut code);
            Some(code)
        }
    }
    fn end(self) {
        unsafe {
            let _ = TerminateProcess(raw(&self.process), 1);
            WaitForSingleObject(raw(&self.process), 3000);
        }
    }
}

/// Ends the program in it once nobody holds it any more. What that starts in turn, such as windows with
/// other computers, stays. Each program has its own, as one cannot span several sessions.
fn job_with(process: &OwnedHandle) -> Result<OwnedHandle> {
    unsafe {
        let j = owned(CreateJobObjectW(None, PCWSTR::null())?);
        let mut i = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        i.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        SetInformationJobObject(raw(&j), JobObjectExtendedLimitInformation, (&raw const i).cast(), size_of_val(&i) as u32)?;
        AssignProcessToJobObject(raw(&j), raw(process))?;
        Ok(j)
    }
}

fn child(process: OwnedHandle, session: u32) -> Result<Child> {
    match job_with(&process) {
        Ok(j) => Ok(Child { process, _job: j, session, since: Instant::now() }),
        Err(e) => {
            // Or it would stay, and the next try would add another.
            let _ = unsafe { TerminateProcess(raw(&process), 1) };
            Err(e)
        }
    }
}

/// Starts this program in a session, as Windows or as the person signed in there.
fn start(session: u32, as_person: Option<&str>, args: &str) -> Result<Child> {
    unsafe {
        let mut t = HANDLE::default();
        let token = if as_person.is_some() {
            WTSQueryUserToken(session, &mut t)?;
            owned(t)
        } else {
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut t)?;
            let (mine, mut t) = (owned(t), HANDLE::default());
            DuplicateTokenEx(raw(&mine), TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut t)?;
            let new = owned(t);
            SetTokenInformation(raw(&new), TokenSessionId, (&raw const session).cast(), 4)?;
            new
        };
        // The person may look at the app and end it, but their other programs cannot reach into it.
        let rules = as_person.map(|p| Rules::new(&format!("O:SYD:P(A;;GA;;;SY)(A;;0x101001;;;{p})"))).transpose()?;
        let sa = rules.as_ref().map(Rules::attributes);
        let sa = sa.as_ref().map(|s| &raw const *s);
        let mut env = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(raw(&token)), false)?;
        let exe = std::env::current_exe()?;
        let mut line: Vec<u16> = format!("\"{}\" {args}", exe.display()).encode_utf16().chain([0]).collect();
        let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
        let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, lpDesktop: PWSTR(desktop.as_mut_ptr()), ..Default::default() };
        let mut pi = PROCESS_INFORMATION::default();
        let r = CreateProcessAsUserW(
            Some(raw(&token)),
            &HSTRING::from(exe.as_os_str()),
            Some(PWSTR(line.as_mut_ptr())),
            sa,
            sa,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
            Some(env),
            &HSTRING::from(exe.parent().context("no folder")?.as_os_str()),
            &si,
            &mut pi,
        );
        let _ = DestroyEnvironmentBlock(env);
        r?;
        let (process, thread) = (owned(pi.hProcess), owned(pi.hThread));
        let c = child(process, session)?;
        ResumeThread(raw(&thread));
        Ok(c)
    }
}

fn start_standby() -> Result<Child> {
    let dir = state()?;
    let c = Command::new(std::env::current_exe()?).arg("standby").env("REMOTE_DESKTOP_DIR", &dir).current_dir(&dir).creation_flags(CREATE_NO_WINDOW.0).spawn()?;
    child(c.into(), 0)
}

/// The session in which the person is signed in, the one on the monitors first.
fn session_of(person: &str) -> Option<u32> {
    unsafe {
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        WTSEnumerateSessionsW(None, 0, 1, &mut p, &mut n).ok()?;
        let mut all: Vec<u32> = std::slice::from_raw_parts(p, n as usize).iter().map(|s| s.SessionId).filter(|&s| s != 0).collect();
        WTSFreeMemory(p.cast());
        let console = WTSGetActiveConsoleSessionId();
        all.sort_by_key(|&s| s != console);
        all.into_iter().find(|&s| {
            let mut t = HANDLE::default();
            WTSQueryUserToken(s, &mut t).is_ok() && pipe::sid_of(raw(&owned(t))).is_ok_and(|p| p == person)
        })
    }
}

/// Lets the app close by itself, so its icon goes and whoever is connected is told.
fn ask_to_quit(session: u32) {
    unsafe {
        if let Ok(e) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(format!(r"Session\{session}\remote-desktop-quit"))) {
            let _ = SetEvent(raw(&owned(e)));
        }
    }
}

fn supervise(person: &str) -> Result<()> {
    let (mut screen, mut app, mut standby): (Option<Child>, Option<Child>, Option<Child>) = (None, None, None);
    let mut told = String::new();
    let failed = Cell::new(false);
    let mut say = |e: Result<Child>, what: &str| match e {
        Ok(c) => Some(c),
        Err(e) => {
            let e = format!("{what}: {e:#}");
            if e != told {
                log(&e);
                told = e;
            }
            failed.set(true);
            None
        }
    };
    // Something that ends at once is not started over and over in the same second.
    let gone = |c: &mut Option<Child>| match c {
        Some(p) if p.ended().is_some() && p.since.elapsed() > Duration::from_secs(3) => {
            *c = None;
            true
        }
        None => true,
        _ => false,
    };
    while !STOPPING.load(Relaxed) {
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        if screen.as_ref().is_some_and(|s| s.session != console) {
            screen.take().unwrap().end();
        }
        // There is none for a moment while sessions change.
        if console != u32::MAX && gone(&mut screen) {
            screen = say(start(console, None, "screen"), "screen");
        }
        let session = session_of(person);
        if let Some(a) = &app {
            if session != Some(a.session) {
                app.take().unwrap().end();
                RESTING.store(false, Relaxed);
            } else if a.ended() == Some(0) {
                // Counts once, so that it can be started again.
                app = None;
                RESTING.store(true, Relaxed);
            }
        }
        let resting = RESTING.load(Relaxed);
        if let Some(s) = session {
            if !resting && gone(&mut app) {
                // They answer on the same port.
                if let Some(s) = standby.take() {
                    s.end();
                }
                app = say(start(s, Some(person), "host"), "app");
            }
        } else if gone(&mut standby) && state()?.join("peers").exists() {
            standby = say(start_standby(), "standby");
        }
        std::thread::sleep(Duration::from_millis(if failed.take() { 1500 } else { 300 }));
    }
    if let Some(a) = &app {
        ask_to_quit(a.session);
        unsafe { WaitForSingleObject(raw(&a.process), 3000) };
    }
    Ok(())
}

// ---------------------------------------------------------------- as Windows sees it

static STATUS: Mutex<usize> = Mutex::new(0);

fn report(state: SERVICE_STATUS_CURRENT_STATE) {
    let h = SERVICE_STATUS_HANDLE(*STATUS.lock().unwrap() as *mut _);
    let accepted = if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 };
    let s = SERVICE_STATUS { dwServiceType: SERVICE_WIN32_OWN_PROCESS, dwCurrentState: state, dwControlsAccepted: accepted, dwWaitHint: 10_000, ..Default::default() };
    let _ = unsafe { SetServiceStatus(h, &s) };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        report(SERVICE_STOP_PENDING);
        STOPPING.store(true, Relaxed);
    }
    0
}

unsafe extern "system" fn main(_: u32, _: *mut PWSTR) {
    let Ok(h) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), None) }) else { return };
    *STATUS.lock().unwrap() = h.0 as usize;
    report(SERVICE_RUNNING);
    let r = (|| {
        let person = person().context("nobody installed it")?;
        let p = person.clone();
        std::thread::spawn(|| crate::wake::listen().inspect_err(|e| log(&format!("waking: {e:#}"))));
        std::thread::spawn(move || pipe::serve(PIPE, &p, answer).inspect_err(|e| log(&format!("service pipe: {e:#}"))));
        supervise(&person)
    })();
    if let Err(e) = r {
        log(&format!("service: {e:#}"));
    }
    report(SERVICE_STOPPED);
}

/// Started by Windows.
pub fn run() -> Result<()> {
    // Before there are other threads. Its log and what it keeps are not the person's.
    unsafe { std::env::set_var("REMOTE_DESKTOP_DIR", state()?) };
    let mut name: Vec<u16> = "remote-desktop\0".encode_utf16().collect();
    let table = [SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(main) }, SERVICE_TABLE_ENTRYW::default()];
    Ok(unsafe { StartServiceCtrlDispatcherW(table.as_ptr())? })
}

/// Started by the service.
pub fn run_screen() -> Result<()> {
    crate::screen::run(&if net::trial() { pipe::my_sid()? } else { person().context("not installed")? })
}

// ---------------------------------------------------------------- putting it there and taking it away

struct Handle(SC_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager() -> Result<Handle> {
    Ok(Handle(unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)? }))
}
fn find(m: &Handle) -> Option<Handle> {
    unsafe { OpenServiceW(m.0, NAME, SERVICE_ALL_ACCESS).ok().map(Handle) }
}

fn stop(s: &Handle) -> Result<()> {
    unsafe {
        let mut st = SERVICE_STATUS::default();
        let _ = ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
        for _ in 0..150 {
            QueryServiceStatus(s.0, &mut st)?;
            if st.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    bail!("The version that is there does not stop. Restart the computer and try again.")
}

/// Running programs can be renamed but not overwritten.
fn swap(from: &Path, to: &Path) -> Result<Option<PathBuf>> {
    let old = to.with_extension(format!("{:08x}.old", rand::random::<u32>()));
    let had = to.exists();
    if had {
        std::fs::rename(to, &old)?;
    }
    if let Err(e) = std::fs::copy(from, to) {
        if had {
            let _ = std::fs::remove_file(to);
            let _ = std::fs::rename(&old, to);
        }
        return Err(e).context("The program could not be copied into place.");
    }
    Ok(had.then_some(old))
}

fn remove_old(dir: &Path) {
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|f| f.path().extension().is_some_and(|e| e == "old")) {
        let _ = std::fs::remove_file(f.path());
    }
}

/// Runs a tool of Windows. By its full path, as another one could lie next to a downloaded program.
pub fn tool(name: &str, args: &[&str]) -> Result<bool> {
    let dir = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    Ok(Command::new(dir.join(name)).args(args).creation_flags(CREATE_NO_WINDOW.0).output()?.status.success())
}

/// As administrator, for the person with this id.
pub fn set_up(who: &str) -> Result<()> {
    ensure!(who.starts_with("S-1-") && who.chars().all(|c| c.is_ascii_digit() || c == '-' || c == 'S'), "not a person");
    if let Some(other) = person().filter(|p| p != who) {
        let _ = other;
        bail!("Somebody else uses remote-desktop on this computer. It has to be removed there first.");
    }
    let (dir, exe) = (folder()?, program()?);
    let m = manager()?;
    let there = find(&m);
    if let Some(s) = &there {
        stop(s)?;
    }
    std::fs::create_dir_all(&dir)?;
    let closed = Rules::new("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
    if !state()?.exists() {
        unsafe { CreateDirectoryW(&HSTRING::from(state()?.as_os_str()), Some(&closed.attributes()))? };
    }
    swap(&std::env::current_exe()?, &exe)?;
    let who: Vec<u16> = who.encode_utf16().chain([0]).collect();
    let r = unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, KEY, w!("person"), REG_SZ.0, Some(who.as_ptr().cast()), who.len() as u32 * 2) };
    ensure!(r == ERROR_SUCCESS, "Windows settings could not be saved ({}).", r.0);
    // One from before pointed at another place.
    let _ = tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=remote-desktop"]);
    let program = format!("program={}", exe.display());
    let opened = tool("netsh.exe", &["advfirewall", "firewall", "add", "rule", "name=remote-desktop", "dir=in", "action=allow", &program, "profile=any", "remoteip=localsubnet,100.64.0.0/10"])?;
    ensure!(opened, "Windows did not accept the firewall rule.");
    unsafe {
        let s = match there {
            Some(s) => s,
            None => Handle(CreateServiceW(m.0, NAME, NAME, SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, &HSTRING::from(format!("\"{}\" service", exe.display())), PCWSTR::null(), None, PCWSTR::null(), PCWSTR::null(), PCWSTR::null())?),
        };
        let mut about: Vec<u16> = "Lets your other computers open this one before you sign in, when it is locked, and when it asks for administrator permission.\0".encode_utf16().collect();
        ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const *&SERVICE_DESCRIPTIONW { lpDescription: PWSTR(about.as_mut_ptr()) }).cast()))?;
        let mut again = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 2000 }; 3];
        let on_failure = SERVICE_FAILURE_ACTIONSW { dwResetPeriod: 86400, cActions: 3, lpsaActions: again.as_mut_ptr(), ..Default::default() };
        ChangeServiceConfig2W(s.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const on_failure).cast()))?;
        StartServiceW(s.0, None)?;
    }
    remove_old(&dir);
    Ok(())
}

/// As administrator. The person's own files are not its business.
pub fn take_away() -> Result<()> {
    let m = manager()?;
    if let Some(s) = find(&m) {
        stop(&s)?;
        unsafe { DeleteService(s.0)? };
    }
    let _ = tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=remote-desktop"]);
    let _ = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, KEY) };
    let dir = folder()?;
    let _ = std::fs::remove_dir_all(state()?);
    let _ = std::fs::remove_dir_all(dir.join("new"));
    // This is one of the files, so it goes with the next restart.
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if std::fs::remove_file(f.path()).is_err() {
            let away = std::env::temp_dir().join(format!("remote-desktop-{:08x}.old", rand::random::<u32>()));
            let now = if std::fs::rename(f.path(), &away).is_ok() { away } else { f.path() };
            let _ = unsafe { MoveFileExW(&HSTRING::from(now.as_os_str()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
        }
    }
    let _ = std::fs::remove_dir(&dir);
    Ok(())
}

// ---------------------------------------------------------------- newer versions

fn take_update(mut b: &[u8]) -> Result<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let offer = std::str::from_utf8(part(&mut b)?)?;
    let version = update::check(offer, b)?;
    let dir = folder()?.join("new");
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join("remote-desktop.exe");
    std::fs::write(&exe, b)?;
    log(&format!("updating from {} to {version}", update::VERSION));
    // Not one of the programs that end with the service, as it has to restart that.
    Command::new(exe).arg("finish-update").current_dir(&dir).env("REMOTE_DESKTOP_DIR", state()?).creation_flags(CREATE_NO_WINDOW.0).spawn()?;
    Ok(())
}

/// The new version, started by the old service: takes its place, or brings it back.
pub fn finish_update() -> Result<()> {
    let (dir, exe) = (folder()?, program()?);
    let s = find(&manager()?).context("not installed")?;
    let begin = || unsafe { StartServiceW(s.0, None) };
    if let Err(e) = stop(&s) {
        let _ = begin();
        return Err(e);
    }
    let old = swap(&std::env::current_exe()?, &exe);
    let up = old.is_ok() && begin().is_ok() && (0..150).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        version().is_ok_and(|v| v == update::VERSION)
    });
    if !up {
        log(&format!("version {} did not start; back to the one before", update::VERSION));
        let _ = stop(&s);
        if let Ok(Some(old)) = &old {
            std::fs::rename(&exe, exe.with_extension("broken.old"))?;
            std::fs::rename(old, &exe)?;
        }
        begin()?;
    }
    remove_old(&dir);
    Ok(())
}

/// What the app does once it runs: the service knows it, and the old place is empty.
pub fn settle_in() {
    std::thread::spawn(keep_told);
    install::remove_leftovers();
}
