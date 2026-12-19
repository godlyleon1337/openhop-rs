//! Local HTTP/CONNECT proxy routed through the selected egress (WARP SOCKS5 / Tor / custom).
//! Fail-closed for OpenCode hosts: traffic is never sent out with the user's own IP.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::net::*;
use crate::util::{append_log, now, Cfg, EgressConfig};
use crate::warp::{bump_egress_epoch, epoch_file_mtime, trace_warp_path, warp_path_leaking};

pub const NO_REAL_IP_REASON: &str = "DeepSeek Heaven: WARP isn't protecting the connection right now, so OpenCode was not sent out with your own IP. Reconnecting WARP - try again in a minute";
pub const ROTATION_PAUSE_REASON: &str = "DeepSeek Heaven: Free limit reached - rotating to a new IP. OpenCode is paused until the new address is ready";
const MAX_HEADER: usize = 64 * 1024;

#[derive(Clone)]
pub struct ProxyShared {
    pub cfg: Cfg,
    pub epoch: Arc<AtomicU64>,
    pub last_err: Arc<Mutex<HashMap<String, f64>>>,
}

impl ProxyShared {
    pub fn is_strict(&self) -> bool {
        std::env::var("OUC_STRICT_PROXY").map(|v| v == "1").unwrap_or(false) || self.cfg.strict_flag.is_file()
    }

    pub fn note_error(&self, host: &str, msg: &str) {
        let mut map = self.last_err.lock().unwrap();
        let t = now();
        if map.get(host).map(|x| t - *x > 30.0).unwrap_or(true) {
            map.insert(host.to_string(), t);
            append_log(&self.cfg.proxy_log, &format!("proxy: {msg}"));
        }
    }
}

#[derive(Debug)]
pub enum UpErr {
    NoRealIp(String),
    Custom(String),
    Other(String),
}

impl UpErr {
    fn text(&self) -> String {
        match self {
            UpErr::NoRealIp(s) | UpErr::Custom(s) | UpErr::Other(s) => s.clone(),
        }
    }
}

fn other<E: std::fmt::Display>(e: E) -> UpErr {
    UpErr::Other(e.to_string())
}

// ------------------------------------------------------------------ upstream routing

fn connect_direct(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last: Option<io::Error> = None;
    let try_addrs: Vec<SocketAddr> = match format!("{host}:{port}").parse::<SocketAddr>() {
        Ok(a) => vec![a],
        Err(_) => (host, port).to_socket_addrs_compat().unwrap_or_default(),
    };
    if try_addrs.is_empty() {
        // Let std resolve (and report the real error).
        let s = TcpStream::connect((host, port))?;
        s.set_read_timeout(None)?;
        s.set_write_timeout(None)?;
        return Ok(s);
    }
    for a in try_addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => {
                let _ = s.set_read_timeout(None);
                let _ = s.set_write_timeout(None);
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::Other, "connect failed")))
}

trait ToSocketAddrsCompat {
    fn to_socket_addrs_compat(&self) -> io::Result<Vec<SocketAddr>>;
}

impl ToSocketAddrsCompat for (&str, u16) {
    fn to_socket_addrs_compat(&self) -> io::Result<Vec<SocketAddr>> {
        use std::net::ToSocketAddrs;
        Ok(self.to_socket_addrs()?.collect())
    }
}

