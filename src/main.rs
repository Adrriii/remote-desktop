// Each system uses its own half of the shared code.
#![allow(dead_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]
mod agent;
mod client;
mod codec;
mod net;
mod stream;
mod ui;
mod viewer;

#[cfg(feature = "dev")]
mod dev;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod panel;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
mod wayland;

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod selftest;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod window;

use anyhow::Result;

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[cfg(windows)]
fn run(args: &[&str]) -> Result<()> {
    match args.first().copied() {
        // Double-clicked: offers to install when run from Downloads, else starts the host.
        None if install::start()? => Ok(()),
        None | Some("host") => host::run(),
        // From the web page. The link carries nothing that is acted on beyond "start".
        Some(a) if a.starts_with("remote-desktop:") => host::run(),
        Some("open") => viewer::run(args.get(1).and_then(|s| net::unhex(s)), None),
        Some("at") if args.len() == 2 => viewer::run(None, Some(args[1].into())),
        Some("send") => stream::queue_files(&strings(&args[1..])).inspect_err(|e| window::tell(&ui::Panel::Failed(e.to_string()))),
        Some("uninstall") => install::uninstall(),
        Some("selftest") => selftest::run(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10)),
        Some("selftest-viewer") => selftest::viewer(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10)),
        Some(a) => dev_command(a, args),
    }
}

#[cfg(target_os = "linux")]
fn run(args: &[&str]) -> Result<()> {
    match args.first().copied() {
        // From the app menu or the web page. A link carries nothing acted on beyond "start".
        None => viewer::run(None, None),
        // The page's Start button: only the background app, no window. It may run already. The desktop
        // asks here, while somebody is in front of it, whether this computer may be controlled.
        Some("remote-desktop:ready") => {
            let _ = spawn(&["agent"]);
            if portal::possible() && !portal::allowed() { linux::allow() } else { Ok(()) }
        }
        Some(a) if a.starts_with("remote-desktop:") => viewer::run(None, None),
        Some("open") => viewer::run(args.get(1).and_then(|s| net::unhex(s)), None),
        Some("at") if args.len() == 2 => viewer::run(None, Some(args[1].into())),
        Some("agent") => linux::run(|id, address| match (id, address) {
            (_, Some(a)) => spawn(&["at", &a]),
            (Some(id), _) => spawn(&["open", &net::hex(&id)]),
            _ => spawn(&[]),
        }),
        Some("send") => client::send_files(&strings(&args[1..])),
        Some(a) if a.starts_with(|c: char| c.is_ascii_digit()) => viewer::run(None, Some(a.into())),
        Some(a) => dev_command(a, args),
    }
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
        "previews" => return dev::previews(_args[1].as_ref()),
        #[cfg(windows)]
        "trial-mouse" => return host::trial_mouse(),
        #[cfg(windows)]
        "trial-install" => return install::trial(),
        #[cfg(windows)]
        "trial-viewer" => return dev::trial_viewer(_args[1]),
        "probe" => return dev::probe(_args[1]),
        "demo-host" => return dev::demo_host(_args.contains(&"busy")),
        _ => {}
    }
    anyhow::bail!(
        "remote-desktop {}: \"{name}\" is not a command.\n\n  remote-desktop              open\n  remote-desktop 192.168.1.20 open the PC at this address\n  remote-desktop send FILES   copy files to the other machine",
        env!("CARGO_PKG_VERSION")
    )
}

fn main() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(u32::MAX);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
