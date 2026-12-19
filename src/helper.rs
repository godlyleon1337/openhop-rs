//! Pause the optional OpenCode-WARP helper while DeepSeek Heaven rotates the egress IP.
//!
//! OpenCode's plugin routes provider traffic through `opencode-warp.exe` (127.0.0.1:8118)
//! when it is installed. Our own proxy cannot see that hop, so a rotation window would not
//! block the user unless the helper is frozen too. The helper is suspended for the window
//! (after rotating its own exit), and a detached watchdog resumes it as soon as the gate
//! closes or expires, even if the guard process goes away mid-rotation.

use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::util::{self, Cfg};

const HELPER_EXE: &str = "opencode-warp.exe";
const HELPER_PORT: u16 = 8118;
const HELPER_CONNECT_TIMEOUT: Duration = Duration::from_millis(350);

#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(process: *mut core::ffi::c_void) -> i32;
    fn NtResumeProcess(process: *mut core::ffi::c_void) -> i32;
}

fn helper_process_ids() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == 0 || snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(HELPER_EXE) {
                    out.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

fn helper_open() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], HELPER_PORT));
    TcpStream::connect_timeout(&addr, HELPER_CONNECT_TIMEOUT).is_ok()
}

/// True when the optional OpenCode-WARP helper is listening on its proxy port.
pub fn listening() -> bool {
    helper_open()
}

fn suspend_pid(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};
    unsafe {
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if h == 0 {
            return false;
        }
        let status = NtSuspendProcess(h as *mut core::ffi::c_void);
        CloseHandle(h);
        status >= 0
    }
}

fn resume_pid(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};
    unsafe {
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if h == 0 {
            return false;
        }
        let status = NtResumeProcess(h as *mut core::ffi::c_void);
        CloseHandle(h);
        status >= 0
    }
}

fn marker_pid(cfg: &Cfg) -> Option<u32> {
    util::read_json(&cfg.helper_pause_file)
        .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
        .map(|p| p as u32)
}

fn write_marker(cfg: &Cfg, pid: u32) {
    util::write_json(
        &cfg.helper_pause_file,
        &json!({"pid": pid, "since": util::now_i()}),
    );
}

/// Rotate the helper's own egress exit (best effort). Returns (ok, detail).
pub fn rotate_egress() -> (bool, String) {
    let path = util::appdata().join("opencode-warp").join("control.json");
    let Some(v) = util::read_json(&path) else {
        return (false, "no control.json".into());
    };
    let addr = v.get("addr").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let token = v.get("token").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if addr.is_empty() || token.is_empty() {
        return (false, "control.json missing addr/token".into());
    }
    let Ok(sock) = addr.to_socket_addrs().ok().and_then(|mut it| it.next()).ok_or(()) else {
        return (false, format!("bad control address {addr}"));
    };
    let mut stream = match TcpStream::connect_timeout(&sock, Duration::from_secs(2)) {
        Ok(s) => s,
        Err(e) => return (false, format!("connect {addr}: {e}")),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let body = r#"{"key":"","force":true}"#;
    let req = format!(
        "POST /rotate HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if let Err(e) = stream.write_all(req.as_bytes()).and_then(|_| stream.flush()) {
        return (false, format!("send: {e}"));
    }
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let Some((_, raw_body)) = text.split_once("\r\n\r\n") else {
        return (false, "empty reply".into());
    };
    let Ok(reply) = serde_json::from_str::<serde_json::Value>(raw_body.trim()) else {
        return (false, format!("bad reply: {}", raw_body.chars().take(80).collect::<String>()));
    };
    let rotated = reply.get("rotated").and_then(|x| x.as_bool()).unwrap_or(false);
    let v6 = reply
        .get("v6")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let message = reply
        .get("message")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if rotated {
        let label = if !v6.is_empty() {
            v6
        } else if !message.is_empty() {
            message
        } else {
            "fresh exit".into()
        };
        (true, label)
    } else {
        (false, if message.is_empty() { raw_body.chars().take(80).collect() } else { message })
    }
}

fn spawn_watchdog(pid: u32) {
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("--helper-watchdog")
            .arg(pid.to_string())
            .creation_flags(crate::win::DETACHED_PROCESS | crate::win::CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Freeze the helper for a rotation window. Returns its PID when it was paused (or already
/// held by us). Spawns a detached watchdog that resumes it if the gate closes or expires.
pub fn pause(cfg: &Cfg) -> Option<u32> {
    if let Some(pid) = marker_pid(cfg) {
        let alive = helper_process_ids().contains(&pid);
        if alive {
            return Some(pid);
        }
        let _ = fs::remove_file(&cfg.helper_pause_file);
    }
    if !helper_open() {
        return None;
    }
    let pids = helper_process_ids();
    let Some(&pid) = pids.last() else {
        return None;
    };
    write_marker(cfg, pid);
    spawn_watchdog(pid);
    if suspend_pid(pid) {
        Some(pid)
    } else {
        let _ = fs::remove_file(&cfg.helper_pause_file);
        None
    }
}

/// Atomically claim the pause marker, resume the recorded helper PID, and drop the marker.
/// Safe to call from both the guard and the watchdog: only one claim wins.
fn claim_and_resume(cfg: &Cfg) -> Option<u32> {
    let marker = &cfg.helper_pause_file;
    let claim = marker.with_extension("claim");
    if fs::rename(marker, &claim).is_err() {
        return None;
    }
    let pid = util::read_json(&claim)
        .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
        .map(|p| p as u32);
    let resumed = pid.and_then(|p| {
        resume_pid(p);
        Some(p)
    });
    let _ = fs::remove_file(&claim);
    resumed
}

/// Lift the helper pause (idempotent). Returns the resumed PID when this call resumed it.
pub fn resume(cfg: &Cfg) -> Option<u32> {
    claim_and_resume(cfg)
}

/// Detached watchdog process entry: waits until the rotation gate closes/expires, then resumes.
pub fn watchdog(cfg: &Cfg, pid: u32) {
    loop {
        std::thread::sleep(Duration::from_millis(350));
        if marker_pid(cfg) != Some(pid) {
            return;
        }
        if util::rotation_gate_remaining(cfg) <= 0 {
            let _ = claim_and_resume(cfg);
            return;
        }
    }
}

/// Clear any leftover marker (guard startup). Resumes the recorded helper if present.
pub fn resume_stale(cfg: &Cfg) -> Option<u32> {
    claim_and_resume(cfg)
}