fn is_local_host(host: &str) -> bool {
    matches!(host.to_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn open_warp_direct(sh: &ProxyShared, clean_host: &str, port: u16) -> Result<TcpStream, UpErr> {
    let cfg = &sh.cfg;
    let scope = crate::util::current_warp_scope(cfg);
    let opencode = is_opencode_host(clean_host);
    let timeout = if opencode { Duration::from_secs(10) } else { Duration::from_secs(4) };

    if scope == "isolated" {
        if opencode && warp_path_leaking(cfg, 120.0) {
            return Err(UpErr::NoRealIp("WARP proxy is leaking the real IP (warp=off); refusing OpenCode traffic".into()));
        }
        let attempts = if opencode { 3 } else { 1 };
        let mut last_exc = String::new();
        for i in 0..attempts {
            match socks5_connect("127.0.0.1", WARP_PROXY_PORT, clean_host, port, "", "", timeout) {
                Ok(s) => return Ok(s),
                Err(e) => last_exc = e.to_string(),
            }
            if i + 1 < attempts {
                thread::sleep(Duration::from_millis(1000));
            }
        }
        if opencode {
            if get_warp_local_v6().is_some() {
                // WARP proxy mode refused but the full-tunnel adapter is up: OpenCode still goes through WARP.
                if let Ok(s) = connect_direct(clean_host, port, timeout) {
                    return Ok(s);
                }
            }
            return Err(UpErr::NoRealIp(format!(
                "WARP proxy (port {WARP_PROXY_PORT}) isn't answering ({last_exc}); not sending OpenCode out with your own IP"
            )));
        }
        if sh.is_strict() {
            return Err(UpErr::Other(format!("Cloudflare WARP tunnel unavailable ({last_exc})")));
        }
        return connect_direct(clean_host, port, timeout).map_err(other);
    }

    // Full TUN scope: the system routes through the WARP adapter. For OpenCode require the adapter/tunnel up.
    if opencode {
        let up = get_warp_local_v6().is_some() || trace_warp_path(cfg, 4.0).get("warp").map(|w| w == "on" || w == "plus").unwrap_or(false);
        if !up {
            return Err(UpErr::NoRealIp("WARP's adapter is down and Tor isn't running; not sending OpenCode out with your own IP".into()));
        }
    }
    match connect_direct(clean_host, port, if opencode { timeout } else { Duration::from_secs(8) }) {
        Ok(s) => Ok(s),
        Err(e) => {
            if let Ok(s) = socks5_connect("127.0.0.1", WARP_PROXY_PORT, clean_host, port, "", "", Duration::from_secs(2)) {
                return Ok(s);
            }
            Err(UpErr::Other(e.to_string()))
        }
    }
}

pub fn open_upstream(sh: &ProxyShared, host: &str, port: u16) -> Result<TcpStream, UpErr> {
    let cfg = &sh.cfg;
    let clean = host.trim_matches(|c| c == '[' || c == ']').to_lowercase();
    if is_local_host(&clean) {
        return connect_direct(&clean, port, Duration::from_secs(10)).map_err(other);
    }
    let egress: EgressConfig = crate::util::get_egress(cfg);
    let mode = egress.mode.to_lowercase();
    match mode.as_str() {
        "vpn" => {
            if is_opencode_host(&clean) {
                return Err(UpErr::NoRealIp("Selected VPN unavailable - reconnect it in your VPN app".into()));
            }
            connect_direct(&clean, port, Duration::from_secs(8)).map_err(other)
        }
        "custom" => open_custom(sh, &clean, port),
        "tor" => {
            if let Some((th, tp)) = crate::tor::get_active_tor_target() {
                if let Ok(s) = socks5_connect(&th, tp, &clean, port, "", "", Duration::from_secs(10)) {
                    return Ok(s);
                }
            } else {
                let (ok, _) = crate::tor::start_portable_tor(cfg);
                if ok {
                    if let Some((th, tp)) = crate::tor::get_active_tor_target() {
                        if let Ok(s) = socks5_connect(&th, tp, &clean, port, "", "", Duration::from_secs(10)) {
                            return Ok(s);
                        }
                    }
                }
            }
            if sh.is_strict() && is_opencode_host(&clean) {
                return Err(UpErr::Other("Tor unavailable".into()));
            }
            open_warp_direct(sh, &clean, port)
        }
        _ => open_warp_direct(sh, &clean, port),
    }
}

// ------------------------------------------------------------------ custom proxy pool

#[derive(Clone, Debug)]
pub struct ProxyEntry {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub scheme: String,
}

pub fn parse_proxy_entries(raw: &str) -> Vec<ProxyEntry> {
    let mut out = Vec::new();
    for item in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        if let Some(e) = parse_proxy_item(item) {
            out.push(e);
            if out.len() >= 5000 {
                break;
            }
        }
    }
    out
}

fn parse_proxy_item(item: &str) -> Option<ProxyEntry> {
    let clean = item.trim().trim_matches('/');
    if clean.is_empty() || clean.starts_with('#') {
        return None;
    }
    let mut scheme = String::new();
    let mut rest = clean.to_string();
    if let Some((head, r)) = clean.split_once("://") {
        scheme = match head.to_lowercase().as_str() {
            "socks5" | "socks5h" | "socks" => "socks5".into(),
            "http" | "https" => "http".into(),
            _ => return None,
        };
        rest = r.trim_matches('/').to_string();
    }
    let mut user = String::new();
    let mut password = String::new();
    if let Some((creds, r)) = rest.rsplit_once('@') {
        if let Some((u, p)) = creds.split_once(':') {
            user = u.to_string();
            password = p.to_string();
        }
        rest = r.to_string();
    }
    let (host, port_s): (String, String);
    if let Some(after) = rest.strip_prefix('[') {
        let (h, tail) = after.split_once(']')?;
        host = h.to_string();
        port_s = tail.trim_start_matches(':').to_string();
    } else {
        let parts: Vec<&str> = rest.split(':').collect();
        let ipv6 = rest.contains("::") || (parts.len() >= 5 && parts.iter().all(|p| p.len() <= 4 && p.chars().all(|c| c.is_ascii_hexdigit())));
        if parts.len() == 1 && parts[0].chars().all(|c| c.is_ascii_digit()) && !parts[0].is_empty() {
            host = "127.0.0.1".into();
            port_s = parts[0].into();
        } else if parts.len() == 2 {
            host = parts[0].into();
            port_s = parts[1].into();
        } else if ipv6 || !user.is_empty() || parts.len() < 4 {
            let (h, p) = rest.rsplit_once(':')?;
            host = h.into();
            port_s = p.into();
        } else if parts[1].chars().all(|c| c.is_ascii_digit()) && !(parts[3].chars().all(|c| c.is_ascii_digit()) && parts[2].contains('.')) {
            host = parts[0].into();
            port_s = parts[1].into();
            user = parts[2].into();
            password = parts[3..].join(":");
        } else {
            user = parts[0].into();
            password = parts[1..parts.len() - 2].join(":");
            host = parts[parts.len() - 2].into();
            port_s = parts[parts.len() - 1].into();
        }
    }
    let port: u16 = port_s.trim().parse().ok()?;
    if host.trim().is_empty() || port == 0 {
        return None;
    }
    Some(ProxyEntry { host: host.trim().to_string(), port, user, password, scheme })
}

fn current_index(cfg: &Cfg, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    fs::read_to_string(&cfg.proxy_index_file)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
        % total
}

fn open_custom_entry(host: &str, port: u16, e: &ProxyEntry, list_type: &str, timeout: Duration) -> io::Result<TcpStream> {
    let scheme = if e.scheme.is_empty() { list_type } else { e.scheme.as_str() };
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return http_proxy_connect(&e.host, e.port, host, port, &e.user, &e.password, timeout.max(Duration::from_secs(8)));
    }
    match socks5_connect(&e.host, e.port, host, port, &e.user, &e.password, timeout.max(Duration::from_secs(4))) {
        Ok(s) => Ok(s),
        Err(e1) => {
            if e.scheme.is_empty() {
                if let Ok(s) = http_proxy_connect(&e.host, e.port, host, port, &e.user, &e.password, timeout.max(Duration::from_secs(5))) {
                    return Ok(s);
                }
            }
            Err(e1)
        }
    }
}

