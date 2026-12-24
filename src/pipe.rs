//! Named pipes between the service, which runs as part of Windows, and the app, which runs as the
//! person. Whoever is at the other end is checked in both directions, as what goes through here can
//! press "Yes" on an administrator prompt, and carries passwords typed on the sign-in screen.
use crate::net;
pub use crate::wire::{answer, ask, get, put};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SUCCESS, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT};
use windows::Win32::Security::{GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
use windows::core::{HSTRING, PWSTR};

/// Reading and writing, without the right to put up a pipe of the same name.
const READ_WRITE: u32 = 0x0012_019B;

pub fn owned(h: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(h.0) }
}
pub fn raw(h: &impl AsRawHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn full(name: &str) -> String {
    format!(r"\\.\pipe\remote-desktop-{name}{}", if net::trial() { "-trial" } else { "" })
}

// ---------------------------------------------------------------- who is who

/// Who may do what, in Windows' own notation, for as long as this lives.
pub struct Rules(PSECURITY_DESCRIPTOR);
impl Rules {
    pub fn new(text: &str) -> Result<Self> {
        let mut d = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(text), SDDL_REVISION_1, &mut d, None)? };
        Ok(Rules(d))
    }
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: self.0.0, bInheritHandle: false.into() }
    }
}
impl Drop for Rules {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// The person a token stands for, as text.
pub fn sid_of(token: HANDLE) -> Result<String> {
    unsafe {
        let mut b = [0u64; 32];
        let mut n = 0;
        GetTokenInformation(token, TokenUser, Some(b.as_mut_ptr().cast()), size_of_val(&b) as u32, &mut n)?;
        let mut s = PWSTR::null();
        ConvertSidToStringSidW((*b.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut s)?;
        let t = s.to_string();
        LocalFree(Some(HLOCAL(s.0.cast())));
        Ok(t?)
    }
}

pub fn my_sid() -> Result<String> {
    unsafe {
        let mut t = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t)?;
        sid_of(raw(&owned(t)))
    }
}

/// Whether Windows itself, or an administrator, made this pipe or process.
fn is_from_windows(h: HANDLE) -> bool {
    unsafe {
        let (mut sid, mut d) = (PSID::default(), PSECURITY_DESCRIPTOR::default());
        if GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut sid), None, None, None, Some(&mut d)) != ERROR_SUCCESS {
            return false;
        }
        let yes = IsWellKnownSid(sid, WinLocalSystemSid).as_bool() || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool();
        LocalFree(Some(HLOCAL(d.0)));
        yes
    }
}

/// Whether the program at the other end is this one, started by the service. Started by anybody else
/// it could have been tampered with while it ran.
fn is_ours(pipe: &File) -> bool {
    if net::trial() {
        return true;
    }
    unsafe {
        let mut pid = 0;
        if GetNamedPipeClientProcessId(raw(pipe), &mut pid).is_err() {
            return false;
        }
        const LOOK: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x1000 | 0x2_0000); // query a little, read who owns it
        let Ok(p) = OpenProcess(LOOK, false, pid).map(|h| owned(h)) else { return false };
        let (mut path, mut n) = ([0u16; 1024], 1024);
        if QueryFullProcessImageNameW(raw(&p), PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut n).is_err() {
            return false;
        }
        let path = String::from_utf16_lossy(&path[..n as usize]);
        std::env::current_exe().is_ok_and(|me| me.to_string_lossy().eq_ignore_ascii_case(&path)) && is_from_windows(raw(&p))
    }
}

// ---------------------------------------------------------------- the two ends

/// Answers on a pipe that only `person` and Windows can open. `each` runs on a thread of its own and is
/// told whether the other end is the app as the service started it.
pub fn serve(name: &str, person: &str, each: impl Fn(File, bool) + Send + Sync + 'static) -> Result<()> {
    let rules = Rules::new(&if net::trial() { format!("D:P(A;;GA;;;{person})") } else { format!("O:SYD:P(A;;GA;;;SY)(A;;{READ_WRITE:#x};;;{person})") })?;
    let (name, sa) = (HSTRING::from(full(name)), rules.attributes());
    let make = |first: FILE_FLAGS_AND_ATTRIBUTES| -> Result<File> {
        let h = unsafe { CreateNamedPipeW(&name, PIPE_ACCESS_DUPLEX | first, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, 1 << 20, 1 << 16, 0, Some(&sa)) };
        ensure!(h != INVALID_HANDLE_VALUE, "pipe: {}", std::io::Error::last_os_error());
        Ok(File::from(owned(h)))
    };
    let each = std::sync::Arc::new(each);
    let mut next = make(FILE_FLAG_FIRST_PIPE_INSTANCE)?;
    loop {
        let r = unsafe { ConnectNamedPipe(raw(&next), None) };
        let up = r.is_ok() || r.is_err_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult());
        // The next one is there before this one can close, so nobody else can take the name in between.
        let now = std::mem::replace(&mut next, make(FILE_FLAGS_AND_ATTRIBUTES(0))?);
        if up {
            let each = each.clone();
            std::thread::spawn(move || {
                let ours = is_ours(&now);
                each(now, ours)
            });
        }
    }
}

pub fn connect(name: &str) -> Result<File> {
    for _ in 0..20 {
        // The other end may learn who this is, but not act as them.
        let r = std::fs::OpenOptions::new().access_mode(READ_WRITE).security_qos_flags(SECURITY_IDENTIFICATION.0).open(full(name));
        match r {
            Ok(f) => {
                ensure!(net::trial() || is_from_windows(raw(&f)), "another program pretends to be the service");
                return Ok(f);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(e) => return Err(e).context("the service does not run"),
        }
    }
    anyhow::bail!("the service is busy")
}
