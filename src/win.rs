//! Windows helpers: hidden command runner, process detection, single-instance mutex and autostart.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Threading::CreateMutexW;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const DETACHED_PROCESS: u32 = 0x0000_0008;

static MUTEX_HANDLE: OnceLock<isize> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Run a program hidden and collect stdout/stderr with a timeout.
pub fn run_hidden(program: &str, args: &[&str], timeout: Duration) -> Option<(i32, String, String)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = out_pipe.take() {
            use std::io::Read;
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = err_pipe.take() {
            use std::io::Read;
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let start = Instant::now();
    let mut status: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st.code().unwrap_or(-1));
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            status = Some(-1);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    Some((status.unwrap_or(-1), out, err))
}

/// Names of every running process, lower-case.
pub fn process_names() -> Vec<String> {
    let mut names = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return names;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                names.push(name.to_lowercase());
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    names
}

pub fn process_running(names: &[&str]) -> bool {
    let running = process_names();
    running.iter().any(|n| names.iter().any(|wanted| n == wanted))
}

pub fn process_name_by_pid(pid: u32) -> Option<String> {
    let mut found = None;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == pid {
                    let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                    found = Some(String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase());
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    found
}

pub fn opencode_running() -> bool {
    process_running(&["opencode.exe", "opencode-cli.exe", "opencode-pty.exe", "opencode"])
}

/// Acquire a named single-instance mutex. Returns false when another instance holds it.
pub fn acquire_single_instance(name: &str) -> bool {
    unsafe {
        let w = wide(&format!("Local\\{name}"));
        let handle = CreateMutexW(std::ptr::null(), 0, w.as_ptr());
        if handle == 0 {
            return false;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return false;
        }
        let _ = MUTEX_HANDLE.set(handle);
        true
    }
}

/// Set or remove the HKCU Run autostart value.
pub fn set_autostart(value_name: &str, command: Option<&str>) -> bool {
    unsafe {
        let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let mut key: HKEY = 0;
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key) != 0 {
            return false;
        }
        let vname = wide(value_name);
        let ok = match command {
            Some(cmd) => {
                let bytes = wide(cmd);
                RegSetValueExW(
                    key,
                    vname.as_ptr(),
                    0,
                    REG_SZ,
                    bytes.as_ptr() as *const u8,
                    (bytes.len() * 2) as u32,
                ) == 0
            }
            None => RegDeleteValueW(key, vname.as_ptr()) == 0,
        };
        RegCloseKey(key);
        ok
    }
}

/// Read the HKCU Run autostart value, if present.
pub fn get_autostart(value_name: &str) -> Option<String> {
    unsafe {
        let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let mut key: HKEY = 0;
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) != 0 {
            return None;
        }
        let vname = wide(value_name);
        let mut ty: u32 = 0;
        let mut cb: u32 = 0;
        let mut found = false;
        if RegQueryValueExW(key, vname.as_ptr(), std::ptr::null_mut(), &mut ty, std::ptr::null_mut(), &mut cb) == 0
            && cb > 0
            && cb < 65536
        {
            let mut buf = vec![0u8; cb as usize];
            let mut cb2 = cb;
            if RegQueryValueExW(key, vname.as_ptr(), std::ptr::null_mut(), &mut ty, buf.as_mut_ptr(), &mut cb2) == 0 {
                found = true;
            }
            RegCloseKey(key);
            if found {
                let u16s: Vec<u16> = buf
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|&c| c != 0)
                    .collect();
                return Some(String::from_utf16_lossy(&u16s));
            }
            return None;
        }
        RegCloseKey(key);
        None
    }
}

pub fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --tray", exe.display()))
}

pub fn file_mtime(path: &Path) -> f64 {
    path.metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// True when this process is attached to a console (interactive CLI use).
pub fn has_console() -> bool {
    unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() != 0 }
}

/// GUI-subsystem CLI modes: when stdout/stderr were not redirected, attach to the
/// parent console and point the missing handles at CONOUT$ so output is visible.
pub fn attach_console_if_needed() {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let err = GetStdHandle(STD_ERROR_HANDLE);
        let bad = |h: isize| h == 0 || h == -1;
        if !bad(out) && !bad(err) {
            return; // pipes or files already wired up
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let h = CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if h != 0 && h != -1 {
            if bad(out) {
                SetStdHandle(STD_OUTPUT_HANDLE, h);
            }
            if bad(err) {
                SetStdHandle(STD_ERROR_HANDLE, h);
            }
        }
    }
}
