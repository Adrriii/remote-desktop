//! Installing on Windows. The program and its service belong to the computer, which Windows asks about
//! once; the links, shortcuts and settings belong to the person.
use crate::ui::{Action, Panel};
use crate::{host, net, pipe, service, window};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegSetKeyValueW};
use windows::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, GetExitCodeProcess, INFINITE, OpenEventW, ResetEvent, SetEvent, WaitForSingleObject};
use windows::Win32::UI::Shell::{IShellLinkW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE};
use windows::core::{HSTRING, Interface, PCWSTR, w};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const LINKS: &str = r"Software\Classes\remote-desktop";
const APPS: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\remote-desktop";
const NAME: &str = "remote-desktop";

/// The signal that tells the running program to quit. A trial has its own.
fn quit() -> HSTRING {
    HSTRING::from(if net::trial() { r"Local\remote-desktop-quit-trial" } else { r"Local\remote-desktop-quit" })
}

/// Where in the person's registry settings go. A trial writes to a corner of its own.
fn place_of(key: &str) -> HSTRING {
    HSTRING::from(if net::trial() { format!(r"Software\remote-desktop-trial\{key}") } else { key.to_owned() })
}

/// Where the program is once installed: with the service it belongs to Windows, before 0.5 and until
/// that is turned on it is among the person's own files.
fn target() -> Result<PathBuf> {
    if service::installed() { service::program() } else { own_place() }
}

fn own_place() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?).join(r"Programs\remote-desktop\remote-desktop.exe"))
}

fn shortcuts() -> Result<[PathBuf; 2]> {
    let w = PathBuf::from(std::env::var_os("APPDATA").context("no APPDATA")?).join(r"Microsoft\Windows");
    Ok([w.join(r"SendTo\remote-desktop.lnk"), w.join(r"Start Menu\Programs\remote-desktop.lnk")])
}

/// Version 0.1.0 used another name in the Send to menu.
fn remove_old_shortcut() {
    if let Ok([send, _]) = shortcuts() {
        let _ = std::fs::remove_file(send.with_file_name("Laptop (remote-desktop).lnk"));
    }
}

fn set(key: &str, name: &str, value: &str) -> Result<()> {
    let v: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &place_of(key), &HSTRING::from(name), REG_SZ.0, Some(v.as_ptr().cast()), v.len() as u32 * 2) };
    ensure!(r == ERROR_SUCCESS, "Windows settings could not be saved ({}).", r.0);
    Ok(())
}

/// Whether the app runs in the background for this user.
pub fn running() -> bool {
    unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &quit()).map(|e| CloseHandle(e)).is_ok() }
}

