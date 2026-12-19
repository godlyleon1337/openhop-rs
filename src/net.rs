//! Network helpers: SOCKS5/HTTP proxy tunnels, curl-based probes and local interface checks.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::util::is_cloudflare_v6;
use crate::win::{run_hidden, CREATE_NO_WINDOW};

pub const WARP_PROXY_PORT: u16 = 40000;
pub const TOR_DEFAULT_SOCKS_PORT: u16 = 9050;
pub const TOR_BROWSER_SOCKS_PORT: u16 = 9150;

pub fn is_opencode_host(host: &str) -> bool {
    let h = host.trim_matches(|c| c == '[' || c == ']').to_lowercase();
    matches!(
        h.as_str(),
        "opencode.ai"
            | "www.opencode.ai"
            | "api.opencode.ai"
            | "opencode.com"
            | "www.opencode.com"
            | "api.opencode.com"
            | "inference.opencode.ai"
    ) || h.ends_with(".opencode.ai")
        || h.ends_with(".opencode.com")
}

pub fn host_port(s: &str) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port) = s.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host.to_string(), port.parse().ok()?))
}

pub fn curl_path() -> String {
    if let Ok(root) = std::env::var("SystemRoot") {
        let p = PathBuf::from(&root).join("System32").join("curl.exe");
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    "curl.exe".to_string()
}

/// GET/POST through curl, hidden, returning stdout.
pub fn curl_run(args: &[String], timeout: Duration) -> Option<String> {
    let out = run_hidden(&curl_path(), &args.iter().map(|s| s.as_str()).collect::<Vec<_>>(), timeout)?;
    Some(out.1)
}

pub fn local_port_open(host: &str, port: u16, timeout: Duration) -> bool {
    TcpStream::connect_timeout(
        &match format!("{host}:{port}").parse::<std::net::SocketAddr>() {
            Ok(a) => a,
            Err(_) => return false,
        },
        timeout,
    )
    .is_ok()
}

pub fn test_socks5_alive(host: &str, port: u16, timeout: Duration) -> bool {
    let addr = match format!("{host}:{port}").parse::<std::net::SocketAddr>() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let Ok(mut s) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    if s.write_all(&[5, 1, 0]).is_err() {
        return false;
    }
    let mut resp = [0u8; 2];
    matches!(s.read_exact(&mut resp), Ok(())) && resp == [5, 0]
}

/// Open a TCP tunnel through a SOCKS5 proxy (optional RFC 1929 user/password).
pub fn socks5_connect(
    proxy_host: &str,
    proxy_port: u16,
    dest_host: &str,
    dest_port: u16,
    username: &str,
    password: &str,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let addr = format!("{proxy_host}:{proxy_port}")
        .parse::<std::net::SocketAddr>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad proxy addr: {e}")))?;
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;

    if username.is_empty() {
        s.write_all(&[5, 1, 0])?;
    } else {
        s.write_all(&[5, 2, 0, 2])?;
    }
    let mut resp = [0u8; 2];
    s.read_exact(&mut resp)?;
    if resp[0] != 5 || (username.is_empty() && resp[1] != 0) || (!username.is_empty() && resp[1] != 0 && resp[1] != 2) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS5 proxy authentication failed"));
    }
    if resp[1] == 2 {
        let u = &username.as_bytes()[..username.len().min(255)];
        let p = &password.as_bytes()[..password.len().min(255)];
        let mut auth = vec![1u8, u.len() as u8];
        auth.extend_from_slice(u);
        auth.push(p.len() as u8);
        auth.extend_from_slice(p);
        s.write_all(&auth)?;
        let mut a = [0u8; 2];
        s.read_exact(&mut a)?;
        if a[1] != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS5 proxy refused credentials"));
        }
    }

    let port_bytes = dest_port.to_be_bytes();
    let mut req = vec![5u8, 1, 0];
    match dest_host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.push(1);
            req.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            req.push(4);
            req.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            if dest_host.len() > 255 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "host too long"));
            }
            req.push(3);
            req.push(dest_host.len() as u8);
            req.extend_from_slice(dest_host.as_bytes());
        }
    }
    req.extend_from_slice(&port_bytes);
    s.write_all(&req)?;

    let mut head = [0u8; 4];
    s.read_exact(&mut head)?;
    if head[0] != 5 || head[1] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 proxy connection failed (error code {})", head[1]),
        ));
    }
    let to_skip = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l)?;
            l[0] as usize + 2
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad SOCKS5 reply")),
    };
    let mut skip = vec![0u8; to_skip];
    s.read_exact(&mut skip)?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    Ok(s)
}

