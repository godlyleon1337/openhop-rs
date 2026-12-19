//! Cloudflare WARP control: warp-cli wrapper, status/mode helpers, path trace and rotation.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net::{curl_run, get_warp_local_v6, parse_trace, WARP_PROXY_PORT};
use crate::util::{current_warp_scope, egress_mode, now, now_i, normalize_block, Cfg};
use crate::win::run_hidden;

pub fn find_warp_cli() -> Option<String> {
    let mut cands: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files\Cloudflare\Cloudflare WARP\warp-cli.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Cloudflare\Cloudflare WARP\warp-cli.exe"),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        cands.push(PathBuf::from(local).join("Cloudflare").join("Cloudflare WARP").join("warp-cli.exe"));
    }
    cands.into_iter().find(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

pub fn run_warp(args: &[&str], warp_bin: Option<&str>, timeout: Duration) -> (i32, String) {
    let Some(exe) = warp_bin.map(|s| s.to_string()).or_else(find_warp_cli) else {
        return (1, "warp-cli.exe not found".into());
    };
    let mut last = String::new();
    for with_tos in [true, false] {
        let mut full: Vec<&str> = Vec::new();
        if with_tos {
            full.push("--accept-tos");
        }
        full.extend_from_slice(args);
        if let Some((rc, out, err)) = run_hidden(&exe, &full, timeout) {
            let text = format!("{}\n{}", out, err).trim().to_string();
            if rc == 0 {
                return (0, text);
            }
            last = text;
        }
    }
    (1, last)
}

pub fn warp_settings(warp_bin: Option<&str>) -> Value {
    let (rc, out) = run_warp(&["-j", "settings", "list"], warp_bin, Duration::from_secs(6));
    if rc == 0 {
        if let (Some(a), Some(b)) = (out.find('{'), out.rfind('}')) {
            if let Ok(v) = serde_json::from_str::<Value>(&out[a..=b]) {
                return v.get("settings").cloned().unwrap_or(v);
            }
        }
    }
    Value::Null
}

fn setting_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::Object(m)) => m.keys().map(|k| k.to_lowercase()).collect::<Vec<_>>().join(","),
        Some(Value::String(s)) => s.to_lowercase(),
        _ => String::new(),
    }
}

pub fn get_warp_protocol(warp_bin: Option<&str>) -> String {
    let s = warp_settings(warp_bin);
    let p = s
        .get("warp_tunnel_protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    if !p.is_empty() {
        return p;
    }
    let (rc, out) = run_warp(&["settings"], warp_bin, Duration::from_secs(5));
    if rc == 0 {
        for line in out.lines() {
            let l = line.to_lowercase();
            if l.contains("protocol") {
                if l.contains("masque") {
                    return "masque".into();
                }
                if l.contains("wireguard") {
                    return "wireguard".into();
                }
            }
        }
    }
    String::new()
}

pub fn ensure_warp_protocol(desired: &str, warp_bin: Option<&str>) -> bool {
    let want = if desired.eq_ignore_ascii_case("masque") { "masque" } else { "wireguard" };
    if get_warp_protocol(warp_bin) == want {
        return true;
    }
    let (rc, _) = run_warp(
        &["tunnel", "protocol", "set", if want == "masque" { "MASQUE" } else { "WireGuard" }],
        warp_bin,
        Duration::from_secs(10),
    );
    rc == 0
}

/// Put WARP into the proxy/tun scope it needs. Writes only what is different (settings changes drop the tunnel).
pub fn apply_warp_mode(cfg: &Cfg, scope: &str, warp_bin: Option<&str>) {
    let cur = warp_settings(warp_bin);
    let mode_now = setting_str(cur.get("operation_mode"));
    if scope == "isolated" {
        ensure_warp_protocol("masque", warp_bin);
        let port = cur.get("proxy_port").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default();
        if port != WARP_PROXY_PORT.to_string() {
            run_warp(&["proxy", "port", &WARP_PROXY_PORT.to_string()], warp_bin, Duration::from_secs(10));
        }
        if mode_now != "proxy" {
            run_warp(&["mode", "proxy"], warp_bin, Duration::from_secs(10));
        }
    } else {
        ensure_warp_protocol("wireguard", warp_bin);
        if mode_now != "warp" {
            run_warp(&["mode", "warp"], warp_bin, Duration::from_secs(10));
        }
    }
    let _ = cfg;
}