fn quit_running() {
    unsafe {
        if let Ok(e) = OpenEventW(EVENT_MODIFY_STATE, false, &quit()) {
            let _ = SetEvent(e);
            let _ = CloseHandle(e);
        }
    }
    for _ in 0..40 {
        if !running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub fn wait_for_quit() {
    unsafe {
        if let Ok(e) = CreateEventW(None, true, false, &quit()) {
            // One from before was not meant for this program.
            let _ = ResetEvent(e);
            WaitForSingleObject(e, INFINITE);
            window::quit();
            // The tray normally ends the program; this is for when it cannot.
            std::thread::sleep(std::time::Duration::from_secs(1));
            std::process::exit(0);
        }
    }
}

/// Runs a Windows tool with administrator rights, after Windows has asked the person.
fn elevated(tool: &Path, args: &str) -> Result<u32> {
    let (tool, args) = (HSTRING::from(tool.as_os_str()), HSTRING::from(args));
    let mut i = SHELLEXECUTEINFOW { cbSize: size_of::<SHELLEXECUTEINFOW>() as u32, fMask: SEE_MASK_NOCLOSEPROCESS, lpVerb: w!("runas"), lpFile: PCWSTR(tool.as_ptr()), lpParameters: PCWSTR(args.as_ptr()), nShow: SW_HIDE.0, ..Default::default() };
    unsafe {
        // Whose question it is, so that it comes in front of our window.
        let (front, mut whose) = (GetForegroundWindow(), 0);
        GetWindowThreadProcessId(front, Some(&mut whose));
        if whose == std::process::id() {
            i.hwnd = front;
        }
        ShellExecuteExW(&mut i)?;
        WaitForSingleObject(i.hProcess, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(i.hProcess, &mut code)?;
        let _ = CloseHandle(i.hProcess);
        Ok(code)
    }
}

fn has_rule() -> bool {
    let mut c = Command::new("netsh");
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // no console window
    c.args(["advfirewall", "firewall", "show", "rule", &format!("name={NAME}")]).output().is_ok_and(|o| o.status.success())
}

/// Puts this program at `to`, and says where the one before went. A running program can be renamed
/// but not overwritten.
fn place(to: &Path) -> Result<Option<PathBuf>> {
    let me = std::env::current_exe()?;
    std::fs::create_dir_all(to.parent().context("no folder")?)?;
    remove_leftovers();
    let old = to.with_extension(format!("{:08x}.old", rand::random::<u32>()));
    let had = to.exists();
    if had {
        std::fs::rename(to, &old)?;
    }
    if let Err(e) = std::fs::copy(&me, to) {
        if had {
            let _ = std::fs::remove_file(to);
            let _ = std::fs::rename(&old, to);
        }
        return Err(e).context("The program could not be copied into place.");
    }
    Ok(had.then_some(old))
}

/// Programs replaced earlier. One that a window still runs from stays until the next time.
pub fn remove_leftovers() {
    let Some(dir) = own_place().ok().and_then(|t| Some(t.parent()?.to_owned())) else { return };
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|f| f.path().extension().is_some_and(|e| e == "old")) {
        let _ = std::fs::remove_file(f.path());
    }
}

/// What Windows knows about the program.
fn register(exe: &Path) -> Result<()> {
    let e = exe.display();
    if service::installed() {
        // The service starts it.
        let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &place_of(RUN), &HSTRING::from(NAME)) };
    } else {
        set(RUN, NAME, &format!("\"{e}\" host"))?;
    }
    set(LINKS, "", "URL:remote-desktop")?;
    set(LINKS, "URL Protocol", "")?;
    set(&format!(r"{LINKS}\shell\open\command"), "", &format!("\"{e}\" \"%1\""))?;
    let size = std::fs::metadata(exe)?.len() / 1024;
    for (k, v) in [("DisplayName", NAME.into()), ("DisplayVersion", crate::update::VERSION.into()), ("Publisher", "adri-web.dev".into()), ("DisplayIcon", e.to_string()), ("UninstallString", format!("\"{e}\" uninstall")), ("Comments", format!("{size} KB"))] {
        set(APPS, k, &v)?;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        for (path, args) in shortcuts()?.iter().zip(["send", ""]) {
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.SetPath(&HSTRING::from(exe.as_os_str()))?;
            l.SetArguments(&HSTRING::from(args))?;
            l.cast::<IPersistFile>()?.Save(&HSTRING::from(path.as_os_str()), true)?;
        }
    }
    remove_old_shortcut();
    Ok(())
}

fn start_installed(exe: &Path) -> Result<()> {
    Command::new(exe).arg("host").spawn().map(drop).context("The program could not be started.")
}

/// Why the part that ran as administrator gave up, for the window that is not.
fn reason_file() -> Result<PathBuf> {
    Ok(service::folder()?.join("reason.txt"))
}
pub fn leave_reason(e: &anyhow::Error) {
    if let Ok(f) = reason_file() {
        let _ = std::fs::create_dir_all(f.parent().unwrap_or(&f));
        let _ = std::fs::write(f, format!("{e:#}"));
    }
}