/// Connect through an upstream HTTP proxy using CONNECT.
pub fn http_proxy_connect(
    proxy_host: &str,
    proxy_port: u16,
    dest_host: &str,
    dest_port: u16,
    username: &str,
    password: &str,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let addr = format!("{proxy_host}:{proxy_port}")
        .parse::<std::net::SocketAddr>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad proxy addr: {e}")))?;
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let target = if dest_host.contains(':') {
        format!("[{dest_host}]:{dest_port}")
    } else {
        format!("{dest_host}:{dest_port}")
    };
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !username.is_empty() {
        req.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64_encode(format!("{username}:{password}").as_bytes())
        ));
    }
    req.push_str("Proxy-Connection: Keep-Alive\r\n\r\n");
    s.write_all(req.as_bytes())?;
    let mut resp = Vec::new();
    let mut byte = [0u8; 1];
    while !resp.ends_with(b"\r\n\r\n") && resp.len() < 16 * 1024 {
        s.read_exact(&mut byte)?;
        resp.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&resp);
    let first = text.lines().next().unwrap_or("");
    if !first.contains(" 200 ") {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("Upstream HTTP proxy rejected CONNECT: {first}"),
        ));
    }
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    Ok(s)
}

pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn parse_netsh_v6(text: &str) -> Option<String> {
    for line in text.lines() {
        for tok in line.split_whitespace() {
            let cand = tok.trim_matches(|c| c == '(' || c == ')' || c == ',').split('%').next().unwrap_or("");
            if cand.contains(':') && cand.parse::<std::net::Ipv6Addr>().is_ok() {
                let ip = cand.parse::<std::net::Ipv6Addr>().ok()?;
                if ip.is_unicast_link_local() || ip.is_loopback() || ip.is_multicast() || ip.is_unspecified() || (ip.segments()[0] & 0xfe00) == 0xfc00 {
                    continue;
                }
                if is_cloudflare_v6(cand) {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

/// Active CloudflareWARP adapter global IPv6 address.
pub fn get_warp_local_v6() -> Option<String> {
    if let Some((_, out, _)) = run_hidden(
        "netsh",
        &["interface", "ipv6", "show", "addresses", "CloudflareWARP"],
        Duration::from_secs(5),
    ) {
        if let Some(v) = parse_netsh_v6(&out) {
            return Some(v);
        }
    }
    if let Some((_, out, _)) = run_hidden("netsh", &["interface", "ipv6", "show", "addresses"], Duration::from_secs(5)) {
        if let Some(v) = parse_netsh_v6(&out) {
            return Some(v);
        }
    }
    None
}

/// Parse key=value lines from a Cloudflare /cdn-cgi/trace answer.
pub fn parse_trace(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if matches!(k, "ip" | "warp" | "colo") {
                out.insert(k.to_string(), v.trim().to_string());
            }
        }
    }
    out
}

/// Spawn a hidden, detached child (no console window, no inherited stdio).
pub fn spawn_detached(program: &str, args: &[String], cwd: Option<&std::path::Path>, envs: &[(String, String)], log_file: Option<&std::path::Path>, detached: bool) -> io::Result<u32> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    cmd.stdin(std::process::Stdio::null());
    if let Some(path) = log_file {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(std::process::Stdio::from(f));
                cmd.stderr(std::process::Stdio::from(f2));
            }
        }
    } else {
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
    }
    let mut flags = CREATE_NO_WINDOW;
    if detached {
        flags |= 0x0000_0008; // DETACHED_PROCESS
    }
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(flags);
    Ok(cmd.spawn()?.id())
}

/// Proxy environment for child `opencode` CLI processes: always through openhop's local proxy.
pub fn proxy_env(port: u16, cwd: Option<&std::path::Path>) -> Vec<(String, String)> {
    let url = format!("http://127.0.0.1:{port}");
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    let set = |env: &mut Vec<(String, String)>, k: &str, v: &str| {
        if let Some(e) = env.iter_mut().find(|(n, _)| n == k) {
            e.1 = v.to_string();
        } else {
            env.push((k.to_string(), v.to_string()));
        }
    };
    for k in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
        set(&mut env, k, &url);
    }
    // Our own CLI runs must stay on the openhop proxy even when the OpenCode-WARP plugin is
    // installed: point its proxy override at this lane/service proxy and its control calls at
    // a closed loopback port so it never rotates a helper behind the guard's back.
    set(&mut env, "OPENCODE_WARP_PROXY", &url);
    set(&mut env, "OPENCODE_WARP_CONTROL", "http://127.0.0.1:1/");
    for k in ["NO_PROXY", "no_proxy"] {
        set(&mut env, k, "127.0.0.1,localhost,::1");
    }
    if let Some(dir) = cwd {
        set(&mut env, "PWD", &dir.to_string_lossy());
    }
    env
}