/// (connected, mode, raw status text)
pub fn warp_status(warp_bin: Option<&str>) -> (bool, String, String) {
    let (rc, out) = run_warp(&["-j", "status"], warp_bin, Duration::from_secs(8));
    if rc == 0 {
        if let (Some(a), Some(b)) = (out.find('{'), out.rfind('}')) {
            if let Ok(v) = serde_json::from_str::<Value>(&out[a..=b]) {
                let status = v.get("status").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
                let connected = status.eq_ignore_ascii_case("connected");
                let mut mode = String::new();
                if let Some(cur) = v
                    .get("reason")
                    .and_then(|r| r.get("SettingsChanged"))
                    .and_then(|s| s.get("current"))
                {
                    mode = setting_str(cur.get("operation_mode"));
                }
                if mode.is_empty() {
                    let s = warp_settings(warp_bin);
                    mode = setting_str(s.get("operation_mode"));
                }
                return (connected, mode, status);
            }
        }
    }
    let (rc2, out2) = run_warp(&["status"], warp_bin, Duration::from_secs(8));
    let mut connected = false;
    let mut raw = String::new();
    if rc2 == 0 {
        for line in out2.lines() {
            let l = line.trim().to_lowercase();
            if (l.contains("status") || l.contains("connected")) && raw.is_empty() {
                raw = line.trim().to_string();
            }
            if l.contains("connected") && !l.contains("disconnected") {
                connected = true;
                break;
            }
        }
    }
    (connected, String::new(), raw)
}

pub fn bump_egress_epoch(cfg: &Cfg) {
    let _ = fs::write(&cfg.epoch_file, format!("{}", now()));
}

pub fn warp_path_leaking(cfg: &Cfg, max_age: f64) -> bool {
    let Ok(v) = fs::read_to_string(&cfg.warp_leak_file) else { return false };
    let Ok(j) = serde_json::from_str::<Value>(&v) else { return false };
    j.get("leak").and_then(|b| b.as_bool()).unwrap_or(false)
        && now() - j.get("checked").and_then(|c| c.as_f64()).unwrap_or(0.0) <= max_age
}

pub fn record_warp_path(cfg: &Cfg, info: &BTreeMap<String, String>) {
    let obj = serde_json::json!({
        "checked": now(),
        "warp": info.get("warp").cloned().unwrap_or_default(),
        "leak": info.get("warp").map(|w| w == "off").unwrap_or(false),
    });
    let _ = fs::write(&cfg.warp_leak_file, obj.to_string());
}

const TRACE_ENDPOINTS: [&str; 3] = [
    "https://opencode.ai/cdn-cgi/trace",
    "https://cloudflare.com/cdn-cgi/trace",
    "https://1.1.1.1/cdn-cgi/trace",
];

/// Cloudflare trace for traffic sent the way OpenCode goes in the current WARP scope.
pub fn trace_warp_path(cfg: &Cfg, timeout: f64) -> BTreeMap<String, String> {
    let isolated = current_warp_scope(cfg) == "isolated";
    for ep in TRACE_ENDPOINTS {
        let mut args: Vec<String> = Vec::new();
        if isolated {
            args.extend(["-x".into(), format!("socks5h://127.0.0.1:{WARP_PROXY_PORT}")]);
        } else {
            args.extend(["--noproxy".into(), "*".into()]);
        }
        args.extend(["-s".into(), "-m".into(), format!("{}", timeout.max(2.0) as i64), ep.to_string()]);
        if let Some(out) = curl_run(&args, Duration::from_secs_f64(timeout + 2.0)) {
            let info = parse_trace(&out);
            if info.contains_key("ip") {
                return info;
            }
        }
    }
    BTreeMap::new()
}

/// Cloudflare trace through an arbitrary SOCKS5 proxy.
pub fn trace_via_socks(host: &str, port: u16, timeout: f64) -> BTreeMap<String, String> {
    for ep in [TRACE_ENDPOINTS[0], TRACE_ENDPOINTS[1]] {
        let args: Vec<String> = vec![
            "-x".into(),
            format!("socks5h://{host}:{port}"),
            "-s".into(),
            "-m".into(),
            format!("{}", timeout.max(3.0) as i64),
            ep.to_string(),
        ];
        if let Some(out) = curl_run(&args, Duration::from_secs_f64(timeout + 2.0)) {
            let info = parse_trace(&out);
            if info.contains_key("ip") {
                return info;
            }
        }
    }
    BTreeMap::new()
}

fn extract_ip(text: &str) -> String {
    let mut cand = text.trim().to_string();
    if text.contains("ip=") {
        cand = String::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("ip=") {
                cand = rest.trim().to_string();
                break;
            }
        }
    }
    if cand.is_empty() {
        return String::new();
    }
    if cand.parse::<std::net::IpAddr>().is_ok() {
        cand
    } else {
        String::new()
    }
}

/// The IP OpenCode's traffic leaves with, measured through the active egress mode.
pub fn get_egress_ip(cfg: &Cfg, timeout: f64) -> String {
    match egress_mode(cfg).as_str() {
        "warp" | "clean" => {
            let info = trace_warp_path(cfg, timeout);
            if !info.is_empty() {
                record_warp_path(cfg, &info);
            }
            if matches!(info.get("warp").map(|s| s.as_str()), Some("on") | Some("plus")) {
                return info.get("ip").cloned().unwrap_or_default();
            }
            String::new()
        }
        "tor" => {
            let target = crate::tor::get_active_tor_target();
            let Some((h, p)) = target else { return String::new() };
            for ep in [
                "https://cloudflare.com/cdn-cgi/trace",
                "https://api64.ipify.org",
                "https://1.1.1.1/cdn-cgi/trace",
            ] {
                let args: Vec<String> = vec![
                    "-x".into(),
                    format!("socks5h://{h}:{p}"),
                    "-s".into(),
                    "-m".into(),
                    format!("{}", timeout.max(3.0) as i64),
                    ep.to_string(),
                ];
                if let Some(out) = curl_run(&args, Duration::from_secs_f64(timeout + 1.0)) {
                    let cand = extract_ip(&out);
                    if !cand.is_empty() {
                        return cand;
                    }
                }
            }
            String::new()
        }
        "custom" => crate::proxy::custom_proxy_exit_ip(cfg, timeout),
        _ => String::new(),
    }
}