fn set_up_service() -> Result<()> {
    let before = std::fs::read_to_string(reason_file()?).unwrap_or_default();
    // From a folder with nothing else in it: Windows also looks for parts of a program next to it, and
    // anything could lie in Downloads.
    let dir = own_place()?.with_file_name(format!("set-up-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join("remote-desktop.exe");
    std::fs::copy(std::env::current_exe()?, &exe)?;
    let r = elevated(&exe, &format!("set-up {}", pipe::my_sid()?));
    let _ = std::fs::remove_dir_all(&dir);
    match r {
        Ok(0) => Ok(()),
        Ok(_) => {
            let now = std::fs::read_to_string(reason_file()?).unwrap_or_default();
            anyhow::bail!("{}", if now.is_empty() || now == before { "Windows did not let the installation finish.".into() } else { now })
        }
        Err(_) => anyhow::bail!("Windows needs your permission so your other devices can reach this computer. Try again and choose Yes."),
    }
}

fn install() -> Result<()> {
    let own = own_place()?;
    quit_running();
    if let Err(e) = set_up_service() {
        // Goes on as it was.
        if service::installed() {
            let _ = service::start_app();
        } else if own.exists() {
            let _ = start_installed(&own);
        }
        return Err(e);
    }
    register(&service::program()?)?;
    if own.exists() {
        let _ = std::fs::rename(&own, own.with_extension(format!("{:08x}.old", rand::random::<u32>())));
    }
    remove_leftovers();
    let up = (0..150).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        running()
    });
    ensure!(up, "It is installed but does not start. Restart the computer.");
    Ok(())
}

/// Asked for on the page: adds the service to an installation from before there was one.
pub fn extend() -> Result<()> {
    host::dpi_aware();
    // Windows shows its question in front only for the program that is in front itself. For others it
    // is just an icon that blinks in the taskbar.
    let (h, t) = window::open(Panel::Installing, |_, _| true);
    h.to_front();
    let r = install();
    h.close();
    let _ = t.join();
    if let Err(e) = r {
        window::tell(&Panel::Failed(e.to_string()));
    }
    Ok(())
}

/// Started by the running version: takes its place without any window or question. When this one
/// does not start, the old one comes back.
pub fn apply_update() -> Result<()> {
    let exe = own_place()?;
    ensure!(exe.exists(), "remote-desktop is not installed");
    quit_running();
    let old = place(&exe);
    let up = old.is_ok() && start_installed(&exe).is_ok() && (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        running() && crate::agent::ask("GET /devices").is_ok_and(|t| t.contains(&format!("\"{}\"", crate::update::VERSION)))
    });
    if up {
        return register(&exe);
    }
    net::log(&format!("version {} did not start; back to the one before", crate::update::VERSION));
    crate::update::note_failure(crate::update::VERSION);
    if let Ok(Some(old)) = old {
        quit_running();
        std::fs::rename(&exe, exe.with_extension("broken.old"))?;
        std::fs::rename(&old, &exe)?;
    }
    start_installed(&exe)
}

/// Runs `job` behind a progress view, then shows how it went.
fn with_progress(ask: Panel, done: Panel, job: fn() -> Result<()>) {
    let (_, t) = window::open(ask, move |a, shown| {
        if a != Action::Go {
            return true;
        }
        let (shown, done) = (shown.clone(), done.clone());
        shown.set(Panel::Installing);
        std::thread::spawn(move || {
            shown.set(match job() {
                Ok(()) => done,
                Err(e) => Panel::Failed(e.to_string()),
            })
        });
        false
    });
    let _ = t.join();
}

/// Double-clicking the download lands here. False when this already is the installed program.
pub fn start() -> Result<bool> {
    if std::env::current_exe()? == target()? {
        return Ok(false);
    }
    host::dpi_aware();
    with_progress(Panel::Install, Panel::Installed, install);
    Ok(true)
}

