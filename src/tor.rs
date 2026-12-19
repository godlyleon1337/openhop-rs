//! Portable Tor manager and control-port helpers.

use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net::{
    curl_run, local_port_open, spawn_detached, test_socks5_alive, TOR_BROWSER_SOCKS_PORT, TOR_DEFAULT_SOCKS_PORT,
};
use crate::util::{now, Cfg};
use crate::win::{process_name_by_pid, run_hidden};

pub const TOR_CONTROL_PORT: u16 = 9051;
const TOR_EXCLUDE_MAX: usize = 200;
const TOR_FRESH_MAX: usize = 300;

pub fn find_tor_exe(cfg: &Cfg) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = vec![
        cfg.tor_dir.join("tor").join("tor.exe"),
        cfg.tor_dir.join("Tor").join("tor.exe"),
        cfg.tor_dir.join("tor.exe"),
    ];
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(var) {
            cands.push(PathBuf::from(pf).join("Tor Browser/Browser/TorBrowser/Tor/tor.exe"));
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        cands.push(PathBuf::from(&home).join("Desktop/Tor Browser/Browser/TorBrowser/Tor/tor.exe"));
        cands.push(PathBuf::from(&home).join("OneDrive/Desktop/Tor Browser/Browser/TorBrowser/Tor/tor.exe"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let p = PathBuf::from(local).join("Programs/Tor Browser/Browser/TorBrowser/Tor/tor.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = cands.into_iter().find(|p| p.is_file()) {
        return Some(p);
    }
    if cfg.tor_dir.is_dir() {
        if let Some(p) = find_file_recursive(&cfg.tor_dir, "tor.exe", 4) {
            return Some(p);
        }
    }
    None
}

fn find_file_recursive(dir: &std::path::Path, name: &str, depth: u32) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let Ok(rd) = fs::read_dir(dir) else { return None };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_file() && p.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case(name)).unwrap_or(false) {
            return Some(p);
        }
        if p.is_dir() {
            if let Some(found) = find_file_recursive(&p, name, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

pub fn get_active_tor_target() -> Option<(String, u16)> {
    for p in [TOR_BROWSER_SOCKS_PORT, TOR_DEFAULT_SOCKS_PORT] {
        if test_socks5_alive("127.0.0.1", p, Duration::from_millis(1200)) {
            return Some(("127.0.0.1".into(), p));
        }
    }
    None
}

pub fn is_portable_tor_running(cfg: &Cfg) -> bool {
    let Ok(text) = fs::read_to_string(&cfg.tor_pid_file) else { return false };
    let Ok(pid) = text.trim().parse::<u32>() else { return false };
    process_name_by_pid(pid).map(|n| n.contains("tor")).unwrap_or(false)
}

fn tor_bundle_urls() -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(out) = curl_run(
        &[
            "-L".into(), "-s".into(), "-m".into(), "8".into(), "-A".into(), "Mozilla/5.0".into(),
            "https://aus1.torproject.org/torbrowser/update_3/release/downloads.json".into(),
        ],
        Duration::from_secs(12),
    ) {
        if let Ok(v) = serde_json::from_str::<Value>(&out) {
            if let Some(ver) = v.get("version").and_then(|x| x.as_str()) {
                urls.push(format!(
                    "https://dist.torproject.org/torbrowser/{ver}/tor-expert-bundle-windows-x86_64-{ver}.tar.gz"
                ));
                urls.push(format!(
                    "https://archive.org/download/tor-expert-bundle-{ver}/tor-expert-bundle-windows-x86_64-{ver}.tar.gz"
                ));
            }
        }
    }
    urls.extend(
        [
            "https://archive.org/download/tor-expert-bundle-14.0.7/tor-expert-bundle-windows-x86_64-14.0.7.tar.gz",
            "https://tor.calyxinstitute.org/dist/torbrowser/14.0.7/tor-expert-bundle-windows-x86_64-14.0.7.tar.gz",
            "https://tor.eff.org/dist/torbrowser/14.0.7/tor-expert-bundle-windows-x86_64-14.0.7.tar.gz",
            "https://dist.torproject.org/torbrowser/14.0.7/tor-expert-bundle-windows-x86_64-14.0.7.tar.gz",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    urls
}

pub fn download_and_extract_tor(cfg: &Cfg) -> (bool, String) {
    let _ = fs::create_dir_all(&cfg.tor_dir);
    let _ = fs::create_dir_all(&cfg.tor_data_dir);
    if let Some(exe) = find_tor_exe(cfg) {
        return (true, format!("Tor already installed at {}", exe.display()));
    }
    let tar_path = cfg.tor_dir.join(format!("tor-expert-bundle-{}.tar.gz", std::process::id()));
    let mut downloaded = false;
    let mut last_err = String::new();
    for url in tor_bundle_urls() {
        let args: Vec<String> = vec![
            "-L".into(), "-s".into(), "-m".into(), "60".into(), "-A".into(), "Mozilla/5.0".into(),
            "-o".into(), tar_path.to_string_lossy().into_owned(), url.clone(),
        ];
        let _ = curl_run(&args, Duration::from_secs(65));
        if fs::metadata(&tar_path).map(|m| m.len() > 1024 * 1024).unwrap_or(false) {
            downloaded = true;
            break;
        }
        last_err = format!("download failed: {url}");
    }
    if !downloaded {
        let _ = fs::remove_file(&tar_path);
        return (false, format!("Couldn't download Tor: {}", if last_err.is_empty() { "network timeout".into() } else { last_err }));
    }
    let tar = if PathBuf::from(r"C:\Windows\System32\tar.exe").is_file() {
        r"C:\Windows\System32\tar.exe".to_string()
    } else {
        "tar.exe".to_string()
    };
    let (rc, _, _) = run_hidden(
        &tar,
        &["-xf", &tar_path.to_string_lossy(), "-C", &cfg.tor_dir.to_string_lossy()],
        Duration::from_secs(60),
    )
    .unwrap_or((-1, String::new(), String::new()));
    let _ = fs::remove_file(&tar_path);
    if rc != 0 {
        return (false, "Couldn't unpack Tor".into());
    }
    match find_tor_exe(cfg) {
        Some(exe) => (true, format!("Tor installed at {}", exe.display())),
        None => (false, "Tor was unpacked but tor.exe wasn't found.".into()),
    }
}

pub fn start_portable_tor(cfg: &Cfg) -> (bool, String) {
    if test_socks5_alive("127.0.0.1", TOR_DEFAULT_SOCKS_PORT, Duration::from_millis(1200))
        || test_socks5_alive("127.0.0.1", TOR_BROWSER_SOCKS_PORT, Duration::from_millis(1200))
    {
        let t = get_active_tor_target().unwrap_or(("127.0.0.1".into(), TOR_DEFAULT_SOCKS_PORT));
        return (true, format!("Tor is already running on {}:{}", t.0, t.1));
    }
    let exe = match find_tor_exe(cfg) {
        Some(e) => e,
        None => {
            let (ok, msg) = download_and_extract_tor(cfg);
            if !ok {
                return (false, msg);
            }
            match find_tor_exe(cfg) {
                Some(e) => e,
                None => return (false, "tor.exe is missing after installing.".into()),
            }
        }
    };
    let _ = fs::create_dir_all(&cfg.tor_data_dir);
    if let Some(p) = cfg.tor_log.parent() {
        let _ = fs::create_dir_all(p);
    }
    let args: Vec<String> = vec![
        "--SocksPort".into(),
        format!("127.0.0.1:{TOR_DEFAULT_SOCKS_PORT}"),
        "--ControlPort".into(),
        format!("127.0.0.1:{TOR_CONTROL_PORT}"),
        "--CookieAuthentication".into(),
        "0".into(),
        "--DataDirectory".into(),
        cfg.tor_data_dir.to_string_lossy().into_owned(),
        "--Log".into(),
        format!("notice file {}", cfg.tor_log.to_string_lossy()),
    ];
    match spawn_detached(&exe.to_string_lossy(), &args, None, &[], None, true) {
        Ok(pid) => {
            let _ = fs::write(&cfg.tor_pid_file, pid.to_string());
        }
        Err(e) => return (false, format!("Couldn't start tor.exe: {e}")),
    }
    for _ in 0..25 {
        if test_socks5_alive("127.0.0.1", TOR_DEFAULT_SOCKS_PORT, Duration::from_millis(1200)) {
            return (true, format!("Tor started on 127.0.0.1:{TOR_DEFAULT_SOCKS_PORT}"));
        }
        thread::sleep(Duration::from_secs(1));
    }
    (false, format!("Tor started but port {TOR_DEFAULT_SOCKS_PORT} didn't answer in time."))
}

pub fn stop_portable_tor(cfg: &Cfg) -> (bool, String) {
    let Ok(text) = fs::read_to_string(&cfg.tor_pid_file) else {
        return (true, "Tor isn't running.".into());
    };
    if let Ok(pid) = text.trim().parse::<u32>() {
        if process_name_by_pid(pid).map(|n| n.contains("tor")).unwrap_or(false) {
            let _ = run_hidden("taskkill", &["/F", "/PID", &pid.to_string()], Duration::from_secs(5));
        }
    }
    let _ = fs::remove_file(&cfg.tor_pid_file);
    (true, format!("Tor stopped (PID {}).", text.trim()))
}

pub fn signal_tor_newnym(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(1200),
    ) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(1500)));
    if s.write_all(b"AUTHENTICATE \"\"\r\n").is_err() {
        return false;
    }
    let mut b = [0u8; 512];
    let Ok(n) = s.read(&mut b) else { return false };
    if !b[..n].windows(3).any(|w| w == b"250") {
        return false;
    }
    if s.write_all(b"SIGNAL NEWNYM\r\n").is_err() {
        return false;
    }
    let Ok(n2) = s.read(&mut b) else { return false };
    b[..n2].windows(3).any(|w| w == b"250")
}

fn read_control_reply(s: &mut TcpStream, buf: &mut Vec<u8>) -> (i32, Vec<String>) {
    let mut lines: Vec<String> = Vec::new();
    let mut in_data = false;
    let mut tmp = [0u8; 8192];
    loop {
        while !buf.windows(2).any(|w| w == b"\r\n") {
            if buf.len() > 1_000_000 {
                return (0, lines);
            }
            match s.read(&mut tmp) {
                Ok(0) | Err(_) => return (0, lines),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        let idx = buf.windows(2).position(|w| w == b"\r\n").unwrap_or(0);
        let line = String::from_utf8_lossy(&buf[..idx]).into_owned();
        buf.drain(..idx + 2);
        if in_data {
            if line == "." {
                in_data = false;
            } else {
                lines.push(line);
            }
            continue;
        }
        if line.len() < 4 {
            return (0, lines);
        }
        let code: i32 = line[..3].parse().unwrap_or(0);
        lines.push(line[4..].to_string());
        let sep = line.as_bytes()[3];
        if sep == b'+' {
            in_data = true;
        } else if sep == b' ' {
            return (code, lines);
        }
    }
}

pub fn tor_control(commands: &[String], port: u16, timeout: Duration) -> Option<Vec<(i32, Vec<String>)>> {
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().ok()?;
    let mut s = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let mut buf = Vec::new();
    s.write_all(b"AUTHENTICATE \"\"\r\n").ok()?;
    if read_control_reply(&mut s, &mut buf).0 != 250 {
        return None;
    }
    let mut out = Vec::new();
    for cmd in commands {
        if cmd.contains('\r') || cmd.contains('\n') {
            return None;
        }
        s.write_all(cmd.as_bytes()).ok()?;
        s.write_all(b"\r\n").ok()?;
        out.push(read_control_reply(&mut s, &mut buf));
    }
    let _ = s.write_all(b"QUIT\r\n");
    Some(out)
}

pub fn owns_tor_control(cfg: &Cfg) -> bool {
    if !is_portable_tor_running(cfg) {
        return false;
    }
    if get_active_tor_target() != Some(("127.0.0.1".into(), TOR_DEFAULT_SOCKS_PORT)) {
        return false;
    }
    let Ok(pid) = fs::read_to_string(&cfg.tor_pid_file).map(|s| s.trim().to_string()) else { return false };
    let Some(res) = tor_control(&["GETINFO process/pid".into()], TOR_CONTROL_PORT, Duration::from_secs(3)) else {
        return false;
    };
    if res.first().map(|r| r.0) != Some(250) {
        return false;
    }
    res[0].1.iter().any(|l| l.strip_prefix("process/pid=").map(|p| p.trim() == pid).unwrap_or(false))
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = T.iter().position(|&t| t == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn tor_consensus_exits(cfg: &Cfg) -> Vec<(String, String, bool)> {
    if !owns_tor_control(cfg) {
        return Vec::new();
    }
    let Some(res) = tor_control(&["GETINFO ns/all".into()], TOR_CONTROL_PORT, Duration::from_secs(15)) else {
        return Vec::new();
    };
    if res.first().map(|r| r.0) != Some(250) {
        return Vec::new();
    }
    let mut exits: Vec<(String, String, bool)> = Vec::new();
    let mut cur: Option<usize> = None;
    for line in &res[0].1 {
        if let Some(rest) = line.strip_prefix("r ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            cur = None;
            if parts.len() >= 8 && !parts[6].contains(':') {
                if let Some(raw) = b64_decode(parts[2]) {
                    let fp: String = raw.iter().map(|b| format!("{b:02X}")).collect();
                    if fp.len() == 40 {
                        exits.push((parts[6].to_string(), fp, false));
                        cur = Some(exits.len() - 1);
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("s ") {
            if let Some(i) = cur {
                let flags: Vec<&str> = rest.split_whitespace().collect();
                if !flags.contains(&"Exit") || !flags.contains(&"Running") {
                    exits.pop();
                    cur = None;
                } else {
                    let fast = flags.contains(&"Fast");
                    let e = &mut exits[i];
                    e.2 = fast;
                    cur = None;
                }
            }
        }
    }
    exits
}

fn pseudo_random(seed: u64) -> u64 {
    // xorshift64*
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn sample<T: Clone>(items: &[T], k: usize, seed: u64) -> Vec<T> {
    let mut pool = items.to_vec();
    let mut state = seed.max(1);
    let k = k.min(pool.len());
    for i in 0..k {
        state = pseudo_random(state);
        let j = i + (state as usize) % (pool.len() - i);
        pool.swap(i, j);
    }
    pool.truncate(k);
    pool
}

pub fn clear_tor_exit_pin(cfg: &Cfg) -> bool {
    if !owns_tor_control(cfg) {
        return false;
    }
    let cmds: Vec<String> = vec!["RESETCONF ExitNodes".into(), "RESETCONF StrictNodes".into()];
    match tor_control(&cmds, TOR_CONTROL_PORT, Duration::from_secs(3)) {
        Some(r) => r.iter().all(|(c, _)| *c == 250),
        None => false,
    }
}

fn reset_exclude(cfg: &Cfg) -> bool {
    match tor_control(&["RESETCONF ExcludeExitNodes".into()], TOR_CONTROL_PORT, Duration::from_secs(3)) {
        Some(r) => r.first().map(|x| x.0) == Some(250),
        None => false,
    }
}

pub fn clear_tor_exclude_exits(cfg: &Cfg) -> bool {
    if !owns_tor_control(cfg) {
        return false;
    }
    reset_exclude(cfg)
}

/// Pin openhop's own Tor to consensus exits whose IPv4 is not in used_addrs.
pub fn set_tor_fresh_exit_nodes(cfg: &Cfg, used_addrs: &[String]) -> (bool, usize, usize) {
    if !owns_tor_control(cfg) {
        return (false, 0, 0);
    }
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for a in used_addrs {
        if let Ok(v4) = a.trim().parse::<std::net::Ipv4Addr>() {
            used.insert(v4.to_string());
        }
    }
    let exits = tor_consensus_exits(cfg);
    if exits.is_empty() {
        return (false, 0, used.len());
    }
    let mut fast_fps: Vec<String> = Vec::new();
    let mut other_fps: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (ip, fp, fast) in exits {
        if used.contains(&ip) || seen.contains(&fp) {
            continue;
        }
        seen.insert(fp.clone());
        if fast {
            fast_fps.push(fp);
        } else {
            other_fps.push(fp);
        }
    }
    if fast_fps.is_empty() && other_fps.is_empty() {
        clear_tor_exit_pin(cfg);
        return (false, 0, used.len());
    }
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut fps = if fast_fps.len() >= TOR_FRESH_MAX {
        sample(&fast_fps, TOR_FRESH_MAX, seed)
    } else {
        let room = TOR_FRESH_MAX - fast_fps.len();
        let mut f = fast_fps.clone();
        f.extend(sample(&other_fps, room.min(other_fps.len()), seed ^ 0xA5A5));
        f
    };
    if fps.is_empty() {
        clear_tor_exit_pin(cfg);
        return (false, 0, used.len());
    }
    let count = fps.len();
    let joined = fps.join(",");
    let cmds: Vec<String> = vec![
        format!("SETCONF ExitNodes=\"{joined}\""),
        "SETCONF StrictNodes=1".into(),
        "RESETCONF ExcludeExitNodes".into(),
    ];
    let ok = match tor_control(&cmds, TOR_CONTROL_PORT, Duration::from_secs(5)) {
        Some(r) => r.iter().all(|(c, _)| *c == 250),
        None => false,
    };
    if ok {
        (true, count, used.len())
    } else {
        clear_tor_exit_pin(cfg);
        reset_exclude(cfg);
        (false, 0, used.len())
    }
}

pub fn set_tor_exclude_exits(cfg: &Cfg, addrs: &[String]) -> (bool, usize) {
    if !owns_tor_control(cfg) {
        return (false, 0);
    }
    let mut clean: Vec<String> = Vec::new();
    for a in addrs {
        if let Ok(ip) = a.trim().parse::<std::net::Ipv4Addr>() {
            let s = ip.to_string();
            if let Some(pos) = clean.iter().position(|x| x == &s) {
                clean.remove(pos);
            }
            clean.push(s);
        }
    }
    if clean.len() > TOR_EXCLUDE_MAX {
        clean = clean[clean.len() - TOR_EXCLUDE_MAX..].to_vec();
    }
    if clean.is_empty() {
        return (reset_exclude(cfg), 0);
    }
    let joined = clean.join(",");
    let cmd = format!("SETCONF ExcludeExitNodes=\"{joined}\"");
    match tor_control(&[cmd], TOR_CONTROL_PORT, Duration::from_secs(5)) {
        Some(r) if r.first().map(|x| x.0) == Some(250) => (true, clean.len()),
        _ => {
            reset_exclude(cfg);
            (false, 0)
        }
    }
}

pub fn rotate_tor_circuit(cfg: &Cfg, keep_exit_nodes: bool) -> (bool, String) {
    if !keep_exit_nodes {
        clear_tor_exit_pin(cfg);
    }
    for port in [TOR_CONTROL_PORT, 9151] {
        if signal_tor_newnym(port) {
            thread::sleep(Duration::from_millis(1200));
            return (true, format!("New Tor IP (through control port {port})."));
        }
    }
    if is_portable_tor_running(cfg) {
        stop_portable_tor(cfg);
        thread::sleep(Duration::from_secs(1));
        return start_portable_tor(cfg);
    }
    if let Some(active) = get_active_tor_target() {
        return (true, format!("Your own Tor is running on {}:{} (asked it for a new IP).", active.0, active.1));
    }
    start_portable_tor(cfg)
}

/// Ensure a Tor SOCKS target answers; start portable Tor when nothing is up.
pub fn ensure_tor_running(cfg: &Cfg) -> (bool, String) {
    if let Some(t) = get_active_tor_target() {
        return (true, format!("Tor on {}:{}", t.0, t.1));
    }
    start_portable_tor(cfg)
}

pub fn _now(_: f64) {
    let _ = now();
}
