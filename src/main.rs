// Each system uses its own half of the shared code.
#![allow(dead_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]
mod account;
mod agent;
mod client;
mod far;
mod health;
mod wifi;
mod codec;
mod net;
mod stream;
mod ui;
mod update;
mod viewer;
mod wake;
mod wire;

#[cfg(feature = "dev")]
mod dev;
#[cfg(target_os = "linux")]
mod egl;
#[cfg(target_os = "linux")]
mod kms;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod outputs;
#[cfg(target_os = "linux")]
mod panel;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
mod system;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
mod xhost;

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod screen;
#[cfg(windows)]
mod selftest;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod window;

use anyhow::Result;

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// What both systems do with their arguments.
fn run(args: &[&str]) -> Result<()> {
    match args.first().copied() {
        // Double-clicked: offers to install when run from Downloads.
        #[cfg(windows)]
        None if install::start()? => Ok(()),
        // From the app menu: the page lists everything there is to open.
        None => {
            start_background()?;
            show_page()
        }
        // The page's Start button. A link carries nothing acted on beyond "start".
        Some(a) if a.starts_with("remote-desktop:") => {
            start_background()?;
            // The desktop asks here, while somebody is in front of it, whether this computer may be opened.
            #[cfg(target_os = "linux")]
            if linux::standing() == "ask" {
                return linux::allow();
            }
            Ok(())
        }
        #[cfg(windows)]
        Some("host") => host::run(),
        #[cfg(target_os = "linux")]
        Some("agent") => linux::run(),
        // Turns on what the service brings, from the page; the service, and what stands in for the app.
        #[cfg(target_os = "linux")]
        Some("extend") => system::extend(),
        #[cfg(target_os = "linux")]
        Some("set-up") => system::set_up(),
        #[cfg(target_os = "linux")]
        Some("service") => system::run(),
        #[cfg(target_os = "linux")]
        Some("standby") => system::stand_by(),
        Some("open") => viewer::run(args.get(1).and_then(|s| net::unhex(s)), None),
        Some("at") if args.len() == 2 => viewer::run(None, Some(args[1].into())),
        Some("version") => {
            println!("{}", update::VERSION);
            Ok(())
        }
        Some("send") => send(&strings(&args[1..])),
        #[cfg(windows)]
        Some("apply-update") => install::apply_update(),
        // Turns on what the service brings, from the page.
        #[cfg(windows)]
        Some("extend") => install::extend(),
        // The service and what it starts, and what sets it up as administrator.
        #[cfg(windows)]
        Some("service") => service::run(),
        #[cfg(windows)]
        Some("screen") => service::run_screen(),
        #[cfg(windows)]
        Some("standby") => host::stand_by(),
        #[cfg(windows)]
        Some("set-up") if args.len() == 2 => service::set_up(args[1]).inspect_err(|e| install::leave_reason(e)),
        #[cfg(windows)]
        Some("take-away") => service::take_away(),
        #[cfg(windows)]
        Some("finish-update") => service::finish_update(),
        #[cfg(windows)]
        Some("uninstall") => install::uninstall(),
        #[cfg(windows)]
        Some("selftest") => selftest::run(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10)),
        #[cfg(windows)]
        Some("selftest-viewer") => selftest::viewer(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10)),
        Some(a) if a.starts_with(|c: char| c.is_ascii_digit()) => viewer::run(None, Some(a.into())),
        Some(a) => dev_command(a, args),
    }
}

/// The part that answers the page and other devices. Nothing happens when it runs already.
fn start_background() -> Result<()> {
    if std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], agent::port()).into(), std::time::Duration::from_millis(300)).is_err() {
        // The service starts it, or else it could not use the protected screens.
        #[cfg(windows)]
        if service::installed() && service::start_app().is_ok() {
            return Ok(());
        }
        spawn(&[if cfg!(windows) { "host" } else { "agent" }])?;
    }
    Ok(())
}

fn show_page() -> Result<()> {
    #[cfg(windows)]
    window::browse(agent::SITE);
    #[cfg(target_os = "linux")]
    if !std::process::Command::new("xdg-open").arg(agent::SITE).status().is_ok_and(|s| s.success()) {
        return viewer::run(None, None);
    }
    Ok(())
}

/// Opens a device in a window of its own, for the page.
fn open_viewer(id: Option<net::Id>, address: Option<String>) -> Result<()> {
    match (id, address) {
        (_, Some(a)) => spawn(&["at", &a]),
        (Some(id), _) => spawn(&["open", &net::hex(&id)]),
        _ => anyhow::bail!("Choose a device."),
    }
}

/// Copies files to whoever is connected to this computer, or else to the device opened last.
fn send(files: &[String]) -> Result<()> {
    let watched = agent::ask("GET /devices").is_ok_and(|t| t.contains("\"viewer\":\""));
    if watched || net::devices().is_empty() {
        let r = if watched { stream::queue_files(files) } else { Err(anyhow::anyhow!("No device is connected.")) };
        return r.inspect_err(|e| client::notify(&format!("Nothing was sent. {e}")));
    }
    client::send_files(files)
}

/// Where this program is. After an update Linux says that the running one was deleted.
fn program() -> Result<std::path::PathBuf> {
    let p = std::env::current_exe()?;
    Ok(p.to_str().and_then(|s| s.strip_suffix(" (deleted)")).map(Into::into).unwrap_or(p))
}

/// Starts this program again, on its own, so it outlives the one that started it.
fn spawn(args: &[&str]) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut c = Command::new(program()?);
    #[cfg(target_os = "linux")]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    let mut c = c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    std::thread::spawn(move || c.wait());
    Ok(())
}

fn dev_command(name: &str, _args: &[&str]) -> Result<()> {
    #[cfg(feature = "dev")]
    match name {
        "icons" => return dev::icons(_args[1].as_ref()),
        "new-key" => return update::make_key(_args[1]),
        "sign-update" => return update::sign(_args[1], _args[2], _args.get(3).unwrap_or(&update::VERSION)),
        "previews" => return dev::previews(_args[1].as_ref()),
        #[cfg(windows)]
        "trial-mouse" => return host::trial_mouse(),
        #[cfg(windows)]
        "measure" => return capture::measure(_args),
        #[cfg(windows)]
        "trial-install" => return install::trial(),
        #[cfg(windows)]
        "trial-viewer" => return dev::trial_viewer(_args[1]),
        "probe" => return dev::probe(_args[1]),
        "demo-host" => return dev::demo_host(_args.contains(&"busy")),
        _ => {}
    }
    anyhow::bail!(
        "remote-desktop {}: \"{name}\" is not a command.\n\n  remote-desktop              show the page with your devices\n  remote-desktop 192.168.1.20 open the computer at this address\n  remote-desktop send FILES   copy files to the other computer",
        update::VERSION
    )
}

fn main() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(u32::MAX);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    update::run_newest(&args);
    #[cfg(feature = "dev")]
    if std::env::var("REMOTE_DESKTOP_BROKEN").is_ok_and(|v| v == update::VERSION) && args.first().is_some_and(|a| a == "host" || a == "agent" || a == "service") {
        std::process::exit(1);
    }
    if let Err(e) = run(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