fn remove() -> Result<()> {
    quit_running();
    if service::installed() {
        let code = elevated(&service::program()?, "take-away").map_err(|_| {
            let _ = service::start_app();
            anyhow::anyhow!("Windows needs your permission to remove it. Try again and choose Yes.")
        })?;
        ensure!(code == 0, "Windows did not let it be removed completely. Restart the computer and try again.");
    } else if has_rule() {
        // Declining only leaves an unused rule behind.
        let netsh = PathBuf::from(std::env::var_os("SystemRoot").context("no SystemRoot")?).join(r"System32\netsh.exe");
        let _ = elevated(&netsh, &format!("advfirewall firewall delete rule name={NAME}"));
    }
    unsafe {
        let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, &place_of(RUN), &HSTRING::from(NAME));
        ensure!(r == ERROR_SUCCESS || r == ERROR_FILE_NOT_FOUND, "Windows settings could not be changed ({}).", r.0);
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &place_of(LINKS));
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &place_of(APPS));
    }
    remove_old_shortcut();
    for s in shortcuts()? {
        let _ = std::fs::remove_file(s);
    }
    // Its settings and pairings, only at their usual place. The program needs a moment to let go of them.
    if std::env::var_os("REMOTE_DESKTOP_DIR").is_none() {
        for _ in 0..15 {
            if std::fs::remove_dir_all(net::data_dir()).is_ok() || !net::data_dir().exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    Ok(())
}

/// The program cannot delete itself while it runs, so a short-lived helper does.
fn delete_program_soon() -> Result<()> {
    let exe = target()?;
    let mut c = Command::new("cmd");
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    std::os::windows::process::CommandExt::raw_arg(&mut c, format!("/c ping -n 3 127.0.0.1 >nul & del \"{0}\" & rmdir \"{1}\" || (ping -n 4 127.0.0.1 >nul & rmdir \"{1}\")", exe.display(), exe.parent().context("no folder")?.display()));
    c.current_dir(std::env::temp_dir()).spawn()?;
    Ok(())
}

/// As before there was a service, which is how older versions still update.
#[cfg(feature = "dev")]
fn install_own() -> Result<()> {
    let exe = own_place()?;
    quit_running();
    place(&exe)?;
    register(&exe)?;
    start_installed(&exe)
}

/// Installs, updates and removes for real, leaving out only what needs administrator rights.
#[cfg(feature = "dev")]
pub fn trial() -> Result<()> {
    use std::io::{Read, Write};
    ensure!(net::trial(), "needs REMOTE_DESKTOP_TRIAL and folders of its own");
    ensure!(!target()?.exists() && !running(), "remote-desktop is installed here, so this would disturb it");
    ensure!(!net::data_dir().exists(), "there are settings here, which removing would delete");
    let ask = || -> Result<String> {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", crate::agent::port()))?;
        write!(s, "GET /devices HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: {}\r\n\r\n", crate::agent::port(), crate::agent::SITE)?;
        let mut t = String::new();
        s.read_to_string(&mut t)?;
        Ok(t.lines().last().unwrap_or("").into())
    };
    let mut result = Ok(());
    for what in ["installed", "updated while running"] {
        result = result.and_then(|_| install_own()).and_then(|_| {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            println!("{what}: running {}, shortcuts {:?}, page gets {}", running(), shortcuts()?.map(|s| s.exists()), ask()?);
            ensure!(running(), "not running");
            Ok(())
        });
    }
    let removed = remove();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    println!("removed: running {}, settings {}, shortcuts {:?}, page {}", running(), net::data_dir().exists(), shortcuts()?.map(|s| s.exists()), if ask().is_ok() { "STILL ANSWERS" } else { "gets no answer" });
    delete_program_soon()?;
    result.and(removed)
}

pub fn uninstall() -> Result<()> {
    host::dpi_aware();
    let own = !service::installed();
    with_progress(Panel::Remove, Panel::Removed, remove);
    if own && !shortcuts()?[0].exists() {
        delete_program_soon()?;
    }
    Ok(())
}