fn open_custom(sh: &ProxyShared, host: &str, port: u16) -> Result<TcpStream, UpErr> {
    let cfg = &sh.cfg;
    let egress = crate::util::get_egress(cfg);
    let entries = parse_proxy_entries(&egress.custom_proxy);
    if entries.is_empty() {
        return Err(UpErr::Custom("Custom proxy unavailable".into()));
    }
    let total = entries.len();
    let tries = total.min(10).max(1);
    let list_type = egress.custom_type.to_lowercase();
    let mut last_err = String::new();
    for _ in 0..tries {
        let idx = current_index(cfg, total);
        let e = &entries[idx];
        match open_custom_entry(host, port, e, &list_type, Duration::from_secs(8)) {
            Ok(s) => return Ok(s),
            Err(e1) => last_err = e1.to_string(),
        }
        if total > 1 {
            let new_idx = (idx + 1) % total;
            let _ = fs::write(&cfg.proxy_index_file, new_idx.to_string());
        }
    }
    if !sh.is_strict() {
        if let Ok(s) = open_warp_direct(sh, host, port) {
            return Ok(s);
        }
    }
    let auth = last_err.to_lowercase().contains("407") || last_err.to_lowercase().contains("authentication");
    Err(UpErr::Custom(if auth { "Custom proxy authentication failed".into() } else { "Custom proxy unavailable".into() }))
}

