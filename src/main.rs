// Each system uses its own half of the shared code.
#![allow(dead_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]
mod agent;
mod client;
mod codec;
mod install;
mod net;
#[cfg(target_os = "linux")]
mod viewer;

#[cfg(windows)]
mod bench;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod selftest;

use anyhow::Result;

#[cfg(windows)]
fn run(args: &[&str]) -> Result<()> {
    let secs = |d| args.get(1).and_then(|s| s.parse().ok()).unwrap_or(d);
    match args.first().copied() {
        // Double-clicked: offers to install when run from Downloads, else starts the host.
        None if install::start()? => Ok(()),
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        None | Some("host") => {
            // One host per PC: the port is taken when it already runs.
            let Ok(l) = std::net::TcpListener::bind(("0.0.0.0", net::host_port())) else { return Ok(()) };
            host::log("SideScreen host started");
            std::thread::spawn(install::wait_for_quit);
            std::thread::spawn(|| net::answer_discovery().inspect_err(|e| host::log(&format!("discovery: {e:#}"))));
            std::thread::spawn(|| agent::run(|| Ok(())).inspect_err(|e| host::log(&format!("page endpoint: {e:#}"))));
            host::serve(l, net::Door::new(Box::new(host::Dialog::default())), true)
        }
        // From the web page. The link carries nothing that is acted on beyond "start".
        Some(a) if a.starts_with("sidescreen:") => run(&["host"]),
        Some("send") => host::queue_files(&args[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        Some("bench") => bench::run(secs(10)),
        Some("selftest") => selftest::run(secs(10)),
        Some("selftest-viewer") => selftest::viewer(secs(10)),
        Some(a) => anyhow::bail!("unknown command {a}"),
    }
}

#[cfg(target_os = "linux")]
fn run(args: &[&str]) -> Result<()> {
    match args.first().copied() {
        Some("send") => client::send_files(&args[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        // From the web page or the app menu. A link carries nothing that is acted on beyond "start".
        None => viewer::run(None),
        Some(a) if a.starts_with("sidescreen:") => viewer::run(None),
        Some("agent") => agent::run(open_viewer),
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        Some(a) if a.starts_with(|c: char| c.is_ascii_digit()) => viewer::run(Some(a.into())),
        Some(a) => anyhow::bail!("unknown command {a}\n\nsidescreen            show the PC's screen\nsidescreen 192.168.x  the same, at a known address\nsidescreen send FILE  copy files to the PC\n\n{}", viewer::HELP),
    }
}

#[cfg(target_os = "linux")]
fn open_viewer() -> Result<()> {
    let mut c = std::process::Command::new(std::env::current_exe()?).spawn()?;
    std::thread::spawn(move || c.wait());
    Ok(())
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