/// One WARP rotation: gentle key/endpoint reset, reconnect, wait for a new verified egress IP.
pub fn hop_once(cfg: &Cfg, warp_bin: &str) -> String {
    let ip = hop_once_inner(cfg, warp_bin);
    if !ip.is_empty() {
        bump_egress_epoch(cfg);
    }
    ip
}

fn hop_once_inner(cfg: &Cfg, warp_bin: &str) -> String {
    run_warp(&["tunnel", "rotate-keys"], Some(warp_bin), Duration::from_secs(15));
    run_warp(&["tunnel", "endpoint", "reset"], Some(warp_bin), Duration::from_secs(15));
    run_warp(&["disconnect"], Some(warp_bin), Duration::from_secs(15));
    thread::sleep(Duration::from_millis(1000));
    run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));

    let mut leaks = 0;
    for _ in 0..8 {
        thread::sleep(Duration::from_millis(1500));
        let (connected, _, _) = warp_status(Some(warp_bin));
        if connected {
            let v6 = get_egress_ip(cfg, 5.0);
            if !v6.is_empty() {
                return v6;
            }
            if warp_path_leaking(cfg, 30.0) {
                leaks += 1;
                if leaks == 2 || leaks == 5 {
                    run_warp(&["disconnect"], Some(warp_bin), Duration::from_secs(15));
                    thread::sleep(Duration::from_millis(1000));
                    run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
                }
                continue;
            }
            if let Some(local) = get_warp_local_v6() {
                if crate::util::is_cloudflare_v6(&local) {
                    return local;
                }
            }
        }
    }

    let (connected, _, raw_status) = warp_status(Some(warp_bin));
    let raw_lower = raw_status.to_lowercase();
    if !connected && (raw_lower.contains("registration missing") || raw_lower.contains("not registered")) {
        let mut registered = false;
        for _ in 0..3 {
            let (rc, _) = run_warp(&["registration", "new"], Some(warp_bin), Duration::from_secs(15));
            if rc == 0 {
                registered = true;
                break;
            }
            thread::sleep(Duration::from_secs(4));
        }
        if !registered {
            return String::new();
        }
    }

    let scope = current_warp_scope(cfg);
    apply_warp_mode(cfg, &scope, Some(warp_bin));
    run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));

    let started = now();
    loop {
        thread::sleep(Duration::from_secs(2));
        let (connected, _, raw) = warp_status(Some(warp_bin));
        if connected {
            let v6 = get_egress_ip(cfg, 5.0);
            if !v6.is_empty() {
                return v6;
            }
            if let Some(local) = get_warp_local_v6() {
                if crate::util::is_cloudflare_v6(&local) {
                    return local;
                }
            }
        }
        let waited = now() - started;
        let still_connecting = raw.to_lowercase().contains("connecting");
        if waited >= 45.0 || (waited >= 16.0 && !still_connecting) {
            return String::new();
        }
    }
}

/// Ping-like check used by the keeper and proxy health: warp-cli status must answer.
pub fn warp_healthy() -> bool {
    let bin = find_warp_cli();
    let Some(b) = bin else { return false };
    let (rc, _) = run_warp(&["status"], Some(&b), Duration::from_secs(8));
    rc == 0
}

pub fn keeper_paused(cfg: &Cfg) -> bool {
    if !cfg.pause_file.is_file() {
        return false;
    }
    let Ok(text) = fs::read_to_string(&cfg.pause_file) else { return false };
    let until = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("until").and_then(|u| u.as_f64()))
        .unwrap_or(0.0);
    if now() < until {
        return true;
    }
    let _ = fs::remove_file(&cfg.pause_file);
    false
}

pub fn set_keeper_pause(cfg: &Cfg, reason: &str, seconds: u64) {
    let v = serde_json::json!({"until": now() + seconds as f64, "reason": reason, "pid": std::process::id()});
    let _ = fs::write(&cfg.pause_file, v.to_string());
}

pub fn clear_keeper_pause(cfg: &Cfg) {
    let _ = fs::remove_file(&cfg.pause_file);
}

pub fn unix_mtime(path: &std::path::Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn utc_day(ts: f64) -> String {
    let days = (ts / 86400.0).floor() as i64;
    // civil_from_days (Howard Hinnant)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Local-clock HH:MM (used in log messages only).
pub fn hhmm(epoch: f64) -> String {
    crate::util::fmt_local_hhmm(epoch)
}

pub fn epoch_file_mtime(cfg: &Cfg) -> f64 {
    unix_mtime(&cfg.epoch_file)
}

pub fn _unused(_: i64) {
    let _ = now_i();
}