pub fn custom_proxy_exit_ip(cfg: &Cfg, timeout: f64) -> String {
    let egress = crate::util::get_egress(cfg);
    if egress.mode != "custom" {
        return String::new();
    }
    let entries = parse_proxy_entries(&egress.custom_proxy);
    if entries.is_empty() {
        return String::new();
    }
    let e = &entries[current_index(cfg, entries.len())];
    let scheme = if e.scheme.is_empty() { egress.custom_type.to_lowercase() } else { e.scheme.clone() };
    let proxy_url = if e.user.is_empty() {
        format!("{scheme}://{}:{}", e.host, e.port)
    } else {
        format!("{scheme}://{}:{}@{}:{}", e.user, e.password, e.host, e.port)
    };
    for ep in ["https://api64.ipify.org", "https://cloudflare.com/cdn-cgi/trace"] {
        let args: Vec<String> = vec!["-x".into(), proxy_url.clone(), "-s".into(), "-m".into(), format!("{}", timeout.max(3.0) as i64), ep.into()];
        if let Some(out) = curl_run(&args, Duration::from_secs_f64(timeout + 2.0)) {
            let t = out.trim();
            if let Ok(ip) = t.parse::<std::net::IpAddr>() {
                return ip.to_string();
            }
            for line in t.lines() {
                if let Some(v) = line.strip_prefix("ip=") {
                    if let Ok(ip) = v.trim().parse::<std::net::IpAddr>() {
                        return ip.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

// ------------------------------------------------------------------ connection handling

fn write_error(stream: &mut TcpStream, code: &str, reason: &str) {
    let clean: String = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean: String = clean.chars().take(220).collect();
    let _ = stream.write_all(
        format!("HTTP/1.1 {code} {clean}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes(),
    );
    let _ = stream.flush();
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn read_request_head(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(end) = find_header_end(&buf) {
            let rest = buf[end..].to_vec();
            buf.truncate(end);
            return Ok((buf, rest));
        }
        if buf.len() > MAX_HEADER {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "header too large"));
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Bidirectional relay with optional epoch watching (OpenCode tunnels close when the exit IP changes).
fn relay(mut a: TcpStream, mut b: TcpStream, initial_a: Vec<u8>, watch: Option<(PathBuf, u64)>) {
    let _ = a.set_read_timeout(None);
    let _ = b.set_read_timeout(None);
    if !initial_a.is_empty() {
        if b.write_all(&initial_a).is_err() {
            return;
        }
    }
    let (Ok(mut a_r), Ok(mut a_w)) = (a.try_clone(), a.try_clone()) else { return };
    let (Ok(mut b_r), Ok(mut b_w)) = (b.try_clone(), b.try_clone()) else { return };
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let stop_up = Arc::clone(&stop);
    let watch_a = watch.clone();
    let t_up = thread::spawn(move || {
        pump(&mut a_r, &mut b_w, &stop_up, watch_a);
        let _ = b_w.shutdown(Shutdown::Write);
        let _ = a_r.shutdown(Shutdown::Read);
    });
    // Watch file shared with the second direction too.
    pump(&mut b_r, &mut a_w, &stop2, watch);
    let _ = a_w.shutdown(Shutdown::Write);
    let _ = b_r.shutdown(Shutdown::Read);
    // Make sure the other direction wakes up.
    stop.store(true, Ordering::Relaxed);
    let _ = a.shutdown(Shutdown::Both);
    let _ = b.shutdown(Shutdown::Both);
    let _ = t_up.join();
}

fn pump(src: &mut TcpStream, dst: &mut TcpStream, stop: &Arc<AtomicBool>, watch: Option<(PathBuf, u64)>) {
    let _ = src.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = dst.set_write_timeout(Some(Duration::from_millis(30_000)));
    let mut buf = [0u8; 16 * 1024];
    let mut last_active = Instant::now();
    let mut last_check = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                last_active = Instant::now();
                if dst.write_all(&buf[..n]).is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Err(e) => {
                let kind = e.kind();
                if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut {
                    if let Some((ref path, epoch)) = watch {
                        if last_check.elapsed() >= Duration::from_millis(700) {
                            last_check = Instant::now();
                            if ((crate::warp::unix_mtime(path) * 1000.0) as u64) != epoch {
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    if last_active.elapsed() > Duration::from_secs(900) {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    continue;
                }
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
}

fn handle(mut client: TcpStream, sh: ProxyShared) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));
    let (head, leftover) = match read_request_head(&mut client) {
        Ok(h) => h,
        Err(_) => return,
    };
    let head_text = String::from_utf8_lossy(&head);
    let mut lines = head_text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    if method.is_empty() || target.is_empty() {
        return;
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = match host_port(&target) {
            Some(v) => v,
            None => (target.clone(), 443u16),
        };
        let opencode = is_opencode_host(&host);
        if opencode && crate::util::rotation_gate_active(&sh.cfg) {
            sh.note_error(&host, "OpenCode paused while rotating to a new IP");
            write_error(&mut client, "503", ROTATION_PAUSE_REASON);
            return;
        }
        let epoch_before = sh.epoch.load(Ordering::Relaxed);
        match open_upstream(&sh, &host, port) {
            Ok(up) => {
                if client.write_all(format!("{version} 200 Connection Established\r\n\r\n").as_bytes()).is_err() {
                    return;
                }
                let _ = client.flush();
                let _ = client.set_read_timeout(None);
                let watch = if opencode {
                    Some((sh.cfg.epoch_file.clone(), epoch_before))
                } else {
                    None
                };
                relay(client, up, leftover, watch);
            }
            Err(e) => {
                let msg = e.text();
                sh.note_error(&host, &format!("could not reach {host}: {msg}"));
                if let UpErr::NoRealIp(_) = e {
                    write_error(&mut client, "503", NO_REAL_IP_REASON);
                } else if let UpErr::Custom(_) = e {
                    write_error(&mut client, "503", &msg);
                } else if sh.is_strict() || opencode {
                    write_error(&mut client, "503", if sh.is_strict() { "DeepSeek Heaven: WARP is down and Strict Fail-Closed mode is ON - reconnect WARP or turn Strict mode off" } else { NO_REAL_IP_REASON });
                } else {
                    write_error(&mut client, "502", &format!("DeepSeek Heaven: cannot reach {host} - check your internet / WARP connection"));
                }
            }
        }
        return;
    }

    // Plain HTTP through the proxy: absolute-form target -> origin-form.
    let rest = target.strip_prefix("http://").or_else(|| target.strip_prefix("HTTP://"));
    let Some(r) = rest else {
        write_error(&mut client, "400", "Bad Request");
        return;
    };
    let (hostport, path) = match r.find('/') {
        Some(i) => (&r[..i], &r[i..]),
        None => (r, "/"),
    };
    let (host, port) = match host_port(hostport) {
        Some((h, p)) => (h, p),
        None => (hostport.to_string(), 80u16),
    };
    let opencode = is_opencode_host(&host);
    if opencode && crate::util::rotation_gate_active(&sh.cfg) {
        sh.note_error(&host, "OpenCode paused while rotating to a new IP");
        write_error(&mut client, "503", ROTATION_PAUSE_REASON);
        return;
    }
    let epoch_before = sh.epoch.load(Ordering::Relaxed);
    let up = match open_upstream(&sh, &host, port) {
        Ok(u) => u,
        Err(e) => {
            let msg = e.text();
            sh.note_error(&host, &format!("could not reach {host}: {msg}"));
            if let UpErr::NoRealIp(_) = e {
                write_error(&mut client, "503", NO_REAL_IP_REASON);
            } else if let UpErr::Custom(_) = e {
                write_error(&mut client, "503", &msg);
            } else if sh.is_strict() || opencode {
                write_error(&mut client, "503", if sh.is_strict() { "DeepSeek Heaven: WARP is down and Strict Fail-Closed mode is ON - reconnect WARP or turn Strict mode off" } else { NO_REAL_IP_REASON });
            } else {
                write_error(&mut client, "502", &format!("DeepSeek Heaven: cannot reach {host} - check your internet / WARP connection"));
            }
            return;
        }
    };
    let mut out = Vec::with_capacity(head.len() + 64);
    out.extend_from_slice(format!("{method} {path} {version}\r\n").as_bytes());
    let mut content_len: usize = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.starts_with("proxy-connection:") {
            continue;
        }
        if let Some(v) = low.strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    let mut up = up;
    if up.write_all(&out).is_err() {
        return;
    }
    let mut pre = leftover;
    if content_len > 0 {
        if pre.len() < content_len {
            let need = content_len - pre.len();
            let mut body = vec![0u8; need];
            if client.read_exact(&mut body).is_err() {
                return;
            }
            pre.extend_from_slice(&body);
        } else if pre.len() > content_len {
            // Anything past the body belongs to the relay.
            let extra = pre.split_off(content_len);
            if up.write_all(&pre).is_err() {
                return;
            }
            pre = extra;
        }
        if up.write_all(&pre).is_err() {
            return;
        }
        pre = Vec::new();
    }
    let _ = client.set_read_timeout(None);
    let watch = if opencode { Some((sh.cfg.epoch_file.clone(), epoch_before)) } else { None };
    relay(client, up, pre, watch);
}

pub fn bind_proxy(port: u16, sh: ProxyShared) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let sh2 = sh.clone();
    let epoch_handle = sh.epoch.clone();
    thread::spawn(move || {
        let mut last_epoch = epoch_millis(&sh2.cfg);
        epoch_handle.store(last_epoch, Ordering::Relaxed);
        loop {
            thread::sleep(Duration::from_millis(700));
            let cur = epoch_millis(&sh2.cfg);
            if cur != 0 && cur != last_epoch {
                last_epoch = cur;
                epoch_handle.store(cur, Ordering::Relaxed);
            }
        }
    });
    Ok(listener)
}

fn epoch_millis(cfg: &Cfg) -> u64 {
    (epoch_file_mtime(cfg) * 1000.0) as u64
}

/// Start listening + accept loop in background threads. Returns the bound port.
pub fn start_proxy_server(cfg: &Cfg, port: u16) -> io::Result<u16> {
    let sh = ProxyShared {
        cfg: cfg.clone(),
        epoch: Arc::new(AtomicU64::new(epoch_millis(cfg))),
        last_err: Arc::new(Mutex::new(HashMap::new())),
    };
    let listener = bind_proxy(port, sh.clone())?;
    let actual = listener.local_addr()?.port();
    append_log(&cfg.keeper_log_file, &format!("proxy listening on 127.0.0.1:{actual} (mode={})", crate::util::egress_mode(cfg)));
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    let sh2 = sh.clone();
                    thread::spawn(move || handle(s, sh2));
                }
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(actual)
}

pub fn run_proxy_process(cfg: Cfg, port: u16) -> ! {
    let sh = ProxyShared {
        cfg: cfg.clone(),
        epoch: Arc::new(AtomicU64::new(epoch_millis(&cfg))),
        last_err: Arc::new(Mutex::new(HashMap::new())),
    };
    let listener = match bind_proxy(port, sh.clone()) {
        Ok(l) => l,
        Err(e) => {
            append_log(&cfg.proxy_log, &format!("bind 127.0.0.1:{port} failed: {e}"));
            std::process::exit(1);
        }
    };
    append_log(&cfg.proxy_log, &format!("proxy listening on 127.0.0.1:{port} (mode={})", crate::util::egress_mode(&cfg)));
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                let sh2 = sh.clone();
                thread::spawn(move || handle(s, sh2));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

pub fn force_epoch_bump(cfg: &Cfg) {
    bump_egress_epoch(cfg);
}
