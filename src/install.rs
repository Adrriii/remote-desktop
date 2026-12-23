//! Per-user install: start at login, `sidescreen:` links, and a "send to" entry. No admin rights.
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;
use std::process::Command;

/// Puts this program at `to`, replacing a running older copy safely.
fn place(to: &PathBuf) -> Result<()> {
    let me = std::env::current_exe()?;
    if me == *to {
        return Ok(());
    }
    std::fs::create_dir_all(to.parent().context("no folder")?)?;
    // A running program can be renamed but not overwritten.
    let old = to.with_extension("old");
    let _ = std::fs::remove_file(&old);
    if to.exists() {
        std::fs::rename(to, &old)?;
    }
    std::fs::copy(&me, to)?;
    let _ = std::fs::remove_file(&old);
    Ok(())
}

#[cfg(windows)]
mod os {
    use super::*;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegSetKeyValueW};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{HSTRING, Interface};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const LINKS: &str = r"Software\Classes\sidescreen";
    const APPS: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SideScreen";
    const QUIT: &str = r"Local\SideScreenQuit";

    fn target() -> Result<PathBuf> {
        Ok(PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?).join(r"Programs\SideScreen\SideScreen.exe"))
    }

    fn send_to() -> Result<PathBuf> {
        Ok(PathBuf::from(std::env::var_os("APPDATA").context("no APPDATA")?).join(r"Microsoft\Windows\SendTo\Laptop (SideScreen).lnk"))
    }

    fn set(key: &str, name: &str, value: &str) -> Result<()> {
        let v: Vec<u16> = value.encode_utf16().chain([0]).collect();
        let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), REG_SZ.0, Some(v.as_ptr().cast()), v.len() as u32 * 2) };
        ensure!(r == ERROR_SUCCESS, "registry: {r:?}");
        Ok(())
    }

    pub fn say(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("SideScreen"), style | MB_SETFOREGROUND) }
    }

    /// Ends the running host, if any, by asking it to leave.
    pub fn quit_running() {
        unsafe {
            if let Ok(e) = CreateEventW(None, true, false, &HSTRING::from(QUIT)) {
                let _ = SetEvent(e);
                std::thread::sleep(std::time::Duration::from_millis(600));
                let _ = windows::Win32::Foundation::CloseHandle(e);
            }
        }
    }

    pub fn wait_for_quit() {
        unsafe {
            if let Ok(e) = CreateEventW(None, true, false, &HSTRING::from(QUIT)) {
                WaitForSingleObject(e, INFINITE);
                std::process::exit(0);
            }
        }
    }

    /// Double-clicking the download lands here.
    pub fn start() -> Result<bool> {
        if std::env::current_exe()? == target()? {
            return Ok(false);
        }
        if say("Install SideScreen for your user account?\n\nIt starts when you log in and lets laptops you pair with a PIN show and control this PC over your local network.\n\nIf Windows asks about network access, allow it on private networks.", MB_YESNO | MB_ICONQUESTION) == IDYES {
            install()?;
            say("SideScreen is running.\n\nNow open it on your laptop: this PC will show a PIN to type there.", MB_OK | MB_ICONINFORMATION);
        }
        Ok(true)
    }

    pub fn install() -> Result<()> {
        let exe = target()?;
        quit_running();
        place(&exe)?;
        let e = exe.display();
        set(RUN, "SideScreen", &format!("\"{e}\" host"))?;
        set(LINKS, "", "URL:SideScreen")?;
        set(LINKS, "URL Protocol", "")?;
        set(&format!(r"{LINKS}\shell\open\command"), "", &format!("\"{e}\" \"%1\""))?;
        for (k, v) in [("DisplayName", "SideScreen".into()), ("DisplayVersion", env!("CARGO_PKG_VERSION").into()), ("DisplayIcon", e.to_string()), ("UninstallString", format!("\"{e}\" uninstall"))] {
            set(APPS, k, &v)?;
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.SetPath(&HSTRING::from(exe.as_os_str()))?;
            l.SetArguments(&HSTRING::from("send"))?;
            l.cast::<IPersistFile>()?.Save(&HSTRING::from(send_to()?.as_os_str()), true)?;
        }
        Command::new(&exe).arg("host").spawn()?;
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        if say("Remove SideScreen from this PC?\n\nPaired laptops will no longer be able to connect.", MB_YESNO | MB_ICONQUESTION) != IDYES {
            return Ok(());
        }
        quit_running();
        unsafe {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN), &HSTRING::from("SideScreen"));
            ensure!(r == ERROR_SUCCESS || r == ERROR_FILE_NOT_FOUND, "registry: {r:?}");
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(LINKS));
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(APPS));
        }
        let _ = std::fs::remove_file(send_to()?);
        let _ = std::fs::remove_file(crate::net::data_dir().join("peers"));
        say(&format!("SideScreen is removed.\n\nThe program file itself can be deleted now:\n{}", target()?.display()), MB_OK | MB_ICONINFORMATION);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use crate::net::home;

    fn data() -> PathBuf {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share"))
    }
    fn config() -> PathBuf {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"))
    }
    fn files() -> [PathBuf; 3] {
        [data().join("applications/sidescreen.desktop"), data().join("applications/sidescreen-send.desktop"), config().join("autostart/sidescreen-agent.desktop")]
    }

    fn quiet(cmd: &str, args: &[&str]) {
        let _ = Command::new(cmd).args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }

    pub fn install() -> Result<()> {
        let exe = home().join(".local/bin/sidescreen");
        place(&exe)?;
        let e = exe.to_str().filter(|e| !e.contains(['"', '\\', '$', '`', '%'])).context("your home folder's path has characters menu entries cannot hold")?;
        let texts = [
            format!("[Desktop Entry]\nType=Application\nName=SideScreen\nComment=Show and control your PC\nExec=\"{e}\" %u\nIcon=video-display\nCategories=Network;RemoteAccess;\nMimeType=x-scheme-handler/sidescreen;\nStartupWMClass=sidescreen\n"),
            format!("[Desktop Entry]\nType=Application\nName=Send to PC (SideScreen)\nExec=\"{e}\" send %F\nIcon=document-send\nNoDisplay=true\nMimeType=application/octet-stream;\n"),
            format!("[Desktop Entry]\nType=Application\nName=SideScreen link for the web page\nExec=\"{e}\" agent\nNoDisplay=true\n"),
        ];
        for (p, t) in files().iter().zip(texts) {
            std::fs::create_dir_all(p.parent().context("no folder")?)?;
            std::fs::write(p, t)?;
        }
        let apps = data().join("applications");
        quiet("update-desktop-database", &[&apps.to_string_lossy()]);
        quiet("xdg-mime", &["default", "sidescreen.desktop", "x-scheme-handler/sidescreen"]);
        // Its own process group, so closing this terminal leaves it running.
        let mut c = Command::new(&exe);
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c.arg("agent").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()?;
        println!("SideScreen is installed. Open it from your app menu, or run: {e}");
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        for p in files() {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(crate::net::data_dir().join("peers"));
        let exe = home().join(".local/bin/sidescreen");
        let _ = std::fs::remove_file(&exe);
        println!("SideScreen is removed. Log out to end the background link.");
        ensure!(!exe.exists(), "could not delete {}", exe.display());
        Ok(())
    }
}

pub use os::*;
